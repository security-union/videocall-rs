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

//! `videocall-cli meeting join`: take a call from the terminal.
//!
//! [`start`] runs the call on the [`driver`](crate::driver): the client core
//! decides, the driver performs with [`audio`] playback, [`video`] decode,
//! the relay [`session`](crate::session) and the capture daemons. The
//! screen side only sees [`screen`]: slots written by [`view`], plus a
//! command queue mapped onto the core's UI events.

pub mod audio;
pub mod screen;
pub mod state;
pub mod tui;
pub mod video;
pub mod video_backend;
pub mod view;

use tokio::sync::mpsc;
use tracing::{info, warn};
use videocall_core::model::{
    CallPhase, DeviceId, Event, SessionId, StreamKind, UiCommand as CoreCommand,
};
use videocall_core::view::{DeviceState, Devices, Slot};

use crate::auth::Credentials;
use crate::driver::native::{ClientSetup, NativeConfig, NativeIo};
use crate::driver::{self, Driver, EventSender, Input};
use crate::producers::camera::CameraConfig;
use crate::session;
use audio::AudioHandle;
use screen::CallScreen;
use state::UiCommand;
use view::View;

/// Everything `meeting join` needs to know.
#[derive(Clone)]
pub struct CallOptions {
    /// The candidates and their URLs (`--url`).
    pub relays: crate::relays::Relays,
    pub meeting_id: String,
    /// Name to join under, or `None` for the account's name.
    pub display_name: Option<String>,
    pub insecure_skip_verify: bool,
    pub keylog: bool,
    /// Input device name, or `None` for no microphone.
    pub microphone: Option<String>,
    pub start_unmuted: bool,
    pub camera: Option<CameraConfig>,
    /// Settings for a camera picked mid-call when none was found at launch,
    /// or `None` when the OS denied camera access (the picker then lists no
    /// cameras).
    pub camera_defaults: Option<CameraConfig>,
    /// Output device name, or `None` for the system default.
    pub audio_output: Option<String>,
    pub max_decoded_peers: usize,
    /// The invite link shown on screen, or `None` when the app origin is
    /// unknown.
    pub invite_url: Option<String>,
}

/// The screen side's view of a running call.
pub struct CallHandle {
    pub screen: CallScreen,
    pub commands: mpsc::Sender<UiCommand>,
    pub task: tokio::task::JoinHandle<()>,
}

/// Starts the call. It runs until the connection slot reaches
/// `Phase::Ended`.
pub fn start(options: CallOptions, creds: Credentials) -> CallHandle {
    let device = |configured: bool| {
        if configured {
            DeviceState::Available
        } else {
            DeviceState::Unavailable
        }
    };
    let mut screen = CallScreen::new(
        &options.meeting_id,
        Devices {
            mic: device(options.microphone.is_some()),
            cam: device(options.camera.is_some()),
        },
    );
    screen.invite_url = options.invite_url.as_deref().map(std::sync::Arc::from);
    screen.launch_choices = videocall_core::view::Choices {
        microphone: options.microphone.as_deref().map(std::sync::Arc::from),
        camera: options
            .camera
            .as_ref()
            .map(|camera| std::sync::Arc::from(camera_id(&camera.video_device_index).as_str())),
        speaker: options.audio_output.as_deref().map(std::sync::Arc::from),
    };
    let (commands, command_rx) = mpsc::channel(16);
    let task = tokio::spawn(run(options, creds, screen.clone(), command_rx));
    CallHandle {
        screen,
        commands,
        task,
    }
}

/// A camera's id as the device lists give it.
fn camera_id(index: &crate::cli_args::IndexKind) -> String {
    match index {
        crate::cli_args::IndexKind::Index(index) => index.to_string(),
        crate::cli_args::IndexKind::String(name) => name.clone(),
    }
}

