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
//! The capture actor: one task that owns the microphone and the camera
//! (with its encoder), starts and stops them when the core says, and tells
//! the core what became of them.
//!
//! Its mailbox ([`CaptureMsg`]) is unbounded; only the driver writes to it,
//! one message per core effect. Two internal queues feed it too: a device
//! that finished opening, and [`Fault`]s, the daemons' reports that they
//! died while running (each daemon reports at most once per start). Every
//! start gets a generation; a report from an older start than the current
//! one is dropped, so a slow open that finishes after a stop never installs
//! itself and a late fault never fails the device's next start.
//!
//! Opening and stopping a device block (cpal, nokhwa, thread joins) and run
//! on blocking tasks, never on the actor. Encoded media goes straight from
//! the daemons into the transport's bounded media queues.
//!
//! What the core hears: `Event::Capture { Started | Failed }`, carrying the
//! core's start id from the `Start` it answers (so the core can tell a
//! report about an older start from one about its current start), with an
//! [`Input::Failure`] carrying the reason just before a `Failed`. A start
//! sent to an actor that is gone fails at once.
//!
//! A start names the device the user picked, or none for the one configured
//! at launch. A new start replaces whatever of that kind was opening or
//! running (a new generation, the old one stopped off the actor), so at most
//! one microphone and one camera capture at a time, whichever device they
//! are on. An unplugged device is its daemon's fault, so the core hears a
//! `Failed` about the start that was running.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};
use videocall_core::model::{CaptureDevice, CaptureReport, DeviceId, Event};

use super::{EventSender, Input};
use crate::cli_args::IndexKind;
use crate::producers::{
    camera::{CameraConfig, CameraDaemon},
    encoder_thread::EncoderControl,
    microphone::MicrophoneDaemon,
    producer::Producer,
    test_pattern_sender::TestPatternSender,
    EncodedVideo, Fault, FaultSender,
};

/// What capture needs to know.
#[derive(Clone)]
pub struct CaptureConfig {
    /// Input device name (`"default"` for the system default), or `None`.
    pub microphone: Option<String>,
    pub camera: Option<CameraConfig>,
    /// The settings for a camera picked mid-call when none was configured
    /// at launch, or `None` when the camera may not be opened at all.
    pub camera_defaults: Option<CameraConfig>,
    /// Send a test pattern instead of opening the camera (`stream`).
    pub test_pattern: bool,
}

/// What a start opens.
#[derive(Clone, Debug)]
enum Target {
    Microphone(String),
    Camera(CameraConfig),
}

/// The device a start opens: the picked one, else the one configured at
/// launch. A camera id is an index or a name, as `-v` takes it.
fn target(
    config: &CaptureConfig,
    device: CaptureDevice,
    chosen: Option<&str>,
) -> Result<Target, String> {
    match (device, chosen) {
        (CaptureDevice::Microphone, Some(name)) => Ok(Target::Microphone(name.to_string())),
        (CaptureDevice::Microphone, None) => config
            .microphone
            .clone()
            .map(Target::Microphone)
            .ok_or_else(|| "no microphone configured".into()),
        (CaptureDevice::Camera, Some(id)) => {
            let base = config.camera.as_ref().or(config.camera_defaults.as_ref());
            let Some(base) = base else {
                return Err("camera not allowed".into());
            };
            let index = id
                .parse::<IndexKind>()
                .map_err(|e| format!("bad camera id: {e}"))?;
            Ok(Target::Camera(CameraConfig {
                video_device_index: index,
                ..base.clone()
            }))
        }
        (CaptureDevice::Camera, None) => config
            .camera
            .clone()
            .map(Target::Camera)
            .ok_or_else(|| "no camera configured".into()),
    }
}

/// The capture actor's mailbox.
#[derive(Debug)]
pub enum CaptureMsg {
    /// meeting-api admitted us as this user; capture stamps it on packets.
    SetUser(String),
    /// Start under the core's start id, on the picked device (or the one
    /// configured at launch).
    Start(CaptureDevice, u32, Option<String>),
    Stop(CaptureDevice),
    /// Stop both devices and answer when done.
    Shutdown(oneshot::Sender<()>),
}

/// A device that is running.
enum Running {
    Microphone(MicrophoneDaemon),
    Camera(Box<dyn Producer + Send>),
}

