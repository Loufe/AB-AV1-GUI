//! Open the named profile and private scratch space for a local contributor.

use std::path::PathBuf;

use crate::{Client, Profile, WorkerLifecycle, http::run_worker};

pub fn worker_cache() -> Result<PathBuf, String> {
    crfty_engine::startup::app_cache_dir()
        .map(|cache| cache.join("worker"))
        .ok_or_else(|| "No user cache directory".into())
}

pub fn run_contribution(
    name: &str,
    controller: Option<&Client>,
    lifecycle: WorkerLifecycle,
) -> Result<(), String> {
    let profile = Profile::load_worker(name)
        .map_err(|error| format!("Check the matching profile in the workers folder. {error}"))?;
    if controller.is_some_and(|client| !client.accepts_worker(&profile)) {
        return Err("Use the controller’s local tunnel port and a separate worker token.".into());
    }
    let scratch = match std::env::var_os("CRFTY_WORKER_SCRATCH") {
        Some(path) => PathBuf::from(path),
        None => {
            let base = worker_cache()?;
            std::fs::create_dir_all(&base).map_err(|error| {
                tracing::error!(kind = ?error.kind(), "Could not create worker cache");
                "Cannot create worker cache"
            })?;
            base
        }
    };
    run_worker(profile, &scratch, lifecycle)
}
