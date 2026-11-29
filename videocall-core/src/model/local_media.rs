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

//! Our microphone, camera and speaker, the heartbeat that advertises the
//! first two, and the camera encoder's one reaction to the room: keyframe
//! requests. Its bitrate is the driver's rate control's, outside the model.
//!
//! Picking another device reuses the start ids: a running microphone or
//! camera is stopped and started on the new device under a new id, so
//! whatever the old device still reports is about an older start and is
//! ignored. A picked device that then fails to open hands the capture back
//! to the one that was capturing before the pick, under a new id, with a
//! notice: picking a microphone that cannot open must not leave the user
//! muted. Without such a device (it was off, or the fallback fails too)
//! the device is off, with a notice, and stays picked. An unplugged
//! device is the capture actor's failure report on the current id, so it
//! is the same path.

use super::effect::{Delivery, Effect, Notice, Outbound};
use super::event::{CaptureDevice, CaptureReport, DeviceKind, StreamKind};
use super::state::{Capture, Device, DeviceId, TimerId, UserId};
use super::{Turn, Variant};

fn device(turn: &mut Turn, which: CaptureDevice) -> &mut Device {
    match which {
        CaptureDevice::Microphone => &mut turn.state.local.microphone,
        CaptureDevice::Camera => &mut turn.state.local.camera,
    }
}

/// Starts `which` under a new start id, on its selected device.
fn begin(turn: &mut Turn, which: CaptureDevice) {
    let entry = device(turn, which);
    entry.capture = Capture::Starting;
    entry.start = entry.start.wrapping_add(1);
    let start = entry.start;
    let chosen = entry.selected.clone();
    turn.emit(start_effect(which, start, chosen));
}

fn start_effect(which: CaptureDevice, start: u32, device: Option<DeviceId>) -> Effect {
    match which {
        CaptureDevice::Microphone => Effect::StartMicrophone { start, device },
        CaptureDevice::Camera => Effect::StartCamera { start, device },
    }
}

fn stop_effect(which: CaptureDevice) -> Effect {
    match which {
        CaptureDevice::Microphone => Effect::StopMicrophone,
        CaptureDevice::Camera => Effect::StopCamera,
    }
}

/// On admission, once our user id is known: start what the driver
/// configured to start with and what the user turned on while waiting.
pub(super) fn start_wanted(turn: &mut Turn) {
    let config = turn.state.config.clone();
    for (which, configured) in [
        (CaptureDevice::Microphone, config.start_with_microphone),
        (CaptureDevice::Camera, config.start_with_camera),
    ] {
        let entry = device(turn, which);
        if !entry.available {
            continue;
        }
        entry.wanted |= configured;
        if entry.wanted && entry.capture == Capture::Off {
            begin(turn, which);
        }
    }
}

/// The user wants `which` on or off. Asking for what is already wanted is a
/// no-op with no effects, so a repeated or stale intent is harmless.
pub(super) fn set(turn: &mut Turn, which: CaptureDevice, on: bool) {
    if turn.state.phase.is_finishing() || turn.state.phase == super::CallPhase::Idle {
        return;
    }
    let entry = device(turn, which);
    if entry.wanted == on {
        return;
    }
    if !entry.available {
        turn.notice(match which {
            CaptureDevice::Microphone => Notice::MicrophoneUnavailable,
            CaptureDevice::Camera => Notice::CameraUnavailable,
        });
        return;
    }
    entry.wanted = on;
    entry.fallback = None;
    if turn.state.own_user.is_none() {
        // Before admission only the wish is kept; see `start_wanted`.
        return;
    }
    let entry = device(turn, which);
    match (entry.wanted, entry.capture) {
        (true, Capture::Off) => begin(turn, which),
        (false, Capture::Starting | Capture::On) => {
            entry.capture = Capture::Off;
            if turn.variant != Variant::ForgetsToStopCapture {
                turn.emit(stop_effect(which));
            }
        }
        _ => {}
    }
    heartbeat_if_changed(turn);
}

