//! Authenticated controller and worker requests to a loopback coordinator.

#![forbid(unsafe_code)]

mod contribution;
#[cfg(target_os = "linux")]
pub mod host;
mod http;
mod profile;
pub mod wire;

pub use contribution::{ContributionError, run_contribution, worker_cache};
pub use http::{
    Client, MAX_SEARCH_CHARS, RequestError, TransportError, WorkerError, WorkerFailure,
    WorkerLifecycle, WorkerPhase, WorkerProgress, WorkerShutdown, WorkerSnapshot, serve,
};
pub use profile::{Profile, ProfileError};
