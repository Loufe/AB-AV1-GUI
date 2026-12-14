use crfty_engine::job::CancellationSource;
use crfty_network::{WorkerLifecycle, run_contribution, worker_cache};

pub(crate) fn run(name: &str) -> Result<(), String> {
    let cache = worker_cache().map_err(|error| error.to_string())?;
    crfty_engine::logging::init_masked(&cache.join("logs"));
    #[cfg(target_os = "linux")]
    let stop = {
        use signal_hook::consts::{SIGINT, SIGTERM};
        use std::sync::{Arc, atomic::AtomicBool};

        let flag = Arc::new(AtomicBool::new(false));
        for signal in [SIGINT, SIGTERM] {
            signal_hook::flag::register(signal, Arc::clone(&flag)).map_err(|error| {
                tracing::error!(signal, %error, "Cannot install worker shutdown handler");
                "Cannot install worker shutdown handler"
            })?;
        }
        CancellationSource::from_flag(flag)
    };
    #[cfg(not(target_os = "linux"))]
    let stop = CancellationSource::new();
    run_contribution(name, None, WorkerLifecycle::with_stop(stop))
        .map_err(|error| error.to_string())
}