/// The user picks `id` for `kind`. See the module docs.
pub(super) fn select(turn: &mut Turn, kind: DeviceKind, id: &DeviceId) {
    if turn.state.phase.is_finishing() {
        return;
    }
    let which = match kind {
        DeviceKind::Microphone => CaptureDevice::Microphone,
        DeviceKind::Camera => CaptureDevice::Camera,
        DeviceKind::Speaker => {
            let speaker = &mut turn.state.local.speaker;
            if speaker.selected.as_ref() == Some(id) && !speaker.lost {
                return;
            }
            speaker.selected = Some(id.clone());
            speaker.switch = speaker.switch.wrapping_add(1);
            let switch = speaker.switch;
            turn.emit(Effect::SelectSpeaker {
                switch,
                device: id.clone(),
            });
            return;
        }
    };
    let keeps_id = turn.variant == Variant::KeepsStartIdAcrossSwitch;
    let label_only = turn.variant == Variant::SwitchesOnlyTheLabel;
    let entry = device(turn, which);
    if entry.selected.as_ref() == Some(id) {
        return;
    }
    let picked = Some(id.clone());
    if entry.capture == Capture::On {
        // The device in use works: go back to it if the new one fails.
        entry.fallback = Some(entry.selected.clone());
    }
    if entry.fallback.as_ref() == Some(&picked) {
        // Back to the device that worked: nothing else to fall back to.
        entry.fallback = None;
    }
    entry.selected = picked;
    // A picked device is there to turn on, configured at launch or not.
    entry.available = true;
    if !matches!(entry.capture, Capture::Starting | Capture::On) {
        // Off: the next start opens it.
        return;
    }
    if label_only {
        // Buggy: the old device keeps capturing under the new name.
        return;
    }
    turn.emit(stop_effect(which));
    if keeps_id {
        // Buggy: the new device starts under the old start id, so what the
        // old device still reports reads as news about the new one.
        let entry = device(turn, which);
        entry.capture = Capture::Starting;
        let start = entry.start;
        turn.emit(start_effect(which, start, Some(id.clone())));
    } else {
        begin(turn, which);
    }
    heartbeat_if_changed(turn);
}

/// The audio output answered switch `switch`. Only the latest switch
/// counts; a failed one puts the selection back on what still plays.
pub(super) fn on_speaker(turn: &mut Turn, switch: u32, ok: bool) {
    if turn.state.phase.is_finishing() {
        return;
    }
    let speaker = &mut turn.state.local.speaker;
    if switch != speaker.switch {
        return;
    }
    if ok {
        speaker.playing = speaker.selected.clone();
        speaker.lost = false;
    } else {
        speaker.selected = speaker.playing.clone();
        turn.notice(Notice::SpeakerFailed);
    }
}

pub(super) fn on_capture(turn: &mut Turn, which: CaptureDevice, start: u32, report: CaptureReport) {
    if turn.state.phase.is_finishing() {
        return;
    }
    let checks_ids = turn.variant != Variant::IgnoresCaptureStartIds;
    let falls_back = turn.variant != Variant::NoFallbackOnFailedSwitch;
    let entry = device(turn, which);
    if checks_ids && start != entry.start {
        // About a start already stopped or replaced: that capture is gone.
        return;
    }
    let failed = match (report, entry.capture) {
        (CaptureReport::Started, Capture::Starting) => {
            entry.capture = Capture::On;
            entry.fallback = None;
            false
        }
        (CaptureReport::Stopped | CaptureReport::Failed, Capture::Starting) if falls_back => {
            let Some(working) = entry.fallback.take() else {
                return give_up(turn, which);
            };
            // The picked device never opened: back to the one that worked.
            entry.selected = working;
            begin(turn, which);
            turn.notice(match which {
                CaptureDevice::Microphone => Notice::MicrophoneSwitchFailed,
                CaptureDevice::Camera => Notice::CameraSwitchFailed,
            });
            return;
        }
        (CaptureReport::Stopped | CaptureReport::Failed, Capture::Starting | Capture::On) => {
            entry.capture = Capture::Off;
            entry.wanted = false;
            entry.fallback = None;
            true
        }
        // Our latest start opened although we no longer want it: stop it
        // rather than leave it capturing behind an "off".
        (CaptureReport::Started, Capture::Off) if checks_ids => {
            turn.emit(stop_effect(which));
            return;
        }
        // A report about a capture we already stopped.
        _ => return,
    };
    if failed {
        turn.notice(match which {
            CaptureDevice::Microphone => Notice::MicrophoneFailed,
            CaptureDevice::Camera => Notice::CameraFailed,
        });
    }
    heartbeat_if_changed(turn);
}

