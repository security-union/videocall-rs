/*
 * Copyright 2025 Security Union LLC
 *
 * Licensed under either of
 *
 * * Apache License, Version 2.0
 *   (http://www.apache.org/licenses/LICENSE-2.0)
 * * MIT license
 *   (http://opensource.org/licenses/MIT)
 *
 * at your option.
 *
 * Unless you explicitly state otherwise, any contribution intentionally
 * submitted for inclusion in the work by you, as defined in the Apache-2.0
 * license, shall be dual licensed as above, without any additional terms or
 * conditions.
 */

//! The meeting-api actor: two lanes, each a task that makes its calls one
//! at a time, in the order the core made them.
//!
//! Concurrent calls could land out of order on a slow link: a `Leave`
//! overtaking an in-flight `Join` leaves a ghost seat. So every call but
//! one goes down the main lane in order. Room token fetches have a lane of
//! their own: a reconnect waits on its token, and must not queue behind a
//! waiting-room list, a participant list or a host action that may take
//! up to [`API_TIMEOUT`] on a bad link. A token fetch has no ordering
//! constraint with the others (the core matches its answer by request id).
//! Each mailbox is a typed [`ApiCall`] queue, unbounded because only the
//! core's effects add to it and the core paces its polls with timers (and
//! asks for at most one token at a time). Each answer goes back to the
//! driver as `Event::MeetingApi`, after an [`Input::Failure`] with the
//! exit line's text when the answer was fatal.
//!
//! Each call runs on a task of its own that the actor awaits, so a call that
//! panics answers like a transient failure instead of killing the actor;
//! a call sent to an actor that is gone is answered the same way, by the
//! handle. At the end ([`ApiHandle::finish`]) queued calls other than a
//! leave are skipped and the leave gets [`LEAVE_GRACE`] to finish.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use videocall_core::classify::{MAX_DISPLAY_NAME_CHARS, MAX_USER_ID_BYTES};
use videocall_core::model::{
    AdmissionPoll, ApiAnswer, ApiCall, Event, HostAction, HostFacts, HostOutcome, JoinAnswer,
    MeetingPoll, ParticipantEntry, Refusal, TokenOutcome, UserId, WaitingAnswer, WaitingEntry,
};
use videocall_meeting_client::ApiError;
use videocall_meeting_types::requests::UpdateMeetingRequest;
use videocall_meeting_types::responses::ParticipantStatusResponse;

use super::transport::TransportHandle;
use super::{EventSender, Input};
use crate::auth::{AuthError, Credentials};
use crate::room;

/// Bound on any one meeting-api call. Generous for a lossy 200 ms+ link;
/// a hung call answers `Transient` and the core decides what follows.
pub const API_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on a `leave_meeting` still running (or queued) at the end: it frees
/// our seat, so it gets more than the core's 3 s wait, but not forever.
pub const LEAVE_GRACE: Duration = Duration::from_secs(5);
/// Participants taken from one meeting-api list.
const MAX_PARTICIPANTS: usize = 1024;
/// Waiting-room entries taken from one list; the core keeps fewer.
const MAX_WAITING: usize = 1024;

/// What one call came to: the core's answer and, if it was fatal, the exit
/// line's text.
pub struct ApiOutcome {
    pub answer: ApiAnswer,
    pub failure: Option<String>,
}

impl From<ApiAnswer> for ApiOutcome {
    fn from(answer: ApiAnswer) -> Self {
        Self {
            answer,
            failure: None,
        }
    }
}

/// The one thing the actor needs from meeting-api. The real one is
/// [`DeviceApi`]; tests use a fake.
pub trait MeetingApi: Send + Sync + 'static {
    /// Makes `call` and answers it. Never hangs past [`API_TIMEOUT`].
    fn call(&self, call: ApiCall) -> impl Future<Output = ApiOutcome> + Send;
}

/// The answer to `call` when it could not be made at all (the actor is gone
/// or the call crashed): transient where the core can retry, the end where
/// it cannot.
pub fn unanswered(call: ApiCall) -> ApiAnswer {
    match call {
        ApiCall::Join => ApiAnswer::Join(JoinAnswer::Transient),
        ApiCall::PollMeeting => ApiAnswer::MeetingPolled(MeetingPoll::Transient),
        ApiCall::PollAdmission => ApiAnswer::AdmissionPolled(AdmissionPoll::Transient),
        ApiCall::FetchToken { request } => ApiAnswer::Token {
            request,
            outcome: TokenOutcome::Transient,
        },
        ApiCall::ListParticipants => ApiAnswer::ParticipantsFailed,
        ApiCall::Leave => ApiAnswer::Left,
        ApiCall::ListWaiting => ApiAnswer::Waiting(WaitingAnswer::Transient),
        ApiCall::Host(action) => ApiAnswer::Host {
            action,
            outcome: HostOutcome::Transient,
        },
    }
}

