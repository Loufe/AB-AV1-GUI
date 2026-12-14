# App lifecycle

## Purpose and boundary

Startup, shutdown, cancellation, and the always-on guards. Related decisions: ADR-005 (no first-party unsafe), ADR-008 (data-directory lock), ADR-018 (unified job cancellation and completion).

## Startup order

1. Resolve paths and acquire the engine-owned data-directory lock
2. Check that the directory belongs to the SQLite preview and arm the crash sentinel
3. Load settings and initialize logging with the configured privacy filters
4. Open SQLite and replay its operational journal
5. Start the driver and report media tool locations
6. Commit authorized output recovery through the driver when replay succeeds
7. Publish the driver's snapshot of the recovered state

Recovery reads the driver's committed state before each decision and keeps no copy of its own, so startup and live runs publish from the same owner. Tool availability and version checks run after the window appears. The lock precedes settings and database reads. A leftover sentinel reports an abnormal shutdown on the next startup. When replay fails, the engine suspends queue writes and skips pending output recovery. Readable History remains available through the engine reader.

## Shutdown and close

Closing during active work prompts rather than hiding to a tray; there is no system tray and there are no native notifications. The shell defers the close, the frontend owns the prompt, and every choice except "keep converting" arms a quit that re-issues the close once the session reaches idle. Shutdown never relabels ordinary Stop as active-file cancellation. If a desktop worker is still reading files or waiting on a reply, the window stays open until that worker settles. Engine shutdown closes admission, requests worker cancellation, waits for workers to record settlement, closes the driver, and releases the data-directory lock. An unprepared reservation returns to the queue.

## Cancellation

Force Stop requests sticky cancellation for the active work and applies it to a child that registers after the request. Workers report completion after their process and operation cleanup. Shutdown waits for the owned workers, and partial startup follows the same cleanup order. The [supervision contract](../SUPERVISION.md) defines report precedence and join ownership. The [queue contract](../QUEUE.md#stopping-and-containment) defines Stop after assigned jobs and Force Stop at the reducer boundary.

## Interrupted work

The [Queue contract](../QUEUE.md#restart-and-interrupted-work) owns reservation release, prepared-run recovery, terminal classification, and retry after interruption. [ADR-020, own output promotion as a journaled transaction](../adr/020-own-output-promotion-as-a-journaled-transaction.md) owns recovery's filesystem authority.

A definitive preparation rejection records its reason as an internal failure before the worker reports the fatal protocol error. Unknown durability, disconnection, or an unexpected reply does not authorize another terminal write.

## Containment and guards

- Job workers distinguish a missing report from ordinary cancellation. The session worker reports infrastructure failure and settles staging through the output transaction. A driver panic stays fatal and relies on write-ahead recovery.
- Logging initializes before replay. A failing log sink reports once to stderr and the app keeps running: logging must never abort work.
- During a session, Linux holds a logind idle inhibitor and Windows uses `keepawake`. The display may still turn off.
- **View releases on GitHub** in Settings opens the releases page in the system browser.

## Settings

One strict, atomically replaced `config.json`. Missing or invalid config is renamed `.invalid-<timestamp>` and the whole typed default is used; Settings updates validate and atomically write the complete object before publication. Tool path edits commit independently of the other preferences and trigger discovery after the write. A failed write keeps the previous settings. Encoding targets (the VMAF window, CRF step, SVT preset, and the pixel floor) are product constants, not settings. Queue contents and order are journal state; window geometry, tab, expansion, selection, and scroll are frontend session state and are never persisted.
