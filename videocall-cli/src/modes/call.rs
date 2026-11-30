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

//! `videocall-cli meeting join`.

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use videocall_cli::auth::store::Store;
use videocall_cli::auth::{ApiOrigin, Credentials};
use videocall_cli::call::state::UiCommand;
use videocall_cli::call::tui::scene::{level, LabelCache, Scene};
use videocall_cli::call::tui::{self, TuiOptions};
use videocall_cli::call::{self, CallHandle, CallOptions};
use videocall_cli::cli_args::{IndexKind, JoinMeetingArgs, VALID_FRAMERATES};
use videocall_cli::devices::DeviceEntry;
use videocall_cli::logging;
use videocall_cli::producers::camera::CameraConfig;
use videocall_cli::session;
use videocall_core::view::{Connection, Phase, Slot};

/// Joins a meeting. `camera_allowed` is false if the OS denied camera access.
pub async fn join(opt: JoinMeetingArgs, camera_allowed: bool) -> anyhow::Result<()> {
    let interactive = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if !opt.debug_no_tui && !interactive {
        anyhow::bail!(
            "`meeting join` draws a terminal UI and needs an interactive terminal on stdin and \
             stdout; to send audio and video without one, use `videocall-cli stream`"
        );
    }
    // A camera picked mid-call opens with the same settings.
    let camera_defaults = if camera_allowed {
        Some(camera_settings(&opt, IndexKind::Index(0))?)
    } else {
        None
    };
    let microphone = videocall_cli::cli_args::microphone_device(&opt.audio_device);

    let log_path = opt
        .log_file
        .clone()
        .or_else(logging::default_call_log)
        .ok_or_else(|| anyhow::anyhow!("no log location: set HOME or pass --log-file"))?;
    let log = logging::open_log(&log_path)
        .map_err(|e| anyhow::anyhow!("can't open the log file {}: {e}", log_path.display()))?;
    logging::init_file(&log)?;
    tracing::info!(
        "videocall-cli meeting join starting; meeting {}",
        opt.meeting_id
    );
    let cameras = listed_cameras(camera_allowed).await;
    let camera = camera_config(&opt, camera_allowed, &cameras)?;

    let api = ApiOrigin::from_url(&opt.api.api_url)?;
    let relays = videocall_cli::relays::Relays::parse(&opt.url)?;
    let creds = Credentials::load(Store::open_configured()?, api).await?;
    let options = CallOptions {
        relays,
        meeting_id: opt.meeting_id.clone(),
        display_name: opt.display_name.clone(),
        insecure_skip_verify: opt.insecure_skip_verify,
        keylog: opt.keylog,
        microphone,
        start_unmuted: opt.unmuted,
        camera,
        camera_defaults,
        audio_output: opt.audio_output_device.clone(),
        max_decoded_peers: opt.max_decoded_peers,
        invite_url: opt.invite_url(),
    };

    let handle = call::start(options, creds);
    let last = if opt.debug_no_tui {
        plain_lines(handle).await
    } else {
        let options = TuiOptions {
            insecure: opt.insecure_skip_verify,
            own_name: opt.display_name.as_deref().map(std::sync::Arc::from),
            ..opt.tui.clone().into()
        };
        with_tui(handle, options, &log, &log_path).await?
    };
    match &last.phase {
        Phase::Ended {
            reason,
            error: true,
        } => Err(anyhow::anyhow!("{reason} (log: {})", log_path.display())),
        Phase::Ended { reason, .. } => {
            let now_ms = session::mono_ms_at(Instant::now());
            let elapsed = last
                .connected_at_ms
                .map(|at| {
                    format!(
                        " after {}",
                        clock(Duration::from_millis(now_ms.saturating_sub(at)))
                    )
                })
                .unwrap_or_default();
            println!("{reason}{elapsed}.");
            Ok(())
        }
        other => Err(anyhow::anyhow!("call stopped in state {other:?}")),
    }
}

/// How long the pipeline may take to wind down after the screen closes:
/// the core waits up to 3 s for `leave_meeting`, then capture and the
/// connections get 3 s to stop.
const PIPELINE_EXIT: Duration = Duration::from_secs(12);

/// Waits up to [`PIPELINE_EXIT`] for the call pipeline to end. The terminal
/// is already restored, so an interrupt meanwhile exits at once.
async fn wait_for_pipeline(handle: &mut CallHandle) {
    tokio::select! {
        finished = tokio::time::timeout(PIPELINE_EXIT, &mut handle.task) => {
            if finished.is_err() {
                handle.task.abort();
                tracing::warn!("call pipeline did not stop within {PIPELINE_EXIT:?}");
            }
        }
        never = videocall_cli::exit::exit_on_interrupt("the call to end") => never,
    }
}

