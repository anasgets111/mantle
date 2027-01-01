//! `mantle.privacy` detects camera, microphone and screencast use (ADR-0034). Kernel `/dev/videoN`
//! opener detection (`video.rs`) covers raw V4L2 users; PipeWire camera consumers
//! (`Stream/Input/Video` linked to a camera source), microphones and screencasts come from
//! `audio::mixer`'s existing registry thread. Apps that capture the screen without PipeWire come from the
//! compositor reader, on niri. No second PipeWire connection, hardware thread, or
//! D-Bus proxy.

pub mod controller;
pub mod video;

pub use controller::{DirectCapture, PrivacyController};
