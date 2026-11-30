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

//! The timers actor: the core's timers as one task, keyed by timer id and
//! generation.
//!
//! [`Timers`] is the driver's handle. It keeps the book of what is armed
//! (the driver's rule checks read it) and sends [`TimerMsg`]s to one task
//! that sleeps until the earliest deadline. Arming a timer replaces any
//! armed one with the same id. A fired timer comes back as
//! `TimerFired { timer, generation }` with the generation it was armed
//! with; a cancelled one may still fire (its event can already be queued),
//! and the core ignores stale generations.
//!
//! The mailbox is unbounded: only the driver's steps write to it, each
//! message is one map insert or remove, and the network cannot add to it.
//! Dropping the handle closes the mailbox and the task ends.

use std::collections::HashMap;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;
use videocall_core::model::{Event, TimerId};

use super::EventSender;

/// The answer to the core's `DrawBackoff`: a draw in `0..1000` from the
/// clock's low bits. The core turns it into the reconnect delay's jitter
/// (the browser's `Math.random()`); good enough to spread clients out
/// after a relay restart, not for anything that needs real randomness.
pub fn clock_draw_permille() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    // Spread the low bits.
    let mixed = nanos.wrapping_mul(2_654_435_761) >> 8;
    (mixed % 1000) as u16
}

/// The timers actor's mailbox.
#[derive(Debug)]
pub enum TimerMsg {
    /// Fire `timer` with `generation` at `at`, replacing an armed one.
    Arm {
        timer: TimerId,
        generation: u32,
        at: Instant,
    },
    /// Forget `timer`.
    Cancel(TimerId),
    /// Forget everything.
    CancelAll,
}

/// The driver's handle on the timers actor, plus the book of what is armed.
/// The task starts on the first arm.
#[derive(Default)]
pub struct Timers {
    armed: HashMap<TimerId, u32>,
    mailbox: Option<mpsc::UnboundedSender<TimerMsg>>,
}

impl Timers {
    fn send(&mut self, msg: TimerMsg, events: Option<&EventSender>) {
        if self.mailbox.is_none() {
            let Some(events) = events else {
                return;
            };
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(run(rx, events.clone()));
            self.mailbox = Some(tx);
        }
        if let Some(mailbox) = &self.mailbox {
            // Only fails once the task is gone (the runtime is ending).
            let _ = mailbox.send(msg);
        }
    }

    /// Arms `timer` (replacing an armed one) to fire after exactly
    /// `duration_ms`. Any jitter is already in it: the core draws it.
    pub fn arm(&mut self, timer: TimerId, generation: u32, duration_ms: u32, events: &EventSender) {
        let delay = Duration::from_millis(u64::from(duration_ms));
        self.armed.insert(timer, generation);
        let at = Instant::now() + delay;
        self.send(
            TimerMsg::Arm {
                timer,
                generation,
                at,
            },
            Some(events),
        );
    }

    /// Cancels `timer`. It may still fire if it already did.
    pub fn cancel(&mut self, timer: TimerId) {
        if self.armed.remove(&timer).is_some() {
            self.send(TimerMsg::Cancel(timer), None);
        }
    }

    /// `timer` fired with `generation`: forget it if that is the armed one.
    pub fn fired(&mut self, timer: TimerId, generation: u32) {
        if self.armed.get(&timer) == Some(&generation) {
            self.armed.remove(&timer);
        }
    }

    /// Every armed timer and its generation.
    pub fn armed(&self) -> impl Iterator<Item = (TimerId, u32)> + '_ {
        self.armed
            .iter()
            .map(|(timer, generation)| (*timer, *generation))
    }

    /// Cancels everything.
    pub fn cancel_all(&mut self) {
        self.armed.clear();
        self.send(TimerMsg::CancelAll, None);
    }
}

/// The task: sleeps until the earliest deadline, fires it, repeats. Ends
/// when the handle is dropped.
async fn run(mut mailbox: mpsc::UnboundedReceiver<TimerMsg>, events: EventSender) {
    let mut armed: HashMap<TimerId, (u32, Instant)> = HashMap::new();
    loop {
        let next = armed
            .iter()
            .min_by_key(|(timer, (_, at))| (*at, **timer))
            .map(|(timer, (generation, at))| (*timer, *generation, *at));
        let due = async {
            match next {
                Some((_, _, at)) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            // Messages first: a cancel that is already here wins over the
            // deadline it cancels.
            biased;
            msg = mailbox.recv() => match msg {
                Some(TimerMsg::Arm { timer, generation, at }) => {
                    armed.insert(timer, (generation, at));
                }
                Some(TimerMsg::Cancel(timer)) => {
                    armed.remove(&timer);
                }
                Some(TimerMsg::CancelAll) => armed.clear(),
                None => return,
            },
            () = due => {
                if let Some((timer, generation, _)) = next {
                    armed.remove(&timer);
                    events.send(Event::TimerFired { timer, generation }).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::{queue, Input};

    #[test]
    fn draws_stay_in_range() {
        for _ in 0..100 {
            assert!(clock_draw_permille() < 1000);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn timers_fire_with_their_generation_and_rearming_replaces() {
        let (events, mut rx) = queue();
        let mut timers = Timers::default();
        timers.arm(TimerId::Heartbeat, 1, 5_000, &events);
        // Re-armed before it fired: only generation 2 fires.
        timers.arm(TimerId::Heartbeat, 2, 5_000, &events);
        timers.arm(TimerId::Backoff, 3, 500, &events);
        timers.arm(TimerId::Liveness, 4, 1_000, &events);
        timers.cancel(TimerId::Liveness);
        let first = rx.recv().await;
        assert_eq!(
            first,
            Some(Input::Event(Event::TimerFired {
                timer: TimerId::Backoff,
                generation: 3
            }))
        );
        timers.fired(TimerId::Backoff, 3);
        let second = rx.recv().await;
        assert_eq!(
            second,
            Some(Input::Event(Event::TimerFired {
                timer: TimerId::Heartbeat,
                generation: 2
            }))
        );
        timers.fired(TimerId::Heartbeat, 2);
        assert_eq!(timers.armed().count(), 0);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(rx.try_recv().is_err(), "nothing else fires");
    }

    /// Dropping the handle stops the actor: nothing it had armed fires.
    #[tokio::test(start_paused = true)]
    async fn a_dropped_handle_stops_the_actor() {
        let (events, mut rx) = queue();
        let mut timers = Timers::default();
        timers.arm(TimerId::Heartbeat, 1, 1_000, &events);
        drop(timers);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn timers_fire_after_exactly_their_duration() {
        let (events, mut rx) = queue();
        let mut timers = Timers::default();
        let start = tokio::time::Instant::now();
        timers.arm(TimerId::Backoff, 1, 1_499, &events);
        rx.recv().await;
        assert_eq!(start.elapsed(), Duration::from_millis(1_499));
    }
}