impl Running {
    fn stop(self) {
        match self {
            Running::Microphone(mut mic) => mic.stop(),
            Running::Camera(mut camera) => {
                let _ = camera.stop();
            }
        }
    }
}

/// A device finished opening (or did not).
struct Opened {
    device: CaptureDevice,
    generation: u64,
    result: Result<Running, String>,
}

/// The handle. Cheap to clone; every method only sends.
#[derive(Clone)]
pub struct CaptureHandle {
    mailbox: mpsc::UnboundedSender<CaptureMsg>,
    events: EventSender,
    /// The microphone's input level (f32 bits); 0 while it is off.
    level: Arc<AtomicU32>,
}

impl CaptureHandle {
    /// Starts the actor. Encoded media goes to `audio` and `video`.
    pub fn spawn(
        config: CaptureConfig,
        control: Arc<EncoderControl>,
        audio: mpsc::Sender<Vec<u8>>,
        video: mpsc::Sender<EncodedVideo>,
        events: EventSender,
    ) -> Self {
        let (mailbox, rx) = mpsc::unbounded_channel();
        let level = Arc::new(AtomicU32::new(0));
        let (opened_tx, opened) = mpsc::unbounded_channel();
        let (faults_tx, faults) = mpsc::unbounded_channel();
        let actor = Actor {
            config,
            control,
            audio,
            video,
            events: events.clone(),
            level: level.clone(),
            user_id: None,
            mic: Slot::default(),
            camera: Slot::default(),
            opened_tx,
            faults_tx,
        };
        tokio::spawn(actor.run(rx, opened, faults));
        Self {
            mailbox,
            events,
            level,
        }
    }

    pub fn set_user(&self, user_id: &str) {
        let _ = self.mailbox.send(CaptureMsg::SetUser(user_id.to_string()));
    }

    /// Starts `device` on `chosen`; the core hears `Started` or `Failed`.
    pub fn start(&self, device: CaptureDevice, start: u32, chosen: Option<&DeviceId>) {
        let chosen = chosen.map(|id| id.0.clone());
        if self
            .mailbox
            .send(CaptureMsg::Start(device, start, chosen))
            .is_err()
        {
            warn!("capture actor gone; {device:?} fails");
            let events = self.events.clone();
            tokio::spawn(async move {
                events
                    .input(Input::Failure(format!("{}: capture stopped", name(device))))
                    .await;
                events
                    .send(Event::Capture {
                        device,
                        start,
                        report: CaptureReport::Failed,
                    })
                    .await;
            });
        }
    }

    /// Stops `device`. No report.
    pub fn stop(&self, device: CaptureDevice) {
        if device == CaptureDevice::Microphone {
            self.level.store(0, Ordering::Relaxed);
        }
        let _ = self.mailbox.send(CaptureMsg::Stop(device));
    }

    /// The microphone's input level, 0.0..=1.0.
    pub fn mic_level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    /// Stops both devices, bounded by `bound`.
    pub async fn shutdown(&self, bound: Duration) {
        let (done, wait) = oneshot::channel();
        if self.mailbox.send(CaptureMsg::Shutdown(done)).is_ok()
            && tokio::time::timeout(bound, wait).await.is_err()
        {
            warn!("capture still stopping after {bound:?}");
        }
        self.level.store(0, Ordering::Relaxed);
    }
}

fn name(device: CaptureDevice) -> &'static str {
    match device {
        CaptureDevice::Microphone => "microphone",
        CaptureDevice::Camera => "camera",
    }
}

/// One device's books.
#[derive(Default)]
struct Slot {
    generation: u64,
    /// The core's id for the current start; every report carries it.
    start: u32,
    running: Option<Running>,
}

impl Slot {
    /// A new generation: whatever was starting or running is now stale.
    fn next(&mut self) -> (u64, Option<Running>) {
        self.generation += 1;
        (self.generation, self.running.take())
    }
}

struct Actor {
    config: CaptureConfig,
    control: Arc<EncoderControl>,
    audio: mpsc::Sender<Vec<u8>>,
    video: mpsc::Sender<EncodedVideo>,
    events: EventSender,
    level: Arc<AtomicU32>,
    user_id: Option<String>,
    mic: Slot,
    camera: Slot,
    opened_tx: mpsc::UnboundedSender<Opened>,
    faults_tx: mpsc::UnboundedSender<Fault>,
}

