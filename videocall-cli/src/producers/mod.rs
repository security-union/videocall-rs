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

pub mod camera;
pub mod camera_rate;
pub mod encoder_thread;
pub mod microphone;
pub mod preview;
pub mod producer;
pub mod test_pattern_sender;

use tokio::sync::mpsc::UnboundedSender;

/// One encoded camera frame on its way to the relay: the serialized
/// `PacketWrapper` and whether it starts a group of pictures. The flag
/// comes from the encoder, so nothing downstream parses the packet to
/// learn it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideo {
    pub bytes: Vec<u8>,
    pub key: bool,
}
use videocall_core::model::CaptureDevice;

/// A capture daemon died while running: which device, which start of it
/// (the capture actor's generation) and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fault {
    pub device: CaptureDevice,
    pub generation: u64,
    pub reason: String,
}

/// Where a capture daemon reports its own death. A message on the capture
/// actor's fault queue, not a callback: the daemon decides nothing, the
/// actor checks the generation and tells the driver.
///
/// The queue is unbounded and that is safe: every daemon reports at most
/// once per start (see the `reported` guards at the call sites), and a
/// start is one core effect.
#[derive(Debug, Clone)]
pub struct FaultSender {
    tx: UnboundedSender<Fault>,
    device: CaptureDevice,
    generation: u64,
}

impl FaultSender {
    pub fn new(tx: UnboundedSender<Fault>, device: CaptureDevice, generation: u64) -> Self {
        Self {
            tx,
            device,
            generation,
        }
    }

    /// The capture actor's generation for this start.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Reports the death. Nobody listening (the actor is gone) is fine.
    pub fn report(&self, reason: impl Into<String>) {
        let _ = self.tx.send(Fault {
            device: self.device,
            generation: self.generation,
            reason: reason.into(),
        });
    }
}

/// Lives on a daemon thread's stack: if the thread unwinds from a panic it
/// reports a fault, so a crashed thread is never a silent stall.
pub struct PanicGuard {
    faults: Option<FaultSender>,
    what: &'static str,
}

impl PanicGuard {
    pub fn new(faults: Option<FaultSender>, what: &'static str) -> Self {
        Self { faults, what }
    }
}

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            if let Some(faults) = &self.faults {
                faults.report(format!("the {} thread crashed", self.what));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon thread that panics reports a fault; one that ends normally
    /// does not.
    #[test]
    fn a_panicking_thread_reports_a_fault() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let faults = FaultSender::new(tx, CaptureDevice::Camera, 7);
        let quiet = faults.clone();
        std::thread::spawn(move || {
            let _guard = PanicGuard::new(Some(quiet), "camera");
        })
        .join()
        .expect("no panic");
        assert!(rx.try_recv().is_err(), "a normal exit is not a fault");
        let crashed = std::thread::spawn(move || {
            let _guard = PanicGuard::new(Some(faults), "camera");
            panic!("boom");
        })
        .join();
        assert!(crashed.is_err());
        let fault = rx.try_recv().expect("a fault");
        assert_eq!(fault.device, CaptureDevice::Camera);
        assert_eq!(fault.generation, 7);
        assert!(fault.reason.contains("camera"), "{}", fault.reason);
    }
}
