# Process containment

CRFty's direct processes and the ab-av1 adapter use the maintained [`process-wrap`](https://github.com/watchexec/process-wrap) release. Unix processes use its standard-library frontend; Windows processes use its Tokio frontend. The engine retains responsibility for cancellation, bounded output capture, concurrent pipe drainage, reader joins, and terminal reports. [ADR-018](adr/018-unify-job-cancellation-and-completion.md) owns the broader job supervision design.

## Platform boundary

On Unix, each contained leader starts a fresh process group. Termination signals the group and reaps the direct child. A descendant that calls `setsid()` can escape that group. An escaped descendant holding an inherited pipe can delay the reader join until it closes the pipe. The [supervision contract](SUPERVISION.md#verification) describes the fixture that exercises this boundary.

On Windows, process creation retains `CREATE_NO_WINDOW`. The dependency creates the child suspended, assigns it to an owned Job Object, and resumes it only after assignment. Its Tokio `KillOnDrop` marker enables the Job's kill-on-close limit, so Windows terminates its members if the application exits without running Rust destructors. Direct processes use the wrapper's custom-spawner API to retain a standard-library child and blocking pipes. A current-thread runtime owned on the blocking supervisor or remux thread drives the wrapper's asynchronous Job wait; it outlives the child.

The containment owner observes the leader through the inner child. Leader exit alone does not settle its group or Job. Cleanup requests containment termination, waits for the direct child, and completes the dependency's wait before publishing a report. The published dependency accepts any Windows completion notification and can treat a completion-port error as success. Job closure requests termination asynchronously. The report includes cleanup failures exposed by those calls. Native process and heartbeat tests observe descendant exit independently on the exercised paths.

## Failed Windows spawn

The maintained dependency owns native Job, completion-port, snapshot, and thread handles during setup. Direct processes additionally own the standard-library child before any wrapper setup can fail. That owner terminates and reaps an unfinished child when setup fails, including a child still suspended before Job assignment. Once assigned, the Job's kill-on-close policy also requests termination of descendants when wrapper setup fails.

The native child owner records cleanup failures outside its destructor so a failed spawn retains the initiating error and each observed child-termination or reap failure. A failed termination request does not trigger an unbounded wait for a child that may remain suspended. The dependency discards handle-close errors and the result of requesting Job termination after a resume failure.

## Dependency ownership and coverage

The engine consumes the published `process-wrap` crate directly, with no patch or fork dependency. The official ab-av1 CLI inherits this containment; [ADR-003](adr/003-invoke-the-official-ab-av1-cli.md) owns its machine-protocol boundary.

Windows tests force assignment to reject a non-process handle after the dependency creates the Job and completion port. They also inject failure after assignment and resumption, while a real descendant produces a heartbeat. An isolated test process checks child exit and compares its open handle count before and after repeated failures on each path. A separate test verifies that the spawn error preserves the initiating error and injected termination and reap errors.

The `process_supervisor` contracts cover nested Windows Jobs and application exit with a live descendant, alongside cancellation, timeout, inherited pipes, and large concurrent output. A console probe compares a process with an explicit console to supervised launches directly and through the media relay. The official CLI starts the relay itself. To avoid opening a console at that step, the relay uses the [Windows GUI subsystem](https://learn.microsoft.com/en-us/windows/console/creation-of-a-console). The installed check verifies the subsystem of both packaged executables. The adapter's [probe contracts](AB_AV1_PROBES.md) exercise native containment through search and encode work. These Windows checks require native Windows execution. Cross-compilation checks their Rust types.