/// Stops a device off the actor (it joins threads).
fn stop_later(running: Option<Running>) {
    if let Some(running) = running {
        tokio::task::spawn_blocking(move || running.stop());
    }
}

impl Actor {
    async fn run(
        mut self,
        mut mailbox: mpsc::UnboundedReceiver<CaptureMsg>,
        mut opened: mpsc::UnboundedReceiver<Opened>,
        mut faults: mpsc::UnboundedReceiver<Fault>,
    ) {
        loop {
            tokio::select! {
                biased;
                msg = mailbox.recv() => match msg {
                    Some(CaptureMsg::SetUser(user_id)) => self.user_id = Some(user_id),
                    Some(CaptureMsg::Start(device, start, chosen)) => {
                        self.start(device, start, chosen).await
                    }
                    Some(CaptureMsg::Stop(device)) => {
                        if device == CaptureDevice::Camera {
                            self.control.preview.end();
                        }
                        stop_later(self.slot(device).next().1)
                    }
                    Some(CaptureMsg::Shutdown(done)) => {
                        self.stop_all().await;
                        let _ = done.send(());
                        return;
                    }
                    None => {
                        self.stop_all().await;
                        return;
                    }
                },
                Some(open) = opened.recv() => self.opened(open).await,
                Some(fault) = faults.recv() => self.fault(fault).await,
            }
        }
    }

    fn slot(&mut self, device: CaptureDevice) -> &mut Slot {
        match device {
            CaptureDevice::Microphone => &mut self.mic,
            CaptureDevice::Camera => &mut self.camera,
        }
    }

    async fn failed(&mut self, device: CaptureDevice, start: u32, reason: String) {
        let text = format!("{}: {reason}", name(device));
        warn!("{text:?}");
        self.events.input(Input::Failure(text)).await;
        self.events
            .send(Event::Capture {
                device,
                start,
                report: CaptureReport::Failed,
            })
            .await;
    }

    async fn start(&mut self, device: CaptureDevice, start: u32, chosen: Option<String>) {
        let Some(user_id) = self.user_id.clone() else {
            // The core starts capture only after admission, so this is a bug
            // upstream; answer instead of hanging the device in Starting.
            self.failed(device, start, "asked for before admission".into())
                .await;
            return;
        };
        // Whatever was opening or running is replaced, on any device.
        let (generation, old) = self.slot(device).next();
        self.slot(device).start = start;
        stop_later(old);
        if device == CaptureDevice::Camera {
            self.control.preview.end();
        }
        let target = match target(&self.config, device, chosen.as_deref()) {
            Ok(target) => target,
            Err(reason) => {
                // The core only asks for devices it has; answer anyway.
                self.slot(device).next();
                self.failed(device, start, reason).await;
                return;
            }
        };
        let faults = FaultSender::new(self.faults_tx.clone(), device, generation);
        let opener: Box<dyn FnOnce() -> Result<Running, String> + Send> = match target {
            Target::Microphone(name) => {
                let mut daemon = MicrophoneDaemon::default()
                    .with_faults(faults)
                    .with_level(self.level.clone());
                let audio = self.audio.clone();
                Box::new(move || {
                    daemon
                        .start(audio, name, user_id)
                        .map(|()| Running::Microphone(daemon))
                        .map_err(|e| format!("{e:#}"))
                })
            }
            Target::Camera(config) => {
                let control = self.control.clone();
                control.preview.begin(generation);
                // Whoever sees our stream first needs a keyframe.
                control.force_keyframe.store(true, Ordering::Relaxed);
                let video = self.video.clone();
                let test_pattern = self.config.test_pattern;
                Box::new(move || {
                    let mut producer: Box<dyn Producer + Send> = if test_pattern {
                        Box::new(
                            TestPatternSender::from_config(config, user_id, video)
                                .with_control(control)
                                .with_faults(faults),
                        )
                    } else {
                        Box::new(
                            CameraDaemon::from_config(config, user_id, video)
                                .with_control(control)
                                .with_faults(faults),
                        )
                    };
                    producer
                        .start()
                        .map(|()| Running::Camera(producer))
                        .map_err(|e| format!("{e:#}"))
                })
            }
        };
        let opened = self.opened_tx.clone();
        tokio::spawn(async move {
            let result = match tokio::task::spawn_blocking(opener).await {
                Ok(result) => result,
                Err(e) => Err(format!("crashed while opening: {e}")),
            };
            let _ = opened.send(Opened {
                device,
                generation,
                result,
            });
        });
    }

