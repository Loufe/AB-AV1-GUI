//! Authenticated controller requests to a loopback coordinator.

#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
pub mod host;
mod http;
mod profile;
pub mod projection;
pub mod wire;

pub use http::{Client, RequestError, serve};
pub use profile::Profile;
