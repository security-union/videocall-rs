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

//! `videocall-cli stream`: send the camera (or a test pattern) and the
//! microphone to a meeting, with no screen. The same driver and client core
//! as `meeting join`, configured to start with the camera on and to play
//! and decode nothing.

use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use videocall_cli::auth::store::Store;
use videocall_cli::auth::{ApiOrigin, Credentials};
use videocall_cli::call::tui::text;
use videocall_cli::call::view;
use videocall_cli::cli_args::{Stream, VALID_FRAMERATES};
use videocall_cli::driver::native::{ClientSetup, NativeConfig, NativeIo};
use videocall_cli::driver::{self, Driver, EventSender, Measurements, Observer};
use videocall_cli::producers::{
    camera::{CameraConfig, CameraDaemon, CAMERA_HINT},
    microphone::MicrophoneDaemon,
    producer::Producer,
    test_pattern_sender::TestPatternSender,
    EncodedVideo, Fault, FaultSender,
};
use videocall_cli::relays::Relays;
use videocall_cli::session;
use videocall_core::model::{
    CallPhase, CaptureDevice, ClientState, EndReason, Event, Notice, UiCommand, UiDelta,
};

pub async fn stream(opt: Stream) -> anyhow::Result<()> {
    if let Some(warning) = videocall_cli::cli_args::insecure_warning(opt.insecure_skip_verify) {
        eprintln!("{warning}");
    }
    // Joining never creates the meeting; a missing one is a 404 from meeting-api.
    println!(
        "Joining meeting '{}'. It must already exist: create it with \
         `videocall-cli meeting create` or in a browser. Joining your own idle \
         meeting starts it.",
        opt.meeting_id
    );

    let (width, height) = opt.camera.dimensions().map_err(anyhow::Error::msg)?;
    let format = opt.camera.frame_format;

    println!(
        "User requested resolution {}x{} and format {}",
        width, height, format
    );
    let framerate = opt.camera.fps;
    if !VALID_FRAMERATES.contains(&framerate) {
        anyhow::bail!(
            "invalid framerate: {framerate}, we currently support only {VALID_FRAMERATES:?}"
        );
    }
    let video_device_index = opt.camera_device().map_err(anyhow::Error::msg)?;
    let microphone = opt.microphone();
    let camera_config = CameraConfig {
        width,
        height,
        framerate,
        frame_format: opt.camera.frame_format,
        video_device_index,
        bitrate_kbps: opt.camera.bitrate_kbps,
        cpu_used: opt.camera.vp9_cpu_used,
    };

    if opt.local_streaming_test {
        return offline_test(opt, camera_config, microphone).await;
    }

    let api = ApiOrigin::from_url(&opt.api.api_url)?;
    let relays = Relays::parse(&opt.url)?;
    let creds = Credentials::load(Store::open_configured()?, api).await?;
    let setup = ClientSetup {
        candidates: relays.candidates(),
        microphone: microphone.is_some(),
        camera_kbps: Some(camera_config.bitrate_kbps),
        // Stream mode always sends video; audio only with a microphone.
        start_with_microphone: true,
        start_with_camera: true,
        // Nothing is shown, so nothing is decoded.
        max_decoders: 0,
    };
    let (inbound_tx, inbound_rx) = session::inbound_queue();
    let (events, queue) = driver::queue();
    let io = NativeIo::new(
        NativeConfig {
            relays,
            meeting_id: opt.meeting_id.clone(),
            display_name: None,
            insecure_skip_verify: opt.insecure_skip_verify,
            keylog: opt.keylog,
            microphone,
            camera: Some(camera_config),
            // Nobody picks devices or watches a preview here.
            camera_defaults: None,
            test_pattern: opt.send_test_pattern,
            preview: None,
        },
        creds,
        inbound_tx,
        None,
        events.clone(),
    );
    let capture_failed = Arc::new(Mutex::new(None));
    let observer = Progress {
        meeting_id: opt.meeting_id.clone(),
        test_pattern: opt.send_test_pattern,
        last: CallPhase::Idle,
        capture_failed: capture_failed.clone(),
        events: events.clone(),
    };
    let ctrl_c = tokio::spawn(leave_on_ctrl_c(events.clone()));
    let driver = Driver::new(setup.config(), &opt.meeting_id, io, observer, events, queue);
    let last = driver.run(inbound_rx).await;
    ctrl_c.abort();
    if let Some(line) = capture_failed.lock().ok().and_then(|failed| failed.clone()) {
        anyhow::bail!(line);
    }
    match last.phase {
        CallPhase::Ended { reason, error } => {
            let line = view::end_text(reason, last.end_message(), &opt.meeting_id, None);
            if error {
                anyhow::bail!(line);
            }
            if reason == EndReason::Left {
                Ok(())
            } else {
                println!("{line}.");
                Ok(())
            }
        }
        other => anyhow::bail!("stream stopped in state {other:?}"),
    }
}