/// The actor's mailbox.
#[derive(Debug)]
enum ApiMsg {
    Call(ApiCall),
    /// Stop after what is ahead of this (see [`ApiHandle::finish`]).
    Finish,
}

/// The driver's handle on the meeting-api actor. Cheap to clone; every
/// method only sends.
#[derive(Clone)]
pub struct ApiHandle {
    /// Every call but token fetches, in order.
    mailbox: mpsc::UnboundedSender<ApiMsg>,
    /// Token fetches.
    tokens: mpsc::UnboundedSender<ApiMsg>,
    draining: Arc<AtomicBool>,
    events: EventSender,
    workers: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

/// The lane a call goes down.
fn is_token_lane(call: &ApiCall) -> bool {
    matches!(call, ApiCall::FetchToken { .. })
}

/// One lane: its calls one at a time, in order.
fn spawn_lane<A: MeetingApi>(
    api: Arc<A>,
    mut queue: mpsc::UnboundedReceiver<ApiMsg>,
    draining: Arc<AtomicBool>,
    events: EventSender,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(msg) = queue.recv().await {
            let call = match msg {
                ApiMsg::Call(call) => call,
                ApiMsg::Finish => return,
            };
            // At the end only the leave still matters.
            if draining.load(Ordering::SeqCst) && call != ApiCall::Leave {
                continue;
            }
            let api = api.clone();
            let sent = call.clone();
            let task = tokio::spawn(async move { api.call(sent).await });
            let _abort = AbortOnDrop(task.abort_handle());
            let outcome = match task.await {
                Ok(outcome) => outcome,
                Err(e) => {
                    warn!("meeting-api call {call:?} crashed: {e}");
                    unanswered(call).into()
                }
            };
            if let Some(text) = outcome.failure {
                warn!("{text:?}");
                events.input(Input::Failure(text)).await;
            }
            events.send(Event::MeetingApi(outcome.answer)).await;
        }
    })
}

/// Aborts a call's task if the actor is aborted while awaiting it.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl ApiHandle {
    /// Starts the actor on `api`, answering on `events`.
    pub fn spawn(api: impl MeetingApi, events: EventSender) -> Self {
        let (mailbox, queue) = mpsc::unbounded_channel::<ApiMsg>();
        let (tokens, token_queue) = mpsc::unbounded_channel::<ApiMsg>();
        let draining = Arc::new(AtomicBool::new(false));
        let api = Arc::new(api);
        let workers = vec![
            spawn_lane(api.clone(), queue, draining.clone(), events.clone()),
            spawn_lane(api, token_queue, draining.clone(), events.clone()),
        ];
        Self {
            mailbox,
            tokens,
            draining,
            events,
            workers: Arc::new(std::sync::Mutex::new(workers)),
        }
    }

    /// Queues `call` behind the ones before it in its lane.
    pub fn call(&self, call: ApiCall) {
        let lane = if is_token_lane(&call) {
            &self.tokens
        } else {
            &self.mailbox
        };
        if let Err(mpsc::error::SendError(ApiMsg::Call(call))) = lane.send(ApiMsg::Call(call)) {
            // The actor is gone: the core still gets an answer.
            debug!("meeting-api actor gone; {call:?} answered as unanswered");
            let events = self.events.clone();
            tokio::spawn(async move { events.send(Event::MeetingApi(unanswered(call))).await });
        }
    }

    /// The call ended: skip what is queued except a leave, let the one in
    /// flight finish, and stop after at most `bound`.
    pub async fn finish(&self, bound: Duration) {
        self.draining.store(true, Ordering::SeqCst);
        let _ = self.mailbox.send(ApiMsg::Finish);
        let _ = self.tokens.send(ApiMsg::Finish);
        let workers = self
            .workers
            .lock()
            .map(|mut workers| std::mem::take(&mut *workers))
            .unwrap_or_default();
        let deadline = tokio::time::Instant::now() + bound;
        for mut worker in workers {
            if tokio::time::timeout_at(deadline, &mut worker)
                .await
                .is_err()
            {
                warn!("meeting-api call still running after {bound:?}; abandoned");
                worker.abort();
            }
        }
    }
}

