use std::{
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::RecvTimeoutError,
    },
    time::Duration,
};

use crfty_core::{
    QueueItemState, RunTotals, SessionCommand, SessionState, ToolAvailability, ToolVerification,
};
use crfty_engine::{
    coordinator::{EngineConnection, EngineOptions, SleepPolicy},
    driver::read_model::{ReadHealth, ReadModel, ReadNotice},
    job::CancellationSource,
    libraries::Libraries,
    startup::start_engine,
};
use signal_hook::consts::{SIGINT, SIGTERM};

const SIGNAL_POLL: Duration = Duration::from_millis(100);

pub(crate) fn serve() -> Result<ExitCode, String> {
    use crfty_network::{Profile, host::Host};

    let profile = Profile::load_server().map_err(|error| error.to_string())?;
    let libraries = Profile::load_libraries().map_err(|error| error.to_string())?;
    let (stop, mut options) = service_options(libraries)?;
    options.workers = profile.worker_pool();
    let (owner, connection) = start_engine(SleepPolicy::Allow, options, || {})?.into_parts();
    let result = Host::start(connection)
        .map_err(|error| error.to_string())
        .and_then(|host| {
            let host = Arc::new(host);
            let handler = Arc::clone(&host);
            let serving = crfty_network::serve(
                profile,
                || stop.load(Ordering::Relaxed) != 0 || host.is_finished(),
                move |request| handler.handle(request),
            )
            .map_err(|error| error.to_string());
            let shutdown = Arc::try_unwrap(host)
                .map_err(|_| "Controller requests still active at shutdown".to_owned())
                .and_then(|host| host.shutdown().map_err(|error| error.to_string()));
            serving.and(shutdown)
        });
    finish(owner, result.map(|()| ExitCode::SUCCESS))
}

pub(crate) fn confirm_stopped(run_id: crfty_core::RunId) -> Result<ExitCode, String> {
    let (_, options) = service_options(
        crfty_network::Profile::load_libraries().map_err(|error| error.to_string())?,
    )?;
    let (owner, engine) = start_engine(SleepPolicy::Allow, options, || {})?.into_parts();
    let result = match engine
        .commands
        .submit_session(SessionCommand::ConfirmWorkerStopped { run_id })
    {
        Ok(()) => Ok(ExitCode::SUCCESS),
        Err(crfty_engine::driver::CommandError::Rejected { reason }) => Err(reason),
        Err(_) => Err("Could not confirm the worker stop. Check the queue before retrying.".into()),
    };
    finish(owner, result)
}

pub(crate) fn run() -> Result<ExitCode, String> {
    let (stop, options) = service_options(Libraries::default())?;
    let (owner, mut engine) = start_engine(SleepPolicy::Allow, options, || {})?.into_parts();
    let result = run_queue(&mut engine, &stop);
    finish(owner, result)
}

fn service_options(libraries: Libraries) -> Result<(Arc<AtomicUsize>, EngineOptions), String> {
    let flag = Arc::new(AtomicUsize::new(0));
    let recovery = Arc::new(AtomicBool::new(false));
    for (signal, status) in [(SIGINT, 130), (SIGTERM, 143)] {
        signal_hook::flag::register(signal, Arc::clone(&recovery))
            .map_err(|error| format!("Could not register recovery cancellation: {error}"))?;
        signal_hook::flag::register_usize(signal, Arc::clone(&flag), status)
            .map_err(|error| format!("Could not register shutdown signal: {error}"))?;
    }
    Ok((
        flag,
        EngineOptions {
            libraries,
            recovery: CancellationSource::from_flag(recovery),
            ..EngineOptions::default()
        },
    ))
}

fn finish(
    owner: crfty_engine::coordinator::EngineOwner,
    result: Result<ExitCode, String>,
) -> Result<ExitCode, String> {
    // BeginShutdown latches Force Stop before joining the process supervisor.
    if let Err(error) = owner.shutdown() {
        if let Err(reason) = result {
            return Err(format!("{reason}. Engine shutdown failed: {error}"));
        }
        return Err(format!("Engine shutdown failed: {error}"));
    }
    result
}