/// The first Ctrl-C (or SIGINT/SIGTERM) leaves the meeting; a second one
/// exits at once.
async fn leave_on_ctrl_c(events: EventSender) {
    videocall_cli::exit::interrupted().await;
    tracing::info!("interrupted; leaving (interrupt again to exit now)");
    events.send(Event::Ui(UiCommand::Leave)).await;
    videocall_cli::exit::exit_on_interrupt("the meeting to be left").await
}

/// Prints join progress, and ends the stream when capture
/// fails: with nothing to send there is no point in staying.
struct Progress {
    meeting_id: String,
    test_pattern: bool,
    last: CallPhase,
    capture_failed: Arc<Mutex<Option<String>>>,
    events: EventSender,
}

impl Observer for Progress {
    fn on_step(&mut self, state: &ClientState, deltas: &[UiDelta], measure: &Measurements) {
        for delta in deltas {
            if let UiDelta::Notice(notice @ (Notice::CameraFailed | Notice::MicrophoneFailed)) =
                delta
            {
                let Ok(mut failed) = self.capture_failed.lock() else {
                    continue;
                };
                if failed.is_none() {
                    // The failure text comes from devices and the network:
                    // sanitized before it reaches the terminal.
                    let mut line = text::sanitize(
                        &view::notice_text(*notice, measure.failure.as_deref()),
                        text::MAX_NOTICE_GRAPHEMES,
                    );
                    // A camera that will not stream
                    // comes with the way to see what it can do.
                    if *notice == Notice::CameraFailed && !self.test_pattern {
                        line = format!("{line}\n{CAMERA_HINT}");
                    }
                    tracing::error!("{line}; leaving");
                    *failed = Some(line);
                    let events = self.events.clone();
                    tokio::spawn(async move { events.send(Event::Ui(UiCommand::Leave)).await });
                }
            }
        }
        if state.phase == self.last {
            return;
        }
        self.last = state.phase;
        let id = &self.meeting_id;
        match state.phase {
            CallPhase::WaitingForMeeting => {
                println!("Meeting '{id}' hasn't started yet. Waiting for the host...")
            }
            CallPhase::WaitingForHost => {
                println!("Waiting for the host to admit you to meeting '{id}'...")
            }
            other => tracing::info!("stream: {other:?}"),
        }
    }

    fn on_tick(&mut self, _state: &ClientState, _measure: &Measurements) {}
}

/// `--debug-offline-streaming-test`: open the camera and encode, sending
/// nowhere. A device that fails, opening or later, ends the test with its
/// reason (and, for the camera, the hint), reported as a [`Fault`] message.
async fn offline_test(
    opt: Stream,
    camera_config: CameraConfig,
    microphone_device: Option<String>,
) -> anyhow::Result<()> {
    let user_id = "offline-streaming-test".to_string();
    let (tx, mut rx) = mpsc::channel::<EncodedVideo>(10);
    let (audio_tx, mut audio_rx) = mpsc::channel::<Vec<u8>>(10);
    let (faults_tx, mut faults) = mpsc::unbounded_channel::<Fault>();
    let camera_faults = FaultSender::new(faults_tx.clone(), CaptureDevice::Camera, 0);
    let mut video_producer: Box<dyn Producer + Send> = if opt.send_test_pattern {
        Box::new(
            TestPatternSender::from_config(camera_config, user_id.clone(), tx.clone())
                .with_faults(camera_faults),
        )
    } else {
        Box::new(
            CameraDaemon::from_config(camera_config, user_id.clone(), tx.clone())
                .with_faults(camera_faults),
        )
    };
    if let Err(e) = video_producer.start() {
        anyhow::bail!("{e:#}\n{CAMERA_HINT}");
    }
    let mut microphone = MicrophoneDaemon::default().with_faults(FaultSender::new(
        faults_tx,
        CaptureDevice::Microphone,
        0,
    ));
    if let Some(audio_device) = microphone_device {
        microphone.start(audio_tx, audio_device, user_id)?;
    }
    loop {
        tokio::select! {
            data = rx.recv() => match data {
                Some(frame) => tracing::debug!("Received video from producer: {} bytes", frame.bytes.len()),
                None => return Ok(()),
            },
            Some(data) = audio_rx.recv() => {
                tracing::debug!("Received audio from producer: {} bytes", data.len());
            }
            Some(fault) = faults.recv() => {
                let _ = video_producer.stop();
                microphone.stop();
                match fault.device {
                    CaptureDevice::Camera => anyhow::bail!("{}\n{CAMERA_HINT}", fault.reason),
                    CaptureDevice::Microphone => anyhow::bail!("microphone: {}", fault.reason),
                }
            }
        }
    }
}
