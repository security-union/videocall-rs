//! The glue between a client and this crate's algorithm, shared by the
//! browser (`videocall-client`) and native clients.
//! Behind the `client` feature, because the wire encoding needs the
//! protobuf types; the crate's core stays dependency-free without it.
//!
//! The viewer measures, the publisher decides:
//!
//! - [`viewer`]: every remote camera frame is fed to that stream's
//!   estimator when its packet arrives; its capacity and backlog ride on the
//!   periodic diagnostics report ([`wire`]).
//! - [`camera`]: our own camera's publisher. Reports about our camera stream
//!   come in keyed by viewer session; the encode loop asks it for a plan on
//!   every captured frame.
//!
//! Screen share and audio are not driven by it.

pub mod camera;
pub mod viewer;
pub mod wire;

/// Period of the diagnostics report every viewer sends about each stream it
/// receives (milliseconds). Also the report period the camera rate control
/// is built around (`videocall-rate-control`'s report interval).
pub const DIAGNOSTICS_REPORT_INTERVAL_MS: u64 = 500;

/// Camera periodic keyframe spacing (seconds). Converted to encoded frames
/// at the current tier's frame rate, so every tier keeps the same spacing in
/// time (150 frames at 30 fps).
pub const CAMERA_KEYFRAME_INTERVAL_SECS: f64 = 5.0;
