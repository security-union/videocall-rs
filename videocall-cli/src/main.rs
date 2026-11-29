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

use clap::Parser;
mod modes;

use modes::info::get_info;
use modes::stream::stream;
use tracing::debug;
use videocall_cli::cli_args::{Info, MeetingCommand, Mode, Opt, StreamStart};

/// Asks the OS for camera access (a prompt on macOS). True if granted.
async fn camera_permission() -> bool {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    // Wrap the sender in an Arc<Mutex<Option>> to allow mutable access in the closure.
    let sender_lock = std::sync::Arc::new(std::sync::Mutex::new(Some(sender)));
    debug!("Asking for permission to camera");
    videocall_nokhwa::nokhwa_initialize(move |x| {
        if let Ok(mut sender_option) = sender_lock.lock() {
            // Take the sender out of the Option and send the value
            if let Some(sender) = sender_option.take() {
                let _ = sender.send(x); // Ignore the result to avoid panics
            }
        }
    });
    let granted = receiver.await.unwrap_or(false);
    debug!("camera permission granted: {granted}");
    granted
}

#[cfg(target_os = "macos")]
fn macos_camera_hint() {
    println!("*Attention: to select a camera on MacOS please use the UUID in the Extras field as the name as opposed to the actual Name.\n");
}

#[cfg(not(target_os = "macos"))]
fn macos_camera_hint() {}

/// The mode runs on a runtime whose shutdown is bounded: a capture device
/// hung in `stop` must not keep the process alive after the call ended.
fn main() -> anyhow::Result<()> {
    videocall_cli::exit::run_bounded(run(), videocall_cli::exit::RUNTIME_SHUTDOWN)?
}

async fn run() -> anyhow::Result<()> {
    let opt = Opt::parse();

    match opt.mode {
        // Auth and meeting commands need no camera, so they skip the permission prompt.
        Mode::Auth(auth) => {
            videocall_cli::logging::init_stderr();
            videocall_cli::auth::run(&auth.command).await
        }
        // `meeting join` logs to a file (it owns the terminal) and asks for
        // the camera without exiting on a refusal.
        Mode::Meeting(MeetingCommand::Join(join)) => {
            let camera_allowed = camera_permission().await;
            modes::call::join(*join, camera_allowed).await
        }
        Mode::Meeting(command) => {
            videocall_cli::logging::init_stderr();
            videocall_cli::meeting::run(&command).await
        }
        Mode::Stream(s) => {
            videocall_cli::logging::init_stderr();
            match s.start() {
                // The pattern opens no camera: no prompt, no `-v`.
                StreamStart::TestPattern => {}
                StreamStart::Camera | StreamStart::ListCameras => {
                    macos_camera_hint();
                    if !camera_permission().await {
                        anyhow::bail!(
                            "camera access was denied; `stream` can't run without a camera \
                             (or pass --debug-send-test-pattern)"
                        );
                    }
                }
            }
            if s.start() == StreamStart::ListCameras {
                println!("No camera selected. Available cameras:");
                get_info(Info {
                    list_cameras: true,
                    list_audio_devices: false,
                    list_formats: None,
                    list_resolutions: None,
                })
                .await?;
                println!(
                    "\nPlease run the command again with --video-device-index <INDEX>, \
                     or --debug-send-test-pattern"
                );
                return Ok(());
            }
            stream(s).await
        }
        Mode::Info(i) => {
            videocall_cli::logging::init_stderr();
            macos_camera_hint();
            if !camera_permission().await {
                anyhow::bail!("camera access was denied");
            }
            get_info(i).await
        }
    }
}