/// The screen's commands as the core's inputs. Tile sizes go to the
/// decoders; the core only sees which sessions are on screen.
pub fn inputs(command: UiCommand) -> Vec<Input> {
    match command {
        UiCommand::SetMic(on) => vec![Input::Event(Event::Ui(CoreCommand::SetMicrophone(on)))],
        UiCommand::SetCam(on) => vec![Input::Event(Event::Ui(CoreCommand::SetCamera(on)))],
        UiCommand::Leave => vec![Input::Event(Event::Ui(CoreCommand::Leave))],
        UiCommand::SelectDevice(kind, id) => {
            vec![Input::Event(Event::Ui(CoreCommand::SelectDevice {
                kind,
                id: DeviceId(id),
            }))]
        }
        UiCommand::Host(action) => vec![Input::Event(Event::Ui(CoreCommand::Host(action)))],
        // Not the core's: the forwarder lists the devices itself.
        UiCommand::RefreshDevices => Vec::new(),
        UiCommand::SetVisible(tiles) => {
            // Screen order: the first tile is the most prominent and gets a
            // decoder first.
            let sessions: Vec<SessionId> = tiles.iter().map(|(id, _, _)| SessionId(*id)).collect();
            let sizes = tiles
                .into_iter()
                .map(|(id, w, h)| (SessionId(id), w, h))
                .collect();
            vec![
                Input::Tiles {
                    stream: StreamKind::Camera,
                    tiles: sizes,
                },
                Input::Event(Event::Ui(CoreCommand::SetVisible(sessions))),
            ]
        }
        UiCommand::SetStage(stage) => vec![
            Input::Tiles {
                stream: StreamKind::Screen,
                tiles: stage
                    .iter()
                    .map(|(id, w, h)| (SessionId(*id), *w, *h))
                    .collect(),
            },
            Input::Event(Event::Ui(CoreCommand::SetStage(
                stage.map(|(id, _, _)| SessionId(id)),
            ))),
        ],
    }
}

/// Feeds the screen's commands to the driver; a closed screen leaves.
/// Device lists are read on a blocking task (the OS can take a second with
/// USB or Bluetooth devices) and land in the screen's slot; a refresh asked
/// for while one runs is dropped, so a held key queues nothing.
async fn forward_commands(
    mut commands: mpsc::Receiver<UiCommand>,
    events: EventSender,
    screen: CallScreen,
    cameras_allowed: bool,
) {
    let mut listing: Option<tokio::task::JoinHandle<()>> = None;
    while let Some(command) = commands.recv().await {
        if command == UiCommand::RefreshDevices {
            if listing.as_ref().is_none_or(|task| task.is_finished()) {
                let lists = screen.device_lists.clone();
                listing = Some(tokio::task::spawn_blocking(move || {
                    lists.set(crate::devices::enumerate(cameras_allowed));
                }));
            }
            continue;
        }
        for input in inputs(command) {
            events.input(input).await;
        }
    }
    events.send(Event::Ui(CoreCommand::Leave)).await;
}