/// Runs the call screen with fd 2 pointed at the log, then waits for the
/// pipeline to finish. Returns the connection slot's last value.
async fn with_tui(
    mut handle: CallHandle,
    options: TuiOptions,
    log: &std::fs::File,
    log_path: &std::path::Path,
) -> anyhow::Result<Connection> {
    let screen = {
        let _redirect = logging::StderrRedirect::to(log)?;
        tui::run(handle.screen.clone(), handle.commands.clone(), options).await
    };
    // The screen is gone, but the call may not be: it returned on an error,
    // or Leave outlived its 3 s wait. A second Leave is harmless.
    let _ = handle.commands.try_send(UiCommand::Leave);
    wait_for_pipeline(&mut handle).await;
    if let Err(e) = screen {
        tracing::error!("call screen failed: {e:#}");
        anyhow::bail!(
            "the call screen failed: {e:#} (details in {})",
            log_path.display()
        );
    }
    Ok(handle.screen.slots.connection.get())
}

/// How long listing the cameras may take before the call joins without one.
const CAMERA_LISTING: Duration = Duration::from_secs(5);

/// The cameras the OS lists, in its order. Empty when access was denied, or
/// when listing failed or took longer than [`CAMERA_LISTING`].
async fn listed_cameras(camera_allowed: bool) -> Vec<DeviceEntry> {
    if !camera_allowed {
        return Vec::new();
    }
    let listing = tokio::task::spawn_blocking(videocall_cli::devices::cameras);
    match tokio::time::timeout(CAMERA_LISTING, listing).await {
        Ok(Ok(Ok(cameras))) => cameras,
        Ok(Ok(Err(e))) => {
            tracing::warn!("can't list cameras, joining without one: {e:#}");
            Vec::new()
        }
        Ok(Err(e)) => {
            tracing::warn!("camera listing failed, joining without one: {e}");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("listing cameras took over {CAMERA_LISTING:?}, joining without one");
            Vec::new()
        }
    }
}

/// The camera the `c` key turns on: `-v`, else the first of `cameras`.
/// `None` when access was denied or there is no camera.
fn camera_config(
    opt: &JoinMeetingArgs,
    camera_allowed: bool,
    cameras: &[DeviceEntry],
) -> anyhow::Result<Option<CameraConfig>> {
    if !camera_allowed {
        tracing::warn!("camera access denied; the camera toggle is disabled");
        return Ok(None);
    }
    let index = match &opt.video_device_index {
        Some(index) => index.clone(),
        None => match cameras.first() {
            Some(first) => first.id.parse::<IndexKind>()?,
            None => {
                tracing::warn!("no camera found; the camera toggle is disabled");
                return Ok(None);
            }
        },
    };
    camera_settings(opt, index).map(Some)
}

/// The camera settings `--camera-*` asks for, on the camera `index`.
fn camera_settings(opt: &JoinMeetingArgs, index: IndexKind) -> anyhow::Result<CameraConfig> {
    let (width, height) = opt.camera.dimensions().map_err(anyhow::Error::msg)?;
    if !VALID_FRAMERATES.contains(&opt.camera.fps) {
        anyhow::bail!(
            "invalid framerate: {}, we currently support only {VALID_FRAMERATES:?}",
            opt.camera.fps
        );
    }
    Ok(CameraConfig {
        width,
        height,
        framerate: opt.camera.fps,
        video_device_index: index,
        frame_format: opt.camera.frame_format,
        bitrate_kbps: opt.camera.bitrate_kbps,
        cpu_used: opt.camera.vp9_cpu_used,
    })
}