    async fn opened(&mut self, open: Opened) {
        let Opened {
            device,
            generation,
            result,
        } = open;
        if self.slot(device).generation != generation {
            // Stopped (or restarted) while opening: never installed.
            if let Ok(stale) = result {
                stop_later(Some(stale));
            }
            return;
        }
        match result {
            Ok(running) => {
                self.slot(device).running = Some(running);
                info!("{} on", name(device));
                let start = self.slot(device).start;
                self.events
                    .send(Event::Capture {
                        device,
                        start,
                        report: CaptureReport::Started,
                    })
                    .await;
            }
            Err(reason) => {
                let start = self.slot(device).start;
                self.slot(device).next();
                if device == CaptureDevice::Camera {
                    self.control.preview.end();
                }
                self.failed(device, start, reason).await;
            }
        }
    }

    async fn fault(&mut self, fault: Fault) {
        let slot = self.slot(fault.device);
        if slot.generation != fault.generation || slot.running.is_none() {
            return;
        }
        let start = slot.start;
        let (_, running) = slot.next();
        stop_later(running);
        match fault.device {
            CaptureDevice::Microphone => self.level.store(0, Ordering::Relaxed),
            CaptureDevice::Camera => self.control.preview.end(),
        }
        self.failed(fault.device, start, fault.reason).await;
    }

