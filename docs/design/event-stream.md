# Desktop commands and events

## One typed stream

The synchronous driver owns application state. The local runtime splits into an `EngineOwner` that holds the workers and data lock, and an `EngineConnection` carrying commands and events. The desktop controller handles startup, event delivery and reconnects. Only a window holding the owner requests session shutdown on close. A detached window joins its local tasks and leaves the host running. The native desktop calls `UserCommandSender` and consumes `DriverEvent` in process. The engine publishes a startup snapshot followed by ordered deltas and health events. The desktop, Linux host and one-shot queue runner each maintain a local copy of the engine’s `ReadModel`. One engine function applies snapshots and events in order, using the core folds for durable state, Settings and Analysis. Each consumer decides how to respond to changes and notices. The desktop holds its own selection, scroll, filters, and view state.

The engine wakes the desktop after delivering an event or disconnecting the stream. The public buffer holds 1,024 events. On overflow, the window consumes the buffered events and keeps the resulting state visible while it subscribes again. The driver publishes a fresh snapshot after the current batch has committed, including the latest sample for each reporting run. The new stream delivers subsequent events in order. The command channel stays independent of the event buffer. During a reconnect the controller suspends new actions until it receives the snapshot. If the subscriber lock or command queue is busy, it retries on a later frame. If the driver has stopped and cannot accept a snapshot request, the desktop disables submissions and reports the disconnect. Normal shutdown joins the engine after the window stops polling.

A panic in the wake callback is logged and leaves the forwarding loop available for subsequent events. A committed import with new records publishes `HistoryChanged` to refresh History and Statistics.

Each frame processes up to 256 events. A full batch schedules another frame. The desktop defers close decisions, generation-scoped Analysis results, and Statistics replies until it drains the backlog and receives any requested snapshot.

## Publication and durability

| Event | Carries | Publication rule |
| --- | --- | --- |
| Durable | Queue, run, media, analysis, output, and terminal facts | SQLite commit before publication |
| Config | Committed Settings | Settings persistence before publication |
| Ephemeral | Analysis, session, tools, progress, aggregates, and notices | Process lifetime |
| Snapshot and health | Startup baseline and engine condition | Ordered with the same connection's events |

Ordinary ephemeral events precede durable events within an applied command. Final telemetry and its clear precede the terminal state they describe. Analysis updates and aggregate changes follow the durable facts they summarize. A command reply follows event publication. The desktop may consume the reply and event on separate updates. The desktop uses the action result to show an error in the submitting view and a warning that names the view. It ignores the separate rejection event, which carries no view or generation. A late result for a replaced Analysis generation produces neither message. The Notices panel keeps the latest eight messages until cleared or the window closes. A fresh snapshot leaves these local messages intact. Dismiss hides the banner. Clear notices removes the messages and hides the banner. A worker crash shows recovery guidance without the raw diagnostic.

## Worker ownership

The desktop accepts one control operation and one file operation at a time. File pickers, folder expansion, import preparation, and log scrubbing run away from rendering and can overlap a control operation. Workers publish results through channels and request a repaint. The desktop owns the threads until they settle. The driver remains the single writer.

Direct and Analysis enqueue return typed summaries after commit. The Statistics view requests native and imported totals together from the engine’s read-only History reader. A History change, prepared skip or fresh snapshot clears the displayed Statistics and invalidates any older reply. Staging an output or releasing a reservation leaves both reports current. The view requests a new result when it is visible.

A History worker requests up to 50 observations per page from SQLite. Each read uses one read-only transaction for the page, its details and its revision. A query change, a newly recorded observation, another History write or a fresh snapshot invalidates the pending result. A database revision change between pages restarts browsing at the first page.

Queue drag and keyboard reorder submit the complete pending order. Dispatched items keep their positions. A queue revision change invalidates an in-flight drag and a clear confirmation. If membership changes after a reorder is submitted, the reducer rejects the stale order. The desktop keeps the driver's committed order visible, drops vanished keys from the selection, and keeps focus and the cursor on surviving selections.

## Progress

The engine smooths adapter throughput over a three-second sliding window. Estimated remaining time stays absent while the rate warms up or remaining work is unknown. The local desktop and server use the same projection to show each active job's phase, worker assignment, and available progress. A terminal transition clears that run's progress. The driver discards later samples for the finished run and earlier samples for active runs.