/// The current start failed and there is nothing to go back to: off,
/// with a notice.
fn give_up(turn: &mut Turn, which: CaptureDevice) {
    let entry = device(turn, which);
    entry.capture = Capture::Off;
    entry.wanted = false;
    turn.notice(match which {
        CaptureDevice::Microphone => Notice::MicrophoneFailed,
        CaptureDevice::Camera => Notice::CameraFailed,
    });
    heartbeat_if_changed(turn);
}

/// The output device is gone: nothing plays. The pick is kept, so the
/// user sees what died; picking any speaker (the same one too) tries again.
pub(super) fn on_speaker_lost(turn: &mut Turn) {
    if turn.state.phase.is_finishing() {
        return;
    }
    let speaker = &mut turn.state.local.speaker;
    if speaker.lost {
        return;
    }
    speaker.lost = true;
    speaker.playing = None;
    turn.notice(Notice::SpeakerLost);
}

/// A mic or camera change is news for the room at once, on a reliable stream.
fn heartbeat_if_changed(turn: &mut Turn) {
    let flags = turn.state.local.flags();
    if turn.state.heartbeat_sent == Some(flags) {
        return;
    }
    if !turn.state.has_activated_elected() {
        return;
    }
    let Some(connection) = turn.state.elected else {
        return;
    };
    turn.send(
        connection,
        Outbound::Heartbeat {
            audio: flags.audio,
            video: flags.video,
        },
        Delivery::Reliable,
    );
    turn.state.heartbeat_sent = Some(flags);
}

/// Keepalive: every period while an activated connection carries the call.
pub(super) fn on_heartbeat_timer(turn: &mut Turn) {
    if !turn.state.has_activated_elected() {
        return;
    }
    let Some(connection) = turn.state.elected else {
        return;
    };
    let flags = turn.state.local.flags();
    turn.send(
        connection,
        Outbound::Heartbeat {
            audio: flags.audio,
            video: flags.video,
        },
        Delivery::Datagram,
    );
    turn.state.heartbeat_sent = Some(flags);
    let period = turn.state.config.durations.heartbeat_ms;
    turn.arm(TimerId::Heartbeat, period);
}

/// Someone asks us for a keyframe. Only requests naming our user id and our
/// camera count, at most one per cooldown.
pub(super) fn on_keyframe_request(turn: &mut Turn, target_user: &UserId, stream: StreamKind) {
    let for_us = turn.state.own_user.as_ref() == Some(target_user);
    if !for_us
        || stream != StreamKind::Camera
        || turn.state.local.camera.capture != Capture::On
        || turn.state.local.keyframe_cooldown
    {
        return;
    }
    turn.emit(Effect::ForceKeyframe);
    turn.state.local.keyframe_cooldown = true;
    let cooldown = turn.state.config.durations.keyframe_cooldown_ms;
    turn.arm(TimerId::KeyframeCooldown, cooldown);
}

pub(super) fn on_keyframe_cooldown(turn: &mut Turn) {
    turn.state.local.keyframe_cooldown = false;
}

#[cfg(test)]
mod tests {
    use crate::model::{
        step, CallPhase, Capture, CaptureDevice, CaptureReport, ClientState, Config, DeviceId,
        DeviceKind, Effect, Event, Notice, UiCommand, UiDelta, UserId, Variant,
    };

    fn admitted() -> ClientState {
        let mut config = Config::single_relay();
        config.microphone_available = true;
        config.camera_available = true;
        let mut state = ClientState::new(config);
        state.phase = CallPhase::Joining;
        state.own_user = Some(UserId::new("me@x"));
        state
    }