async fn run(
    options: CallOptions,
    creds: Credentials,
    screen: CallScreen,
    commands: mpsc::Receiver<UiCommand>,
) {
    let screen_preview = screen.preview.clone();
    let forward_screen = screen.clone();
    let mut view = View::new(screen).with_relays(options.relays.clone());
    let (events, queue) = driver::queue();
    let output = options.audio_output.clone();
    // A voice for every peer the roster can hold.
    let max_voices = usize::from(
        videocall_core::model::Config::single_relay()
            .limits
            .max_peers,
    );
    let audio_events = events.clone();
    let audio = match tokio::task::spawn_blocking(move || {
        AudioHandle::start(output, max_voices, Some(audio_events))
    })
    .await
    {
        Ok(Ok(engine)) => Some(engine),
        Ok(Err(e)) => {
            warn!("no audio playback: {e:#}");
            view.notice(&format!("No audio playback: {e}"));
            None
        }
        Err(e) => {
            warn!("audio thread failed: {e}");
            None
        }
    };
    let setup = ClientSetup {
        candidates: options.relays.candidates(),
        microphone: options.microphone.is_some(),
        camera_kbps: options.camera.as_ref().map(|camera| camera.bitrate_kbps),
        start_with_microphone: options.start_unmuted,
        start_with_camera: false,
        max_decoders: options.max_decoded_peers.max(1),
    };
    let (inbound_tx, inbound_rx) = session::inbound_queue();
    let io = NativeIo::new(
        NativeConfig {
            relays: options.relays.clone(),
            meeting_id: options.meeting_id.clone(),
            display_name: options.display_name.clone(),
            insecure_skip_verify: options.insecure_skip_verify,
            keylog: options.keylog,
            microphone: options.microphone.clone(),
            camera: options.camera.clone(),
            camera_defaults: options.camera_defaults.clone(),
            test_pattern: false,
            preview: Some(screen_preview),
        },
        creds,
        inbound_tx,
        audio,
        events.clone(),
    );
    let cameras_allowed = options.camera.is_some() || options.camera_defaults.is_some();
    let forwarder = tokio::spawn(forward_commands(
        commands,
        events.clone(),
        forward_screen,
        cameras_allowed,
    ));
    let driver = Driver::new(setup.config(), &options.meeting_id, io, view, events, queue);
    let last = driver.run(inbound_rx).await;
    forwarder.abort();
    if let CallPhase::Ended { reason, .. } = last.phase {
        info!("call ended: {reason:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_commands_map_to_core_events() {
        assert_eq!(
            inputs(UiCommand::SetMic(true)),
            vec![Input::Event(Event::Ui(CoreCommand::SetMicrophone(true)))]
        );
        assert_eq!(
            inputs(UiCommand::SetCam(false)),
            vec![Input::Event(Event::Ui(CoreCommand::SetCamera(false)))]
        );
        assert_eq!(
            inputs(UiCommand::Leave),
            vec![Input::Event(Event::Ui(CoreCommand::Leave))]
        );
        assert_eq!(
            inputs(UiCommand::SelectDevice(
                videocall_core::model::DeviceKind::Speaker,
                "Desk".into()
            )),
            vec![Input::Event(Event::Ui(CoreCommand::SelectDevice {
                kind: videocall_core::model::DeviceKind::Speaker,
                id: DeviceId::new("Desk")
            }))]
        );
        assert!(inputs(UiCommand::RefreshDevices).is_empty());
        let admit = videocall_core::model::HostAction::Admit {
            user: videocall_core::model::UserId::new("dave@x"),
        };
        assert_eq!(
            inputs(UiCommand::Host(admit.clone())),
            vec![Input::Event(Event::Ui(CoreCommand::Host(admit)))]
        );
        let visible = inputs(UiCommand::SetVisible(vec![(7, 40, 20), (3, 10, 5)]));
        assert_eq!(
            visible,
            vec![
                Input::Tiles {
                    stream: StreamKind::Camera,
                    tiles: vec![(SessionId(7), 40, 20), (SessionId(3), 10, 5)]
                },
                Input::Event(Event::Ui(CoreCommand::SetVisible(vec![
                    SessionId(7),
                    SessionId(3)
                ]))),
            ]
        );
        assert_eq!(
            inputs(UiCommand::SetStage(Some((7, 160, 90)))),
            vec![
                Input::Tiles {
                    stream: StreamKind::Screen,
                    tiles: vec![(SessionId(7), 160, 90)]
                },
                Input::Event(Event::Ui(CoreCommand::SetStage(Some(SessionId(7))))),
            ]
        );
        assert_eq!(
            inputs(UiCommand::SetStage(None)),
            vec![
                Input::Tiles {
                    stream: StreamKind::Screen,
                    tiles: Vec::new()
                },
                Input::Event(Event::Ui(CoreCommand::SetStage(None))),
            ]
        );
    }
}
