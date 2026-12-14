//! Open the named profile and private scratch space for a local contributor.

use std::{fmt, path::PathBuf};

use crate::{
    Client, Profile, WorkerError, WorkerLifecycle, http::run_worker, profile::ProfileError,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContributionError {
    Profile(ProfileError),
    EndpointMismatch,
    NoCacheDirectory,
    CreateCacheDirectory,
    Worker(WorkerError),
}

impl fmt::Display for ContributionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Profile(error) => {
                return write!(
                    f,
                    "Check the matching profile in the workers folder. {error}"
                );
            }
            Self::EndpointMismatch => {
                "Use the controller’s local tunnel port and a separate worker token."
            }
            Self::NoCacheDirectory => "No user cache directory",
            Self::CreateCacheDirectory => "Cannot create worker cache",
            Self::Worker(error) => return error.fmt(f),
        })
    }
}

impl std::error::Error for ContributionError {}

pub fn worker_cache() -> Result<PathBuf, ContributionError> {
    crfty_engine::startup::app_cache_dir()
        .map(|cache| cache.join("worker"))
        .ok_or(ContributionError::NoCacheDirectory)
}

pub fn run_contribution(
    name: &str,
    controller: Option<&Client>,
    lifecycle: WorkerLifecycle,
) -> Result<(), ContributionError> {
    let profile = Profile::load_worker(name).map_err(ContributionError::Profile)?;
    if controller.is_some_and(|client| !client.accepts_worker(&profile)) {
        return Err(ContributionError::EndpointMismatch);
    }
    let scratch = match std::env::var_os("CRFTY_WORKER_SCRATCH") {
        Some(path) => PathBuf::from(path),
        None => {
            let base = worker_cache()?;
            std::fs::create_dir_all(&base).map_err(|error| {
                tracing::error!(kind = ?error.kind(), "Could not create worker cache");
                ContributionError::CreateCacheDirectory
            })?;
            base
        }
    };
    run_worker(profile, &scratch, lifecycle).map_err(ContributionError::Worker)
}