fn run_queue(engine: &mut EngineConnection, stop: &AtomicUsize) -> Result<ExitCode, String> {
    if let Ok(status @ 1..) = u8::try_from(stop.load(Ordering::Relaxed)) {
        return Ok(ExitCode::from(status));
    }
    // Startup publishes the recovered queue and any degraded state before returning.
    let mut model = ReadModel::default();
    for event in engine.events.try_iter() {
        model.apply(event);
    }
    if model.snapshot.durable.has_active_item() {
        return Err("An interrupted job still requires recovery".to_owned());
    }
    match &model.health {
        ReadHealth::Starting | ReadHealth::Reconnecting => {
            return Err("Engine startup snapshot unavailable".to_owned());
        }
        ReadHealth::Degraded(_) | ReadHealth::Fatal(_) => {
            return Err("Engine unavailable at startup".to_owned());
        }
        ReadHealth::Ready => {}
    }
    if !model
        .snapshot
        .durable
        .queue
        .iter()
        .any(|item| matches!(item.state, QueueItemState::Queued))
    {
        return Ok(ExitCode::SUCCESS);
    }
    if stop.load(Ordering::Relaxed) == 0 {
        engine
            .commands
            .submit_session(SessionCommand::Start)
            .map_err(|error| format!("Could not start the queue: {error}"))?;
    }
    loop {
        let status = stop.load(Ordering::Relaxed);
        if status != 0 {
            return Ok(ExitCode::from(
                u8::try_from(status).map_err(|_| "Invalid signal exit status")?,
            ));
        }
        let event = match engine.events.recv_timeout(SIGNAL_POLL) {
            Ok(event) => event,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                model.health = ReadHealth::Reconnecting;
                if !engine
                    .reconnect_events()
                    .map_err(|error| format!("Engine disconnected: {error}"))?
                {
                    std::thread::sleep(SIGNAL_POLL);
                }
                continue;
            }
        };
        let reconnecting = model.health == ReadHealth::Reconnecting;
        let changes = model.apply(event);
        match (&model.health, changes.notice) {
            (ReadHealth::Degraded(_), _) if reconnecting => {
                return Err("Engine unavailable after reconnection".to_owned());
            }
            (_, Some(ReadNotice::SessionStartFailed)) => {
                return Err("Could not start the queue worker".to_owned());
            }
            (ReadHealth::Degraded(_) | ReadHealth::Fatal(_), _)
            | (_, Some(ReadNotice::WorkerCrashed)) => {
                return Err("Engine failed while processing the queue".to_owned());
            }
            _ => {}
        }
        if changes.tools {
            check_tools(&model.tools)?;
        }
        if changes.session && model.session == SessionState::Idle {
            return outcome(model.aggregates.runs);
        }
    }
}

fn check_tools(tools: &ToolAvailability) -> Result<(), String> {
    if let ToolAvailability::Located {
        verification: ToolVerification::Failed(failure),
        ..
    } = tools
    {
        return Err(format!(
            "Media tool verification failed: {}",
            failure.summary()
        ));
    }
    Ok(())
}

fn outcome(totals: RunTotals) -> Result<ExitCode, String> {
    if totals.failed != 0 || totals.incomplete != 0 || totals.stopped != 0 {
        return Err(format!(
            "Queue finished with {} failed, {} incomplete and {} stopped",
            totals.failed, totals.incomplete, totals.stopped
        ));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_and_not_worthwhile_are_successful_but_interrupted_jobs_are_not() {
        let success = RunTotals {
            skipped: 1,
            not_worthwhile: 1,
            ..Default::default()
        };
        assert!(outcome(success).is_ok());
        assert!(
            outcome(RunTotals {
                failed: 1,
                ..success
            })
            .is_err()
        );
        assert!(
            outcome(RunTotals {
                stopped: 1,
                ..success
            })
            .is_err()
        );
        assert!(
            outcome(RunTotals {
                incomplete: 1,
                ..success
            })
            .is_err()
        );
    }
}