/// meeting-api through the device session.
pub struct DeviceApi {
    pub creds: Credentials,
    pub meeting_id: String,
    /// The name to join under, already validated; `None` lets the server use
    /// the account's name.
    pub display_name: Option<String>,
    /// Where fetched room tokens go, before the core hears of them.
    pub transport: TransportHandle,
}

/// The name for the join request: `None` lets the server use the account's.
fn join_name(display_name: &Option<String>) -> Option<&str> {
    display_name.as_deref()
}

fn is_transient(error: &AuthError) -> bool {
    room::is_transient(error)
}

impl MeetingApi for DeviceApi {
    async fn call(&self, call: ApiCall) -> ApiOutcome {
        let creds = &self.creds;
        let id = self.meeting_id.clone();
        let failed = |error: Option<ApiFailure>| error.map(|e| failure_text(e, &id));
        match call {
            ApiCall::Join => {
                let result = bounded(creds.call(|client| {
                    let id = id.clone();
                    let name = self.display_name.clone();
                    async move { client.join_meeting(&id, join_name(&name)).await }
                }))
                .await;
                let (answer, error) = join_answer(result);
                ApiOutcome {
                    answer: ApiAnswer::Join(answer),
                    failure: failed(error),
                }
            }
            ApiCall::PollMeeting => {
                let result = bounded(creds.call(|client| {
                    let id = id.clone();
                    async move { client.get_meeting(&id).await }
                }))
                .await
                .map(|meeting| meeting.state);
                let (answer, error) = meeting_poll(result);
                ApiOutcome {
                    answer: ApiAnswer::MeetingPolled(answer),
                    failure: failed(error),
                }
            }
            ApiCall::PollAdmission => {
                let result = bounded(creds.call(|client| {
                    let id = id.clone();
                    let name = self.display_name.clone();
                    // Named like every status call: this one can also
                    // carry a token.
                    async move { client.get_status_as(&id, join_name(&name)).await }
                }))
                .await;
                let (answer, error) = admission_poll(result);
                ApiOutcome {
                    answer: ApiAnswer::AdmissionPolled(answer),
                    failure: failed(error),
                }
            }
            ApiCall::FetchToken { request } => {
                // Reused by the core for later attempts while the token
                // lives: its lifetime, read from the token's own `exp`,
                // sets the window (see `token_reuse_window_ms`).
                let (outcome, failure) = match bounded(room::room_token(
                    creds,
                    &id,
                    join_name(&self.display_name),
                ))
                .await
                {
                    Ok(token) => {
                        let lifetime_ms = room::token_lifetime_ms(&token, room::unix_now_secs());
                        // On the transport's mailbox before the core can
                        // ask for the connection that uses it.
                        self.transport.token(request, token);
                        (TokenOutcome::Ok { lifetime_ms }, None)
                    }
                    Err(e) if is_transient(&e) => {
                        warn!("room token: {:?}", e.to_string());
                        (TokenOutcome::Transient, None)
                    }
                    Err(e) => (TokenOutcome::Fatal, failed(Some(ApiFailure::Auth(e)))),
                };
                ApiOutcome {
                    answer: ApiAnswer::Token { request, outcome },
                    failure,
                }
            }
            ApiCall::ListParticipants => {
                let listed = bounded(creds.call(|client| {
                    let id = id.clone();
                    async move { client.list_participants(&id).await }
                }))
                .await;
                match listed {
                    Ok(list) => ApiAnswer::Participants(
                        list.into_iter()
                            .take(MAX_PARTICIPANTS)
                            .filter_map(|p| participant_entry(&p.user_id, p.display_name))
                            .collect(),
                    )
                    .into(),
                    Err(e) => {
                        // Debug-quoted: the error can carry meeting-api's
                        // body, and `{:?}` escapes controls and format
                        // characters, like the other log lines here.
                        debug!("participant list failed: {:?}", e.to_string());
                        ApiAnswer::ParticipantsFailed.into()
                    }
                }
            }
            ApiCall::ListWaiting => {
                let listed = bounded(creds.call(|client| {
                    let id = id.clone();
                    async move { client.get_waiting_room(&id).await }
                }))
                .await;
                ApiAnswer::Waiting(waiting_answer(listed.map(|room| room.waiting))).into()
            }
            ApiCall::Host(action) => {
                let outcome = match &action {
                    HostAction::Admit { user } => host_outcome(
                        bounded(creds.call(|client| {
                            let (id, user) = (id.clone(), user.0.clone());
                            async move { client.admit_participant(&id, &user).await }
                        }))
                        .await,
                    ),
                    HostAction::Reject { user } => host_outcome(
                        bounded(creds.call(|client| {
                            let (id, user) = (id.clone(), user.0.clone());
                            async move { client.reject_participant(&id, &user).await }
                        }))
                        .await,
                    ),
                    HostAction::AdmitAll => host_outcome(
                        bounded(creds.call(|client| {
                            let id = id.clone();
                            async move { client.admit_all(&id).await }
                        }))
                        .await,
                    ),
                    HostAction::EndMeeting => host_outcome(
                        bounded(creds.call(|client| {
                            let id = id.clone();
                            async move { client.end_meeting(&id).await }
                        }))
                        .await,
                    ),
                    HostAction::SetWaitingRoom(on) => host_outcome(
                        bounded(creds.call(|client| {
                            let id = id.clone();
                            let request = UpdateMeetingRequest {
                                waiting_room_enabled: Some(*on),
                            };
                            async move { client.update_meeting(&id, &request).await }
                        }))
                        .await,
                    ),
                };
                info!("host action {action:?}: {outcome:?}");
                ApiAnswer::Host { action, outcome }.into()
            }
            ApiCall::Leave => {
                match bounded(creds.call(|client| {
                    let id = id.clone();
                    async move { client.leave_meeting(&id).await }
                }))
                .await
                {
                    Ok(_) => info!("left meeting {id}"),
                    // An error is still an answer; the core ends either way.
                    Err(e) => warn!("leave_meeting failed: {:?}", e.to_string()),
                }
                ApiAnswer::Left.into()
            }
        }
    }
}

