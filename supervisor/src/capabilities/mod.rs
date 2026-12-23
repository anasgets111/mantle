//! Lazy capability startup, signal routing, and command dispatch (ADR-0037, ADR-0070, ADR-0076).
//!
//! [`Capabilities`] owns every controller and channel, so `main.rs` does not grow per capability;
//! exhaustive start, push, and dispatch matches fail to compile at a missing arm.
//!
//! No trait or boxed registry: controllers differ (`snapshot`, async
//! `handle_signal`, or a channel), and `main.rs` needs concrete types. ADR-0037 decision 3 chose
//! static calls.
//!
//! **One flat child module per roster entry.** Shared names cover `shared::Capability`,
//! `mantle.<name>`, and command `capability`. Shared helpers live beside them, such as `dbus`, `logind`,
//! `sysfs`, `time` and `publish`; `polkit` lives in `crate::polkit`, and `shm_icons` beside its two consumers (ADR-0076).

pub use dbus::*;
pub use latest_writes::{LatestWrites, Writer};
pub use lifecycle::Capabilities;
use publish::{publish, replace, update};
pub use signals::Signal;
pub use sysfs::*;
pub use time::*;

pub mod android_connect;
pub mod appearance;
pub mod applications;
pub mod audio;
pub mod battery;
pub mod bluetooth;
pub mod brightness;
pub mod clock;
pub mod conversation;
mod dbus;
pub(crate) mod file_url;
pub mod folders;
pub mod idle;
pub mod keyboard;
mod latest_writes;
mod lifecycle;
pub mod lock;
pub(crate) mod logind;
pub mod mpris;
pub mod network;
pub mod notifications;
pub mod outputs;
pub mod polkit;
pub mod power;
pub mod privacy;
pub mod processes;
mod publish;
pub mod radio;
pub mod scale;
pub mod secrets;
pub(crate) mod shm_icons;
mod signals;
pub mod storage;
mod sysfs;
pub mod sysinfo;
#[cfg(test)]
pub(crate) mod test_support;
mod time;
pub mod tray;
pub mod updates;
pub mod windows;
mod worker;
pub mod workspaces;
