# Job supervision

The engine gives each search, encode, and remux a fresh cancellation source. The controller can request cancellation repeatedly. The operation sees a sticky read-only signal and publishes its latest progress separately. Synchronous probes use the same signal inside their owning run or Analysis request. Force Stop can arrive before an adapter or session capability probe registers. Its scope retains the request and applies it on registration. [The queue contract](QUEUE.md#stopping-and-containment) defines how the reducer handles Stop after assigned jobs and Force Stop.

One dispatcher prepares the first eligible queue item. Each local slot owns an encoder runtime and runs one assignment at a time. A separate signal covers the capability check and input inspection. Drain cancels that signal while assigned runs keep their own probe and adapter signals. A cancellation for a specific run reaches its current and future adapters. Only Force Stop and shutdown cancel every run in the session. The session's stop state only escalates, from running to draining to forced, and resets when the next session thread starts. A forced stop also cancels every later run and probe registration in that session.

A queue add, retry, worker offer or run completion wakes the dispatcher. A wakeup leaves deferred files alone until the conflicting assignment settles or the required local capacity becomes available. The writer checks for pending work again when the dispatcher requests session completion. Commands that acquire filesystem resources serialize inspection through the writer reply so concurrent outputs see each other’s reservations.

## Failure boundaries

| Failure | Owner and action |
| --- | --- |
| A library path is inaccessible or a prior worker still owns the source | The dispatcher fails that reservation and continues. Other assignments keep running. The failed row has no prepared run. |
| Search, encode or output preparation fails | The assignment settles any output and records the item outcome. A confirmed terminal frees the slot. A lost worker retains its source hold until settlement is confirmed. |
| Session thread creation or capability verification fails | The driver returns to idle with the queue intact. The operator can inspect the failure and start another session. The driver refuses to unwind startup once a reservation or run exists. |
| A committed assignment cannot launch, a worker panics or an invariant fails | The dispatcher cancels siblings and joins the tasks. The supervisor reports a fatal worker failure. Restart recovers outstanding assignments. |
| A command loses its reply or the commit is uncertain | The dispatcher stops. It cannot infer whether the command took effect. Only replay can determine which writes survived. |

The writer distinguishes a stop racing admission from a rejected reservation. A stop returns no work or releases an existing reservation. An unexpected refusal to reserve or prepare is a protocol failure. A definitive preparation refusal permits recording the reason against the reservation before stopping. A failed journal transition during a software retry propagates to the supervisor immediately. Only a confirmed filesystem failure can move that retry into normal output abandonment.

## Media attempts

Each run binds an input to a single execution slot. The reducer uses the slot’s verified revisions and decoders to select reusable analysis. The coordinator chooses search targets and retries, checks the source between operations, and records analysis before authorizing an encode. The adapter receives one typed search or encode and returns one report.

Standalone runs read the original and write to the journaled stage. An isolated run uses a private directory under the chosen scratch root. Search samples stay in that directory, alongside a single input and a separate candidate. The owner must keep the directory until the active operation settles and explicitly close it after consuming the candidate. A cleanup failure ends the retry sequence.

## Terminal reports

A job publishes its report once, after the operation returns. The media operation validates its machine output, settles its process containment, joins both pipe readers, and accounts for temporary files it owns. The coordinator separately settles staging and updates durable state. A progress snapshot can be partial. Only a validated terminal result can authorize durable analysis or conversion evidence.

| Observation | Outcome |
| --- | --- |
| Cancellation is already requested on entry | The supervisor does not spawn the tool. |
| Cancellation and process exit can both be observed in the same poll | The process supervisor checks cancellation first. |
| Exit is observed first | That exit remains authoritative through cleanup. The operation validates it before reporting success. |
| An operation deadline and exit are both observable | The supervisor checks exit before classifying the invocation as timed out. |
| The controller's report wait times out | The controller still owns the job. It can keep waiting, cancel, or drop the handle. |
| A process cleanup failure follows cancellation, exit, or timeout | Cleanup failure takes priority. Observed reader failures and any earlier supervision failure remain in the error. |
| Synchronization disconnects or a worker panics before publishing | The wait reports an infrastructure failure. A panic observed after joining a dedicated worker receives its own error. |

## Ownership and shutdown

A dedicated remux handle joins its worker when it gets a report. Dropping an unfinished handle requests cancellation and joins a dedicated worker. The encoder runtime owns its shared thread even if a caller drops a search or encode handle. It cancels the active job, closes admission, and joins at shutdown. A synchronous probe returns to its caller only after process settlement and reader joins.

Engine shutdown closes admission, asks active work to stop, and joins Analysis and session workers before stopping the driver. If it cannot send the usual stop command, closing the driver effect channel stops the supervisor. Driver exit closes the event bridge. Each encoder runtime then joins its own worker. A failed join does not skip the remaining owners. Partial startup uses the same cleanup order. Explicit shutdown preserves cleanup errors, and Drop logs them. The engine holds the data lock through cleanup.

Shutdown intentionally waits for owned workers, including ones that miss a cooperative cancellation point. A caller's report timeout cannot detach a worker. On Unix a descendant outside the process group can keep a reader blocked until the pipe closes. See [Process containment](PROCESS_CONTAINMENT.md) for the Unix and Windows boundaries.

## Verification

The process poll interval is 20 ms. The dual-pipe pressure fixture requires both streams to drain at least 2 MiB, retain only their bounded head or tail, and settle within 1 second of cancellation. The 1 second threshold covers scheduling, process termination, and reader joins in the fixture. Ten single-CPU runs on Linux on an AMD Ryzen 5 5600X settled in 9.6–24.2 ms and drained 2.3–2.6 MB per pipe. The fixture exercises continuous concurrent output. The measurement applies to processes inside the platform containment unit.

Native process contracts exercise cancellation with inherited pipes, process-tree cleanup, and Windows Job Object settlement. The Unix `setsid()` fixture retains inherited pipes in a new session and confirms that group cancellation cannot close them. It releases the descendant through a fixture signal with a finite lifetime. Fixture deadlines and outer report waits bound these checks.
