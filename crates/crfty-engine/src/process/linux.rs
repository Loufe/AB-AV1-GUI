use std::{io, num::NonZeroU16, process::Command, thread};

use process_wrap::std::ChildWrapper;
use rustix::{
    process::{getpid, getpriority_process, setpriority_process},
    thread::{CpuSet, sched_getaffinity, sched_setaffinity},
};

const BACKGROUND_NICENESS: i32 = 5;

pub(super) fn spawn(
    command: &mut Command,
    core_limit: NonZeroU16,
) -> io::Result<Box<dyn ChildWrapper>> {
    // Affinity and niceness are per-thread on Linux and inherited at spawn.
    // A disposable launcher keeps both off the supervisor and its readers.
    thread::scope(|scope| {
        thread::Builder::new()
            .name("crfty-process-launch".to_owned())
            .spawn_scoped(scope, || {
                apply_core_limit(core_limit)?;
                lower_priority()?;
                super::spawn_group(command)
            })?
            .join()
            .map_err(|_| io::Error::other("background process launcher panicked"))?
    })
}

fn apply_core_limit(core_limit: NonZeroU16) -> io::Result<()> {
    // Every background launch selects the same prefix of the process leader's
    // CPU set so concurrent trees share their logical CPU budget.
    let available = sched_getaffinity(Some(getpid()))
        .map_err(|error| io::Error::other(format!("read process CPU affinity: {error}")))?;
    let mut limited = CpuSet::new();
    for cpu in (0..CpuSet::MAX_CPU)
        .filter(|&cpu| available.is_set(cpu))
        .take(usize::from(core_limit.get()))
    {
        limited.set(cpu);
    }
    sched_setaffinity(None, &limited)
        .map_err(|error| io::Error::other(format!("apply background CPU affinity: {error}")))
}

fn lower_priority() -> io::Result<()> {
    let current = getpriority_process(None)
        .map_err(|error| io::Error::other(format!("read launcher niceness: {error}")))?;
    if current < BACKGROUND_NICENESS {
        setpriority_process(None, BACKGROUND_NICENESS).map_err(|error| {
            io::Error::other(format!("lower background scheduling priority: {error}"))
        })?;
    }
    Ok(())
}