    fn ui(state: &ClientState, command: UiCommand) -> (ClientState, Vec<Effect>) {
        let next = step(Variant::Fixed, state, &Event::Ui(command));
        (next.state, next.effects)
    }

    /// Setting what is already set is a no-op with no effects; the
    /// opposite still acts.
    #[test]
    fn set_intents_are_idempotent() {
        let state = admitted();
        let (on, effects) = ui(&state, UiCommand::SetMicrophone(true));
        assert!(
            effects.contains(&Effect::StartMicrophone {
                start: 1,
                device: None
            }),
            "{effects:?}"
        );
        let (again, effects) = ui(&on, UiCommand::SetMicrophone(true));
        assert!(effects.is_empty(), "{effects:?}");
        assert_eq!(again, on);
        let (off, effects) = ui(&on, UiCommand::SetMicrophone(false));
        assert!(effects.contains(&Effect::StopMicrophone), "{effects:?}");
        let (still_off, effects) = ui(&off, UiCommand::SetMicrophone(false));
        assert!(effects.is_empty());
        assert_eq!(still_off, off);
        let (_, effects) = ui(&state, UiCommand::SetCamera(false));
        assert!(effects.is_empty(), "off is already off");
        let (_, effects) = ui(&state, UiCommand::SetCamera(true));
        assert!(
            effects.contains(&Effect::StartCamera {
                start: 1,
                device: None
            }),
            "{effects:?}"
        );
    }

    fn report(
        state: &ClientState,
        start: u32,
        report: CaptureReport,
    ) -> (ClientState, Vec<Effect>) {
        let event = Event::Capture {
            device: CaptureDevice::Microphone,
            start,
            report,
        };
        let next = step(Variant::Fixed, state, &event);
        (next.state, next.effects)
    }

    /// A failure of start 1 lands after the user
    /// turned the mic off and on (start 2). It is about a capture already
    /// gone, so start 2 stays Starting and its `Started` turns it on.
    #[test]
    fn a_report_about_an_older_start_changes_nothing() {
        let (on, _) = ui(&admitted(), UiCommand::SetMicrophone(true));
        let (on, _) = report(&on, 1, CaptureReport::Started);
        assert_eq!(on.local.microphone.capture, Capture::On);
        let (off, _) = ui(&on, UiCommand::SetMicrophone(false));
        let (again, effects) = ui(&off, UiCommand::SetMicrophone(true));
        assert!(
            effects.contains(&Effect::StartMicrophone {
                start: 2,
                device: None
            }),
            "{effects:?}"
        );
        let (late, effects) = report(&again, 1, CaptureReport::Failed);
        assert_eq!(late, again, "{effects:?}");
        assert!(effects.is_empty());
        let (late, _) = report(&again, 1, CaptureReport::Started);
        assert_eq!(
            late.local.microphone.capture,
            Capture::Starting,
            "not an old start"
        );
        let (live, _) = report(&again, 2, CaptureReport::Started);
        assert_eq!(live.local.microphone.capture, Capture::On);
    }

    /// Our latest start opening after we stopped wanting it gets a stop.
    #[test]
    fn a_start_that_opens_unwanted_is_stopped() {
        let (starting, _) = ui(&admitted(), UiCommand::SetMicrophone(true));
        let (off, _) = ui(&starting, UiCommand::SetMicrophone(false));
        let (after, effects) = report(&off, 1, CaptureReport::Started);
        assert_eq!(effects, vec![Effect::StopMicrophone]);
        assert_eq!(after.local.microphone.capture, Capture::Off);
    }

    fn pick(state: &ClientState, kind: DeviceKind, id: &str) -> (ClientState, Vec<Effect>) {
        ui(
            state,
            UiCommand::SelectDevice {
                kind,
                id: DeviceId::new(id),
            },
        )
    }