/// One meeting-api participant as the core takes it, bounded like the
/// relay's announcements (`classify`): the name cut at
/// [`MAX_DISPLAY_NAME_CHARS`], an empty or oversized user id dropped.
fn participant_entry(user_id: &str, display_name: Option<String>) -> Option<ParticipantEntry> {
    if user_id.is_empty() || user_id.len() > MAX_USER_ID_BYTES {
        return None;
    }
    let display_name: String = display_name?.chars().take(MAX_DISPLAY_NAME_CHARS).collect();
    Some(ParticipantEntry {
        user_id: UserId::new(user_id),
        display_name,
    })
}

/// meeting-api's error code, if the body has one.
fn error_code(error: &AuthError) -> Option<String> {
    match error {
        AuthError::Api(api) => api.api_error().map(|e| e.code),
        _ => None,
    }
}

/// A host call's error as the core's refusal, or `None` when it is not
/// one. NOT_HOST and NOT_OWNER are what a current server says; anything
/// else forbidden, a 401, or a route the server lacks is how an older
/// server turns a device away.
fn refusal(error: &AuthError) -> Option<Refusal> {
    match (error, error_code(error).as_deref()) {
        (_, Some("NOT_HOST")) => Some(Refusal::NotHost),
        (_, Some("NOT_OWNER")) => Some(Refusal::NotOwner),
        (AuthError::Api(ApiError::Forbidden(_)), _)
        | (AuthError::Api(ApiError::NotAuthenticated), _)
        | (AuthError::DeviceRevoked, _) => Some(Refusal::Unsupported),
        (AuthError::Api(ApiError::NotFound(_)), code) => match code {
            Some("PARTICIPANT_NOT_FOUND") | Some("MEETING_NOT_FOUND") => None,
            _ => Some(Refusal::Unsupported),
        },
        _ => None,
    }
}

/// meeting-api's waiting room as the core's answer. Entries are bounded
/// like participants; a missing name shows as the user id.
fn waiting_answer(result: Result<Vec<ParticipantStatusResponse>, AuthError>) -> WaitingAnswer {
    match result {
        Ok(waiting) => {
            let total = waiting.len().min(u32::MAX as usize) as u32;
            let waiting = waiting
                .into_iter()
                .take(MAX_WAITING)
                .filter_map(|entry| {
                    let name = entry
                        .display_name
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| entry.user_id.clone());
                    participant_entry(&entry.user_id, Some(name)).map(|p| WaitingEntry {
                        user_id: p.user_id,
                        display_name: p.display_name,
                    })
                })
                .collect();
            WaitingAnswer::Listed { waiting, total }
        }
        Err(e) if is_transient(&e) => WaitingAnswer::Transient,
        Err(e) => {
            debug!("waiting room list failed: {:?}", e.to_string());
            // Anything else would fail the same way on every poll.
            WaitingAnswer::Refused(refusal(&e).unwrap_or(Refusal::Unsupported))
        }
    }
}