fn clock(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// `--debug-no-tui`: one line per state change and a peer summary every few
/// seconds. Ctrl-C leaves, a second one exits. For testing the
/// pipeline without the TUI; names are sanitized as the TUI sanitizes
/// them, and the end is bounded like the TUI's.
async fn plain_lines(mut handle: CallHandle) -> Connection {
    let mut last_conn = None;
    let mut last_summary = Instant::now() - Duration::from_secs(60);
    let mut leaving = false;
    let mut labels = LabelCache::default();
    loop {
        let scene = Scene::read(&handle.screen, Instant::now(), &mut labels);
        if last_conn.as_ref() != Some(&scene.conn) {
            println!("[{}] {:?}", scene.meeting_id, scene.conn);
            last_conn = Some(scene.conn.clone());
        }
        if matches!(scene.conn, Phase::Ended { .. }) || handle.screen.is_closed() {
            wait_for_pipeline(&mut handle).await;
            return handle.screen.slots.connection.get();
        }
        if last_summary.elapsed() >= Duration::from_secs(3) {
            last_summary = Instant::now();
            let peers: Vec<String> = scene
                .peers
                .iter()
                .map(|p| {
                    let name = &p.label;
                    let stats = p.stats;
                    format!(
                        "{name} [{:?} mic:{} cam:{} lvl:{:.2} {}fps {}kbps {}.{}%loss]",
                        p.status(),
                        p.audio_enabled(),
                        p.video_enabled(),
                        level(&p.level),
                        stats.fps,
                        stats.kbps,
                        stats.loss_permille / 10,
                        stats.loss_permille % 10
                    )
                })
                .collect();
            println!(
                "rtt:{} mic:{} cam:{} peers({}): {}",
                scene.rtt_ms.map_or("-".into(), |r| format!("{r}ms")),
                scene.local.mic_on,
                scene.local.cam_on,
                peers.len(),
                peers.join(", ")
            );
            // Decode every peer at a small size so status and stats are real.
            let visible = scene.peers.iter().map(|p| (p.session_id, 64, 36)).collect();
            let _ = handle.commands.try_send(UiCommand::SetVisible(visible));
        }
        tokio::select! {
            () = handle.screen.changed() => {}
            // The summary is due every 3 s even when nothing changed.
            () = tokio::time::sleep(Duration::from_secs(3)) => {}
            _ = videocall_cli::exit::interrupted(), if !leaving => {
                leaving = true;
                println!("leaving... (interrupt again to exit now)");
                let _ = handle.commands.send(UiCommand::Leave).await;
            }
            never = videocall_cli::exit::exit_on_interrupt("the meeting to be left"), if leaving => never,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use videocall_cli::cli_args::{MeetingCommand, Mode, Opt};

    fn join_args(extra: &[&str]) -> JoinMeetingArgs {
        let argv = ["videocall-cli", "meeting", "join", "--meeting-id", "m1"];
        let opt = Opt::try_parse_from(argv.iter().chain(extra)).expect("parses");
        let Mode::Meeting(MeetingCommand::Join(join)) = opt.mode else {
            panic!("expected meeting join");
        };
        *join
    }

    fn camera(id: &str) -> DeviceEntry {
        DeviceEntry {
            id: id.into(),
            name: format!("Camera {id}"),
            default: false,
        }
    }

    fn index(config: Option<CameraConfig>) -> String {
        match config.expect("a camera").video_device_index {
            IndexKind::Index(index) => format!("index {index}"),
            IndexKind::String(name) => format!("name {name}"),
        }
    }

    #[test]
    fn without_v_the_first_listed_camera_is_used() {
        let cameras = [camera("1"), camera("0")];
        let config = camera_config(&join_args(&[]), true, &cameras).expect("valid");
        assert_eq!(index(config), "index 1");
    }

    #[test]
    fn a_camera_listed_by_name_keeps_its_name() {
        let cameras = [camera("ABC-123")];
        let config = camera_config(&join_args(&[]), true, &cameras).expect("valid");
        assert_eq!(index(config), "name ABC-123");
    }

    #[test]
    fn no_listed_camera_gives_none() {
        let config = camera_config(&join_args(&[]), true, &[]).expect("valid");
        assert!(config.is_none());
    }

    #[test]
    fn denied_access_gives_none_even_with_v() {
        let cameras = [camera("0")];
        assert!(camera_config(&join_args(&[]), false, &cameras)
            .expect("valid")
            .is_none());
        assert!(camera_config(&join_args(&["-v", "2"]), false, &cameras)
            .expect("valid")
            .is_none());
    }

    #[test]
    fn v_wins_over_the_listed_cameras() {
        let cameras = [camera("0"), camera("1")];
        let config = camera_config(&join_args(&["-v", "1"]), true, &cameras).expect("valid");
        assert_eq!(index(config), "index 1");
        // `-v` is used even when the list is empty (listing failed).
        let config = camera_config(&join_args(&["-v", "3"]), true, &[]).expect("valid");
        assert_eq!(index(config), "index 3");
    }

    #[test]
    fn denied_access_lists_no_cameras() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        assert!(rt.block_on(listed_cameras(false)).is_empty());
    }
}