    /// A running microphone moves to the picked device: stopped, then
    /// started there under a new start id. A late report from the old
    /// device is about the old id and changes nothing.
    #[test]
    fn switching_a_running_device_restarts_it_under_a_new_id() {
        let (on, _) = ui(&admitted(), UiCommand::SetMicrophone(true));
        let (on, _) = report(&on, 1, CaptureReport::Started);
        let (moved, effects) = pick(&on, DeviceKind::Microphone, "usb");
        assert_eq!(
            effects,
            vec![
                Effect::StopMicrophone,
                Effect::StartMicrophone {
                    start: 2,
                    device: Some(DeviceId::new("usb"))
                },
                Effect::Ui(UiDelta::Local),
            ]
        );
        assert_eq!(moved.local.microphone.capture, Capture::Starting);
        let (late, effects) = report(&moved, 1, CaptureReport::Started);
        assert_eq!(late, moved, "{effects:?}");
        let (late, _) = report(&moved, 1, CaptureReport::Failed);
        assert_eq!(late, moved, "the old device's failure is not the new one's");
        let (live, _) = report(&moved, 2, CaptureReport::Started);
        assert_eq!(live.local.microphone.capture, Capture::On);
        let (again, effects) = pick(&live, DeviceKind::Microphone, "usb");
        assert!(effects.is_empty(), "picking what is picked does nothing");
        assert_eq!(again, live);
    }

    /// While off, picking only remembers: the next start opens it.
    #[test]
    fn switching_while_off_only_changes_the_selection() {
        let (picked, effects) = pick(&admitted(), DeviceKind::Camera, "1");
        assert_eq!(effects, vec![Effect::Ui(UiDelta::Local)]);
        assert_eq!(picked.local.camera.capture, Capture::Off);
        let (_, effects) = ui(&picked, UiCommand::SetCamera(true));
        assert!(
            effects.contains(&Effect::StartCamera {
                start: 1,
                device: Some(DeviceId::new("1"))
            }),
            "{effects:?}"
        );
    }

    /// No camera at launch: picking one makes it something to turn on.
    #[test]
    fn a_camera_picked_mid_call_is_available() {
        let mut state = admitted();
        state.local.camera.available = false;
        let (_, effects) = ui(&state, UiCommand::SetCamera(true));
        assert_eq!(
            effects,
            vec![Effect::Ui(UiDelta::Notice(Notice::CameraUnavailable))]
        );
        let (picked, _) = pick(&state, DeviceKind::Camera, "0");
        assert!(picked.local.camera.available);
        let (_, effects) = ui(&picked, UiCommand::SetCamera(true));
        assert!(effects
            .iter()
            .any(|e| matches!(e, Effect::StartCamera { .. })));
    }

    /// A picked microphone that fails to open hands the capture back
    /// to the one that was working, with a notice: the user is not left
    /// muted. If that fails too, the microphone is off.
    #[test]
    fn a_picked_device_that_fails_to_open_falls_back_to_the_working_one() {
        let (on, _) = ui(&admitted(), UiCommand::SetMicrophone(true));
        let (on, _) = report(&on, 1, CaptureReport::Started);
        let (moved, _) = pick(&on, DeviceKind::Microphone, "usb");
        let (back, effects) = report(&moved, 2, CaptureReport::Failed);
        assert!(
            effects.contains(&Effect::StartMicrophone {
                start: 3,
                device: None
            }),
            "{effects:?}"
        );
        assert!(effects.contains(&Effect::Ui(UiDelta::Notice(Notice::MicrophoneSwitchFailed))));
        assert_eq!(back.local.microphone.capture, Capture::Starting);
        assert!(back.local.microphone.wanted);
        assert_eq!(back.local.microphone.selected, None, "the working one");
        let (off, effects) = report(&back, 3, CaptureReport::Failed);
        assert_eq!(off.local.microphone.capture, Capture::Off);
        assert!(!off.local.microphone.wanted);
        assert!(effects.contains(&Effect::Ui(UiDelta::Notice(Notice::MicrophoneFailed))));
    }

