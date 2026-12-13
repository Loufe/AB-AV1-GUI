# Process containment

CRFty's direct processes and the ab-av1 adapter use the maintained [`process-wrap`](https://github.com/watchexec/process-wrap) release. Unix processes use its standard-library frontend; Windows processes use its Tokio frontend. The engine retains responsibility for cancellation, bounded output capture, concurrent pipe drainage, reader joins, and terminal reports. [ADR-018](adr/018-unify-job-cancellation-and-completion.md) owns the broader job supervision design.

## Platform boundary

On Unix, each contained leader starts a fresh process group. Termination signals the group and reaps the direct child. A descendant that calls `setsid()` can escape that group. An escaped descendant holding an inherited pipe can delay the reader join until it closes the pipe. The [supervision contract](SUPERVISION.md#verification) describes the fixture that exercises this boundary.

On Windows, CRFty starts each child suspended with `CREATE_NO_WINDOW`. The custom spawner retains the standard-library child and blocking pipes and assigns the process to an accounting Job via [win32job](https://docs.rs/win32job/2.1.0/win32job/struct.Job.html). The wrapper assigns its nested Job before resuming the child. Both Jobs use kill-on-close so that abrupt application exit also requests termination.

The supervisor observes the native leader and preserves its exit status. Cleanup terminates the wrapper's Job even if the leader already exited. The wrapper's wait can accept a creation notification as completion, so the supervisor checks the [active process count](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_accounting_information) in the outer Job. [Nested Job accounting](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs#resource-accounting-for-nested-jobs) covers descendants even after they close the inherited pipes. Successful settlement requires the leader status and zero active processes. A query error or a tree still active after ten seconds produces a cleanup failure. The worker withholds its report and the coordinator keeps the source blocked.

## Background searches

For a capped search, every launch uses the first requested number of logical CPUs in the host process's allowed set. Two independent process trees therefore share the same CPU budget. A separate percentage quota on each Windows Job could double the permitted load when both slots run. Affinity bounds parallelism, while priority affects how other tasks compete for those CPUs. Neither mechanism reserves capacity or controls GPU use.

- Windows sets affinity on the accounting Job, verifies the suspended child's mask and requests below-normal priority at process creation. A host without a usable single-group affinity mask cannot run a capped search.
- Linux sets affinity and a niceness of at least 5 on a short-lived launcher thread. The ordinary process group inherits both settings. The supervisor and later foreground launches retain their scheduling. An external tool that explicitly resets its affinity or an administrator changing the available CPUs can change this limit.

A scheduling setup failure fails the search. Cancellation and shutdown use the ordinary containment path. The process scheduling tests check simultaneous trees, including a media relay, and verify that descendant heartbeats stop on cancellation.

## Failed Windows spawn

The maintained dependency owns native Job, completion-port, snapshot, and thread handles during setup. Direct processes additionally own the standard-library child before any wrapper setup can fail. That owner terminates and reaps an unfinished child when setup fails, including a child still suspended before Job assignment. Once assigned, the Job's kill-on-close policy also requests termination of descendants when wrapper setup fails.

The native child owner records cleanup failures outside its destructor so a failed spawn retains the initiating error and each observed child-termination or reap failure. A failed termination request does not trigger an unbounded wait for a child that may remain suspended. The dependency discards handle-close errors and the result of requesting Job termination after a resume failure.

## Dependency ownership and coverage

The engine consumes the published `process-wrap` crate directly, with no patch or fork dependency. The official ab-av1 CLI inherits this containment; [ADR-003](adr/003-invoke-the-official-ab-av1-cli.md) owns its machine-protocol boundary.

Windows tests force assignment to reject a non-process handle after the dependency creates the Job and completion port. They also inject failure after assignment and resumption, while a real descendant produces a heartbeat. An isolated test process checks child exit and compares its open handle count before and after repeated failures on each path. A separate test verifies that the spawn error preserves the initiating error and injected termination and reap errors.

The `process_supervisor` contracts cover nested Windows Jobs and application exit with a live descendant, alongside cancellation, timeout, inherited pipes, and large concurrent output. A console probe compares a process with an explicit console to supervised launches directly and through the media relay. The official CLI starts the relay itself. To avoid opening a console at that step, the relay uses the [Windows GUI subsystem](https://learn.microsoft.com/en-us/windows/console/creation-of-a-console). The installed check verifies the subsystem of both packaged executables. The adapter's [probe contracts](AB_AV1_PROBES.md) exercise native containment through search and encode work. These Windows checks require native Windows execution. Cross-compilation checks their Rust types.
