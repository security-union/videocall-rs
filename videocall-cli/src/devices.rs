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

//! The devices this machine has: microphones and speakers from cpal (the
//! backend the microphone and playback use), cameras from nokhwa. `info`
//! prints them; the call screen's device picker lists them.
//!
//! Every call here blocks on the OS (CoreAudio, ALSA, AVFoundation) and can
//! take a while with a USB or Bluetooth device attached: call it from a
//! blocking task, never from the screen or an actor's mailbox loop.
//!
//! Names come from the OS and from whatever a device reports about itself:
//! a screen sanitizes them before drawing.

use cpal::traits::{DeviceTrait, HostTrait};

/// One device: the id a start opens it by, and the name to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceEntry {
    /// For audio, the cpal device name; for a camera, its index (or name)
    /// as `--video-device-index` takes it.
    pub id: String,
    /// What the OS calls it.
    pub name: String,
    /// The OS default for its kind.
    pub default: bool,
}

/// Everything there is to pick from, and what could not be listed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceLists {
    pub microphones: Vec<DeviceEntry>,
    pub cameras: Vec<DeviceEntry>,
    pub speakers: Vec<DeviceEntry>,
    /// One line per list that failed, for the screen to show.
    pub errors: Vec<String>,
    /// Lists were read at least once (an empty list is then an answer).
    pub loaded: bool,
}

/// Audio inputs, the default first-class marked.
pub fn microphones() -> anyhow::Result<Vec<DeviceEntry>> {
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| d.name().ok());
    Ok(named(host.input_devices()?, default.as_deref()))
}

/// Audio outputs.
pub fn speakers() -> anyhow::Result<Vec<DeviceEntry>> {
    let host = cpal::default_host();
    let default = host.default_output_device().and_then(|d| d.name().ok());
    Ok(named(host.output_devices()?, default.as_deref()))
}

fn named(devices: impl Iterator<Item = cpal::Device>, default: Option<&str>) -> Vec<DeviceEntry> {
    let mut out: Vec<DeviceEntry> = Vec::new();
    for device in devices {
        let Ok(name) = device.name() else { continue };
        // cpal can list a device twice (one per host API stream); one row.
        if out.iter().any(|entry| entry.id == name) {
            continue;
        }
        out.push(DeviceEntry {
            default: Some(name.as_str()) == default,
            id: name.clone(),
            name,
        });
    }
    out
}

/// Cameras.
pub fn cameras() -> anyhow::Result<Vec<DeviceEntry>> {
    let backend = videocall_nokhwa::native_api_backend()
        .ok_or_else(|| anyhow::anyhow!("no camera backend on this platform"))?;
    let cameras = videocall_nokhwa::query(backend)?;
    Ok(cameras
        .into_iter()
        .map(|camera| DeviceEntry {
            id: camera.index().as_string(),
            name: camera.human_name(),
            default: false,
        })
        .collect())
}

/// All three lists; a list that fails is empty with an error line. Cameras
/// are listed only when `cameras_allowed` (the OS let us open one).
pub fn enumerate(cameras_allowed: bool) -> DeviceLists {
    let mut errors = Vec::new();
    let mut list = |what: &str, result: anyhow::Result<Vec<DeviceEntry>>| match result {
        Ok(list) => list,
        Err(e) => {
            errors.push(format!("{what}: {e:#}"));
            Vec::new()
        }
    };
    let microphones = list("microphones", microphones());
    let cameras = if cameras_allowed {
        list("cameras", cameras())
    } else {
        Vec::new()
    };
    let speakers = list("speakers", speakers());
    DeviceLists {
        microphones,
        cameras,
        speakers,
        errors,
        loaded: true,
    }
}
