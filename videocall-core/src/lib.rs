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

//! The video-call client's control logic as one pure state machine, written
//! on Correcto, with its rules proved by Correcto's exhaustive checker.
//!
//! - [`model`]: `State`, `Event`, `Effect` and [`model::step`]. No I/O, no
//!   clock, no randomness. A driver feeds events and performs effects.
//! - [`classify`]: turns one inbound `PacketWrapper` into a model event, a
//!   media packet for the driver, or nothing. The model never sees protobuf.
//! - [`rules`]: the rules, as sentences and as checker properties.
//! - [`view`]: what a screen shows, as change-notifying slots.
//! - [`check`]: the hostile environment and the exploration configurations
//!   the tests run.
//!
//! The checked object is the shipped object: [`model::CallClient`] is what
//! the checker explores and what a driver runs.

#![warn(missing_docs)]

pub mod check;
pub mod classify;
pub mod model;
pub mod rules;
pub mod view;
