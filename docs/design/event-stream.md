# Desktop commands and events

## One typed stream

The synchronous driver owns application state. The native desktop calls `UserCommandSender` and consumes `DriverEvent` in process. The engine publishes a startup snapshot followed by ordered deltas and health events. The desktop uses the core folds for durable, Settings, and Analysis state. It holds its own selection, scroll, filters, and view state.

The engine wakes the desktop when it publishes an event or disconnects. The window drains a bounded batch per update and schedules another frame while events remain. On overflow, the window keeps the last complete state visible while it subscribes again. The driver publishes a fresh snapshot after the current batch has committed, with the latest published telemetry for the active run. The new stream delivers subsequent events in order. The existing command channel stays independent of the event buffer.

## Publication and durability

| Event | Carries | Publication rule |
| --- | --- | --- |
| Durable | Queue, run, media, analysis, output, and terminal facts | SQLite commit before publication |
| Config | Committed Settings | Settings persistence before publication |
| Ephemeral | Analysis, session, tools, progress, aggregates, and notices | Process lifetime |
| Snapshot and health | Startup baseline and engine condition | Ordered with the same connection's events |

Ordinary ephemeral events precede durable events within an applied command. Final telemetry and its clear precede the terminal state they describe. Analysis updates and aggregate changes follow the durable facts they summarize. A command reply follows event publication. The desktop may consume the reply and event on separate updates. The desktop uses the action result to show an error in the submitting view and a warning that names the view. It ignores the separate rejection event, which carries no view or generation. A late result for a replaced Analysis generation produces neither message. The Notices panel keeps the latest eight messages until cleared or the window closes.

## Worker ownership

The desktop accepts one control operation and one file operation at a time. File pickers, folder expansion, import preparation, and log scrubbing run away from rendering and can overlap a control operation. Workers publish results through channels and request a repaint. The desktop owns the threads until they settle. The driver remains the single writer.

Direct and Analysis enqueue return typed summaries after commit. Statistics requests return their payload directly. A History worker reads up to 50 observations per page through the engine’s read-only SQLite connection. A change to the query or a new terminal recording invalidates the pending result. A revision change between pages restarts browsing at the first page.

Queue drag and keyboard reorder submit the complete pending order. The active item stays outside every reorder. The desktop translates the drop to a command, and the driver's committed order remains authoritative. A stale pending order is rejected by the reducer.

## Progress

The engine smooths adapter throughput over a three-second sliding window. Estimated remaining time stays absent while the rate warms up or remaining work is unknown. The desktop shows the latest published phase, progress, rate, and remaining time.