    async fn stop_all(&mut self) {
        let mic = self.mic.next().1;
        let camera = self.camera.next().1;
        self.control.preview.end();
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(mic) = mic {
                mic.stop();
            }
            if let Some(camera) = camera {
                camera.stop();
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::queue;
    use crate::producers::camera_rate::CameraRate;

    fn actor_without_devices() -> (CaptureHandle, mpsc::Receiver<Input>) {
        let (events, rx) = queue();
        let (audio, _) = mpsc::channel(1);
        let (video, _) = mpsc::channel(1);
        let control = Arc::new(EncoderControl::new(Arc::new(CameraRate::new(1_000, 30))));
        let handle = CaptureHandle::spawn(
            CaptureConfig {
                microphone: None,
                camera: None,
                camera_defaults: None,
                test_pattern: false,
            },
            control,
            audio,
            video,
            events,
        );
        (handle, rx)
    }

    /// A device the core asks for that cannot start is reported as failed,
    /// with the reason first; it never hangs in Starting.
    #[tokio::test]
    async fn an_unconfigured_device_fails_with_a_reason() {
        let (capture, mut rx) = actor_without_devices();
        capture.set_user("me@x");
        capture.start(CaptureDevice::Camera, 7, None);
        let first = rx.recv().await.expect("an input");
        assert!(
            matches!(&first, Input::Failure(text) if text.starts_with("camera")),
            "{first:?}"
        );
        assert_eq!(
            rx.recv().await,
            Some(Input::Event(Event::Capture {
                device: CaptureDevice::Camera,
                start: 7,
                report: CaptureReport::Failed
            }))
        );
    }

    /// A fault from the running start fails the device; a fault from an
    /// older start (or after a stop) is dropped.
    #[tokio::test]
    async fn faults_are_checked_against_the_generation() {
        let (events, mut rx) = queue();
        let (audio, _) = mpsc::channel(1);
        let (video, _) = mpsc::channel(1);
        let (opened_tx, _opened) = mpsc::unbounded_channel();
        let (faults_tx, _faults) = mpsc::unbounded_channel();
        let mut actor = Actor {
            config: CaptureConfig {
                microphone: None,
                camera: None,
                camera_defaults: None,
                test_pattern: false,
            },
            control: Arc::new(EncoderControl::new(Arc::new(CameraRate::new(1_000, 30)))),
            audio,
            video,
            events,
            level: Arc::new(AtomicU32::new(0)),
            user_id: None,
            mic: Slot::default(),
            camera: Slot::default(),
            opened_tx,
            faults_tx,
        };
        // Generation 2 is running (a stand-in daemon that was never started).
        actor.mic.generation = 2;
        actor.mic.start = 5;
        actor.mic.running = Some(Running::Microphone(MicrophoneDaemon::default()));
        let fault = |generation| Fault {
            device: CaptureDevice::Microphone,
            generation,
            reason: "unplugged".into(),
        };
        actor.fault(fault(1)).await;
        assert!(rx.try_recv().is_err(), "a stale fault is dropped");
        assert!(actor.mic.running.is_some());
        actor.fault(fault(2)).await;
        assert!(matches!(rx.try_recv(), Ok(Input::Failure(_))));
        assert_eq!(
            rx.try_recv().ok(),
            Some(Input::Event(Event::Capture {
                device: CaptureDevice::Microphone,
                start: 5,
                report: CaptureReport::Failed
            }))
        );
        assert!(actor.mic.running.is_none());
        actor.fault(fault(2)).await;
        assert!(rx.try_recv().is_err(), "reported once");
    }

    /// A start sent to an actor that is gone still fails, instead of
    /// leaving the core waiting.
    #[tokio::test]
    async fn a_gone_actor_still_answers() {
        let (capture, mut rx) = actor_without_devices();
        capture.shutdown(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        capture.start(CaptureDevice::Microphone, 3, None);
        let mut saw_failed = false;
        while let Ok(Some(input)) = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await {
            saw_failed |= input
                == Input::Event(Event::Capture {
                    device: CaptureDevice::Microphone,
                    start: 3,
                    report: CaptureReport::Failed,
                });
        }
        assert!(saw_failed);
    }

    fn camera(index: IndexKind) -> CameraConfig {
        CameraConfig {
            width: 1280,
            height: 720,
            framerate: 30,
            video_device_index: index,
            frame_format: videocall_nokhwa::utils::FrameFormat::NV12,
            bitrate_kbps: 1_000,
            cpu_used: 8,
        }
    }

    /// A start opens the picked device, else the one configured at launch;
    /// a camera picked without `-v` uses the defaults, and none at all when
    /// the camera may not be opened.
    #[test]
    fn a_start_opens_the_picked_device() {
        let config = CaptureConfig {
            microphone: Some("default".into()),
            camera: None,
            camera_defaults: Some(camera(IndexKind::Index(0))),
            test_pattern: false,
        };
        let mic = |chosen| match target(&config, CaptureDevice::Microphone, chosen) {
            Ok(Target::Microphone(name)) => name,
            other => panic!("{other:?}"),
        };
        assert_eq!(mic(None), "default");
        assert_eq!(mic(Some("USB Mic")), "USB Mic");
        match target(&config, CaptureDevice::Camera, Some("2")) {
            Ok(Target::Camera(camera)) => {
                assert!(matches!(camera.video_device_index, IndexKind::Index(2)))
            }
            other => panic!("{other:?}"),
        }
        assert!(target(&config, CaptureDevice::Camera, None).is_err());
        let denied = CaptureConfig {
            camera_defaults: None,
            ..config.clone()
        };
        assert!(target(&denied, CaptureDevice::Camera, Some("0")).is_err());
        let configured = CaptureConfig {
            camera: Some(camera(IndexKind::Index(1))),
            ..denied
        };
        match target(&configured, CaptureDevice::Camera, Some("FaceTime")) {
            Ok(Target::Camera(camera)) => assert!(matches!(
                camera.video_device_index,
                IndexKind::String(ref name) if name == "FaceTime"
            )),
            other => panic!("{other:?}"),
        }
    }

    /// A picked camera that may not open fails at once, under its start id,
    /// with the reason first: the core never waits on it.
    #[tokio::test]
    async fn a_picked_camera_that_cannot_open_fails_under_its_start() {
        let (capture, mut rx) = actor_without_devices();
        capture.set_user("me@x");
        capture.start(CaptureDevice::Camera, 4, Some(&DeviceId::new("0")));
        assert!(matches!(rx.recv().await, Some(Input::Failure(_))));
        assert_eq!(
            rx.recv().await,
            Some(Input::Event(Event::Capture {
                device: CaptureDevice::Camera,
                start: 4,
                report: CaptureReport::Failed
            }))
        );
    }
}