    /// A device that was not capturing when another was picked leaves
    /// nothing to go back to: off, with a notice, still picked (the
    /// browser keeps the selection too), and not claimed on.
    #[test]
    fn a_device_that_fails_to_open_without_a_working_one_is_off_and_stays_picked() {
        let (picked, _) = pick(&admitted(), DeviceKind::Microphone, "usb");
        let (starting, _) = ui(&picked, UiCommand::SetMicrophone(true));
        let (failed, effects) = report(&starting, 1, CaptureReport::Failed);
        assert_eq!(failed.local.microphone.capture, Capture::Off);
        assert!(!failed.local.microphone.wanted);
        assert_eq!(failed.local.microphone.selected, Some(DeviceId::new("usb")));
        assert!(effects.contains(&Effect::Ui(UiDelta::Notice(Notice::MicrophoneFailed))));
    }

    /// The buggy variant leaves the user muted after a failed switch.
    #[test]
    fn the_buggy_variant_does_not_fall_back() {
        let ui_as = |state: &ClientState, command| {
            step(
                Variant::NoFallbackOnFailedSwitch,
                state,
                &Event::Ui(command),
            )
            .state
        };
        let on = ui_as(&admitted(), UiCommand::SetMicrophone(true));
        let (on, _) = report(&on, 1, CaptureReport::Started);
        let moved = ui_as(
            &on,
            UiCommand::SelectDevice {
                kind: DeviceKind::Microphone,
                id: DeviceId::new("usb"),
            },
        );
        let failed = step(
            Variant::NoFallbackOnFailedSwitch,
            &moved,
            &Event::Capture {
                device: CaptureDevice::Microphone,
                start: 2,
                report: CaptureReport::Failed,
            },
        )
        .state;
        assert_eq!(failed.local.microphone.capture, Capture::Off);
    }

    /// A lost output device is the core's to know: nothing plays, a
    /// notice says so, and picking a speaker (the same one too) tries again.
    #[test]
    fn a_lost_speaker_is_reported_and_picking_again_retries() {
        let state = admitted();
        let (desk, _) = pick(&state, DeviceKind::Speaker, "desk");
        let desk = step(
            Variant::Fixed,
            &desk,
            &Event::Speaker {
                switch: 1,
                ok: true,
            },
        )
        .state;
        let lost = step(Variant::Fixed, &desk, &Event::SpeakerLost);
        assert!(lost.state.local.speaker.lost);
        assert_eq!(lost.state.local.speaker.playing, None);
        assert!(lost
            .effects
            .contains(&Effect::Ui(UiDelta::Notice(Notice::SpeakerLost))));
        assert!(lost.effects.contains(&Effect::Ui(UiDelta::Local)));
        let (_, effects) = pick(&lost.state, DeviceKind::Speaker, "desk");
        assert_eq!(
            effects[0],
            Effect::SelectSpeaker {
                switch: 2,
                device: DeviceId::new("desk")
            },
            "the same speaker again"
        );
    }

    /// A speaker switch is answered by id: a failure puts the selection
    /// back on what plays; an answer about an older switch is ignored.
    #[test]
    fn speaker_switches_are_answered_by_id() {
        let state = admitted();
        let (first, effects) = pick(&state, DeviceKind::Speaker, "desk");
        assert_eq!(
            effects[0],
            Effect::SelectSpeaker {
                switch: 1,
                device: DeviceId::new("desk")
            }
        );
        let speaker = |s: &ClientState, event: Event| step(Variant::Fixed, s, &event);
        let ok = speaker(
            &first,
            Event::Speaker {
                switch: 1,
                ok: true,
            },
        )
        .state;
        assert_eq!(ok.local.speaker.playing, Some(DeviceId::new("desk")));
        let (second, _) = pick(&ok, DeviceKind::Speaker, "headset");
        let stale = speaker(
            &second,
            Event::Speaker {
                switch: 1,
                ok: false,
            },
        );
        assert_eq!(stale.state, second, "about an older switch");
        let failed = speaker(
            &second,
            Event::Speaker {
                switch: 2,
                ok: false,
            },
        );
        assert_eq!(
            failed.state.local.speaker.selected,
            Some(DeviceId::new("desk")),
            "back on what plays"
        );
        assert!(failed
            .effects
            .contains(&Effect::Ui(UiDelta::Notice(Notice::SpeakerFailed))));
    }
}