/// A host action's result as the core's outcome. "No such participant"
/// and "meeting not active" mean there is nothing left to do.
fn host_outcome<T>(result: Result<T, AuthError>) -> HostOutcome {
    match result {
        Ok(_) => HostOutcome::Done,
        Err(e) if is_transient(&e) => HostOutcome::Transient,
        Err(AuthError::Api(ApiError::MeetingNotActive)) => HostOutcome::Gone,
        Err(e) => match refusal(&e) {
            Some(refusal) => HostOutcome::Refused(refusal),
            None if matches!(e, AuthError::Api(ApiError::NotFound(_))) => HostOutcome::Gone,
            None => {
                warn!("host action failed: {:?}", e.to_string());
                HostOutcome::Transient
            }
        },
    }
}

/// What a participant status says about the host.
fn host_facts(status: &ParticipantStatusResponse) -> HostFacts {
    HostFacts {
        is_host: status.is_host,
        host_user: status
            .host_user_id
            .as_deref()
            .filter(|id| !id.is_empty() && id.len() <= MAX_USER_ID_BYTES)
            .map(UserId::new),
        waiting_room: status.waiting_room_enabled,
    }
}

/// Why a meeting-api answer was fatal, for the exit line.
enum ApiFailure {
    /// meeting-api refused.
    Auth(AuthError),
    /// It answered a value this client does not know.
    Unexpected { what: &'static str, value: String },
}

/// The exit line's text for `failure` about meeting `meeting_id`. Values
/// meeting-api sent are sanitized: they reach the terminal.
fn failure_text(failure: ApiFailure, meeting_id: &str) -> String {
    match failure {
        ApiFailure::Auth(e) => room::meeting_error_message(e, meeting_id),
        ApiFailure::Unexpected { what, value } => format!(
            "meeting-api answered an unknown {what} '{}' for meeting '{meeting_id}'; \
             this client may be too old",
            crate::call::tui::text::sanitize(&value, crate::call::tui::text::MAX_NAME_GRAPHEMES)
        ),
    }
}

fn unexpected(what: &'static str, value: &str) -> Option<ApiFailure> {
    warn!("unexpected {what} {value:?}");
    Some(ApiFailure::Unexpected {
        what,
        value: value.to_string(),
    })
}

/// meeting-api's join status as the core's answer.
fn join_answer(
    result: Result<ParticipantStatusResponse, AuthError>,
) -> (JoinAnswer, Option<ApiFailure>) {
    match result {
        Ok(joined) => match joined.status.as_str() {
            "admitted" => (
                JoinAnswer::Admitted {
                    user_id: UserId::new(&joined.user_id),
                    host: host_facts(&joined),
                },
                None,
            ),
            "rejected" => (JoinAnswer::Rejected, None),
            "waiting_for_meeting" => (JoinAnswer::WaitingForMeeting, None),
            "waiting" => (JoinAnswer::WaitingForHost, None),
            other => (JoinAnswer::Fatal, unexpected("join status", other)),
        },
        Err(AuthError::Api(ApiError::NotFound(_))) => (JoinAnswer::NotFound, None),
        Err(AuthError::Api(ApiError::MeetingNotActive)) => (JoinAnswer::MeetingNotActive, None),
        Err(e) if is_transient(&e) => (JoinAnswer::Transient, None),
        Err(e) => (JoinAnswer::Fatal, Some(ApiFailure::Auth(e))),
    }
}

/// meeting-api's meeting state as the core's answer. A state the client
/// does not know is fatal, as for join and admission: polling it forever
/// would hang the call in "waiting for the meeting".
fn meeting_poll(result: Result<String, AuthError>) -> (MeetingPoll, Option<ApiFailure>) {
    match result {
        Ok(state) => match state.as_str() {
            "active" => (MeetingPoll::Active, None),
            "ended" => (MeetingPoll::Ended, None),
            "idle" => (MeetingPoll::NotStarted, None),
            other => (MeetingPoll::Fatal, unexpected("meeting state", other)),
        },
        Err(e) if is_transient(&e) => (MeetingPoll::Transient, None),
        Err(e) => (MeetingPoll::Fatal, Some(ApiFailure::Auth(e))),
    }
}

fn admission_poll(
    result: Result<ParticipantStatusResponse, AuthError>,
) -> (AdmissionPoll, Option<ApiFailure>) {
    match result {
        Ok(status) => match status.status.as_str() {
            "waiting" => (AdmissionPoll::Waiting, None),
            "admitted" => (
                AdmissionPoll::Admitted {
                    user_id: UserId::new(&status.user_id),
                    host: host_facts(&status),
                },
                None,
            ),
            "rejected" => (AdmissionPoll::Rejected, None),
            other => (AdmissionPoll::Fatal, unexpected("admission status", other)),
        },
        Err(e) if is_transient(&e) => (AdmissionPoll::Transient, None),
        Err(e) => (AdmissionPoll::Fatal, Some(ApiFailure::Auth(e))),
    }
}

/// `call` bounded by [`API_TIMEOUT`]; a timeout answers like a gateway timeout
/// (transient).
async fn bounded<T>(call: impl Future<Output = Result<T, AuthError>>) -> Result<T, AuthError> {
    match tokio::time::timeout(API_TIMEOUT, call).await {
        Ok(result) => result,
        // Classified like a gateway timeout: transient.
        Err(_) => Err(AuthError::Api(ApiError::ServerError {
            status: 504,
            body: format!(
                "meeting-api did not answer within {}s",
                API_TIMEOUT.as_secs()
            ),
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::queue;
    use std::sync::Mutex;

    type Log = Arc<Mutex<Vec<ApiCall>>>;

    /// Takes `takes(call)` per call and logs it when done.
    struct SlowApi {
        log: Log,
        takes: fn(&ApiCall) -> Duration,
    }

    impl MeetingApi for SlowApi {
        async fn call(&self, call: ApiCall) -> ApiOutcome {
            tokio::time::sleep((self.takes)(&call)).await;
            if call == ApiCall::ListParticipants {
                panic!("a call that crashes");
            }
            self.log.lock().expect("log").push(call.clone());
            unanswered(call).into()
        }
    }

    fn slow_join(call: &ApiCall) -> Duration {
        match call {
            ApiCall::Join => Duration::from_secs(4),
            _ => Duration::from_millis(10),
        }
    }

    fn slow_leave(call: &ApiCall) -> Duration {
        match call {
            ApiCall::Leave => Duration::from_secs(4),
            _ => Duration::from_millis(10),
        }
    }

    fn hung_leave(call: &ApiCall) -> Duration {
        match call {
            ApiCall::Leave => Duration::from_secs(600),
            _ => Duration::from_millis(10),
        }
    }

    /// A slow join is still in flight when the leave is asked for: the
    /// leave reaches meeting-api after the join, never before it.
    #[tokio::test(start_paused = true)]
    async fn meeting_api_calls_run_in_order() {
        let log = Log::default();
        let (events, mut rx) = queue();
        let api = ApiHandle::spawn(
            SlowApi {
                log: log.clone(),
                takes: slow_join,
            },
            events,
        );
        api.call(ApiCall::Join);
        api.call(ApiCall::PollMeeting);
        api.call(ApiCall::Leave);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            *log.lock().expect("log"),
            [ApiCall::Join, ApiCall::PollMeeting, ApiCall::Leave]
        );
        let mut answers = Vec::new();
        while let Ok(input) = rx.try_recv() {
            answers.push(input);
        }
        assert_eq!(answers.len(), 3, "every call is answered: {answers:?}");
    }

    fn slow_host_calls(call: &ApiCall) -> Duration {
        match call {
            ApiCall::ListWaiting | ApiCall::Host(_) => API_TIMEOUT,
            _ => Duration::from_millis(10),
        }
    }

    /// A reconnect's token fetch does not wait behind a waiting-room
    /// list and a host action that each hang for the full timeout; the
    /// main lane keeps its order.
    #[tokio::test(start_paused = true)]
    async fn a_token_fetch_does_not_queue_behind_slow_host_calls() {
        let log = Log::default();
        let (events, mut rx) = queue();
        let api = ApiHandle::spawn(
            SlowApi {
                log: log.clone(),
                takes: slow_host_calls,
            },
            events,
        );
        api.call(ApiCall::ListWaiting);
        api.call(ApiCall::Host(HostAction::AdmitAll));
        api.call(ApiCall::FetchToken { request: 7 });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            rx.try_recv().ok(),
            Some(Input::Event(Event::MeetingApi(ApiAnswer::Token {
                request: 7,
                outcome: TokenOutcome::Transient,
            }))),
            "the token answered in 10 ms, not after {:?}",
            API_TIMEOUT * 2
        );
        tokio::time::sleep(API_TIMEOUT * 2).await;
        assert_eq!(
            *log.lock().expect("log"),
            [
                ApiCall::FetchToken { request: 7 },
                ApiCall::ListWaiting,
                ApiCall::Host(HostAction::AdmitAll)
            ]
        );
    }

    /// At the end a leave in flight finishes (within the grace), what is
    /// queued behind it except a leave is skipped.
    #[tokio::test(start_paused = true)]
    async fn shutdown_lets_the_leave_finish_and_skips_the_rest() {
        let log = Log::default();
        let (events, _rx) = queue();
        let api = ApiHandle::spawn(
            SlowApi {
                log: log.clone(),
                takes: slow_leave,
            },
            events,
        );
        api.call(ApiCall::Leave);
        api.call(ApiCall::PollMeeting);
        tokio::task::yield_now().await;
        api.finish(LEAVE_GRACE).await;
        assert_eq!(*log.lock().expect("log"), [ApiCall::Leave]);
    }

    /// A leave that hangs is abandoned after the grace.
    #[tokio::test(start_paused = true)]
    async fn a_hung_leave_is_bounded() {
        let log = Log::default();
        let (events, _rx) = queue();
        let api = ApiHandle::spawn(
            SlowApi {
                log: log.clone(),
                takes: hung_leave,
            },
            events,
        );
        api.call(ApiCall::Leave);
        tokio::task::yield_now().await;
        let started = tokio::time::Instant::now();
        api.finish(LEAVE_GRACE).await;
        assert!(started.elapsed() <= LEAVE_GRACE + Duration::from_millis(10));
        assert!(log.lock().expect("log").is_empty());
    }

    /// A call that crashes is answered (as unanswered) and the actor keeps
    /// serving the calls behind it; a call to a finished actor is answered
    /// too. A dead actor never leaves the core waiting.
    #[tokio::test(start_paused = true)]
    async fn a_crashed_call_or_a_gone_actor_still_answers() {
        let log = Log::default();
        let (events, mut rx) = queue();
        let api = ApiHandle::spawn(
            SlowApi {
                log: log.clone(),
                takes: slow_join,
            },
            events,
        );
        api.call(ApiCall::ListParticipants);
        api.call(ApiCall::PollMeeting);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            rx.try_recv().ok(),
            Some(Input::Event(Event::MeetingApi(
                ApiAnswer::ParticipantsFailed
            )))
        );
        assert_eq!(
            rx.try_recv().ok(),
            Some(Input::Event(Event::MeetingApi(ApiAnswer::MeetingPolled(
                MeetingPoll::Transient
            ))))
        );
        api.finish(LEAVE_GRACE).await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        api.call(ApiCall::Leave);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(
            rx.try_recv().ok(),
            Some(Input::Event(Event::MeetingApi(ApiAnswer::Left)))
        );
    }

    /// An answer the client does not know is fatal everywhere, with the
    /// (sanitized) value in the failure text, never "keep polling".
    #[test]
    fn the_join_request_carries_the_display_name() {
        use videocall_meeting_types::requests::JoinMeetingRequest;
        let body = |name: Option<String>| {
            serde_json::to_value(JoinMeetingRequest {
                display_name: join_name(&name).map(str::to_string),
            })
            .expect("serializes")
        };
        assert_eq!(body(Some("Ana".into()))["display_name"], "Ana");
        assert!(body(None)["display_name"].is_null());
    }

    #[test]
    fn unknown_meeting_api_values_are_fatal_and_named() {
        let (poll, failure) = meeting_poll(Ok("paused\u{1b}[2J".into()));
        assert_eq!(poll, MeetingPoll::Fatal);
        let text = failure_text(failure.expect("a failure"), "standup");
        assert!(
            text.contains("paused") && !text.contains('\u{1b}'),
            "{text}"
        );
        let (join, failure) = join_answer(Ok(status("frozen", "me@x")));
        assert_eq!(join, JoinAnswer::Fatal);
        assert!(failure_text(failure.expect("a failure"), "standup").contains("frozen"));
        let (admission, failure) = admission_poll(Ok(status("limbo", "me@x")));
        assert_eq!(admission, AdmissionPoll::Fatal);
        assert!(failure_text(failure.expect("a failure"), "standup").contains("limbo"));
    }

    fn status(status: &str, user_id: &str) -> ParticipantStatusResponse {
        ParticipantStatusResponse {
            user_id: user_id.into(),
            display_name: None,
            status: status.into(),
            is_host: false,
            joined_at: 0,
            admitted_at: None,
            room_token: None,
            observer_token: None,
            waiting_room_enabled: None,
            host_display_name: None,
            host_user_id: None,
        }
    }

    /// A creator joining from the terminal is host: the join answer says
    /// so, with the host's user id and the waiting-room setting.
    #[test]
    fn the_join_answer_carries_host_facts() {
        let mut joined = status("admitted", "me@x");
        joined.is_host = true;
        joined.host_user_id = Some("me@x".into());
        joined.waiting_room_enabled = Some(true);
        let (answer, _) = join_answer(Ok(joined));
        assert_eq!(
            answer,
            JoinAnswer::Admitted {
                user_id: UserId::new("me@x"),
                host: HostFacts {
                    is_host: true,
                    host_user: Some(UserId::new("me@x")),
                    waiting_room: Some(true),
                },
            }
        );
        let mut guest = status("admitted", "ana@x");
        guest.host_user_id = Some("u".repeat(MAX_USER_ID_BYTES + 1));
        let (answer, _) = admission_poll(Ok(guest));
        assert_eq!(
            answer,
            AdmissionPoll::Admitted {
                user_id: UserId::new("ana@x"),
                host: HostFacts::default(),
            },
            "an oversized host id is dropped, not trusted"
        );
    }

    fn api_error(status: u16, code: &str) -> AuthError {
        let body = format!(r#"{{"success":false,"result":{{"code":"{code}","message":"m"}}}}"#);
        AuthError::Api(match status {
            403 => ApiError::Forbidden(body),
            404 => ApiError::NotFound(body),
            _ => ApiError::ServerError { status, body },
        })
    }

    /// Production may be older: every way it can turn a device away is a
    /// refusal the core stops on, never a retry loop.
    #[test]
    fn an_older_server_refuses_host_calls_without_a_retry() {
        let unsupported = [
            api_error(403, "BROWSER_SESSION_REQUIRED"),
            api_error(403, "FORBIDDEN"),
            AuthError::Api(ApiError::NotFound(String::new())),
            AuthError::DeviceRevoked,
        ];
        for error in unsupported {
            let shown = format!("{error:?}");
            assert_eq!(
                waiting_answer(Err(error)),
                WaitingAnswer::Refused(Refusal::Unsupported),
                "{shown}"
            );
        }
        assert_eq!(
            host_outcome::<()>(Err(api_error(403, "BROWSER_SESSION_REQUIRED"))),
            HostOutcome::Refused(Refusal::Unsupported)
        );
        assert_eq!(
            host_outcome::<()>(Err(api_error(403, "NOT_HOST"))),
            HostOutcome::Refused(Refusal::NotHost)
        );
        assert_eq!(
            waiting_answer(Err(api_error(403, "NOT_HOST"))),
            WaitingAnswer::Refused(Refusal::NotHost)
        );
        assert_eq!(
            host_outcome::<()>(Err(api_error(403, "NOT_OWNER"))),
            HostOutcome::Refused(Refusal::NotOwner)
        );
        assert_eq!(
            host_outcome::<()>(Err(api_error(404, "PARTICIPANT_NOT_FOUND"))),
            HostOutcome::Gone
        );
        assert_eq!(
            host_outcome::<()>(Err(AuthError::Api(ApiError::MeetingNotActive))),
            HostOutcome::Gone
        );
        assert_eq!(
            host_outcome::<()>(Err(api_error(503, "UNAVAILABLE"))),
            HostOutcome::Transient
        );
        assert_eq!(
            waiting_answer(Err(api_error(429, "RATE_LIMITED"))),
            WaitingAnswer::Transient
        );
    }

    #[test]
    fn waiting_names_are_bounded_and_never_blank() {
        let mut long = status("waiting", "ana@x");
        long.display_name = Some("n".repeat(MAX_DISPLAY_NAME_CHARS * 10));
        let mut blank = status("waiting", "bob@x");
        blank.display_name = Some("  ".into());
        let bad = status("waiting", "");
        let WaitingAnswer::Listed { waiting, total } = waiting_answer(Ok(vec![long, blank, bad]))
        else {
            panic!("listed");
        };
        assert_eq!(total, 3);
        assert_eq!(waiting.len(), 2);
        assert_eq!(
            waiting[0].display_name.chars().count(),
            MAX_DISPLAY_NAME_CHARS
        );
        assert_eq!(waiting[1].display_name, "bob@x");
    }

    #[test]
    fn meeting_api_names_are_bounded_like_the_relays() {
        let long = "n".repeat(MAX_DISPLAY_NAME_CHARS * 10);
        let entry = participant_entry("ana@x", Some(long)).expect("kept");
        assert_eq!(entry.display_name.chars().count(), MAX_DISPLAY_NAME_CHARS);
        assert!(
            participant_entry(&"u".repeat(MAX_USER_ID_BYTES + 1), Some("Ana".into())).is_none()
        );
        assert!(participant_entry("", Some("Ana".into())).is_none());
        assert!(participant_entry("ana@x", None).is_none());
    }
}
