# Queue contract

## Ownership

The synchronous driver owns application state. The pure reducer decides queue membership, order, job preparation, and terminal validity; the durable fold applies those decisions. The engine coordinator owns the session worker, media inspection, adapter calls, output settlement, and cancellation. The shell submits commands and forwards events. Queue selection, folder grouping, drag feedback, and focus belong to the frontend.

The boundaries follow [ADR-002, centralize mutation in a driver reducer](adr/002-centralize-mutation-in-a-driver-reducer.md). Enqueue and item-administration decisions follow [ADR-013, filter queue adds at enqueue](adr/013-filter-queue-adds-at-enqueue.md). The [event-stream contract](design/event-stream.md) owns delivery and resubscription.

Queue membership and order survive restart through the operational journal in SQLite. The driver commits durable changes before publishing them or replying successfully. A reportable terminal commits with its [History observation](HISTORY.md#atomic-terminal-recording). Session state, progress, and session aggregates are ephemeral. [ADR-004](adr/004-persist-state-in-an-append-only-journal.md) describes the shared transaction.

## Shape and identities

The queue has a dispatched prefix and a pending tail. A dispatched row can be active or finished. The dispatcher reserves the first eligible row in user order and moves it to the end of the dispatched prefix. At most one row can await preparation. Release restores its position among the pending rows, even after restart. A reorder during the probe leaves that position fixed. Removing a row ahead of it shifts its position up by one. Completion keeps each row in dispatch order, even when a later run finishes first. Reorder changes only the pending tail. Retry moves a finished item to the tail.

A `QueueItemId` identifies the row across edits and retries. The reducer allocates it when an add is accepted and retains the highest allocated ID after removal, compaction, and restart. Each reservation durably allocates a fresh `ClaimId` and `RunId` from a separate retained high-water mark. Removing an item, releasing a reservation, compaction, and restart do not reclaim those runtime IDs. Exhaustion rejects the complete add batch or reservation without mutating the queue. A prepared run retains its own lineage after its queue item is removed or retried.

At preparation, the writer binds a free execution slot to the immutable job. A slot stays occupied through all media attempts and output settlement. Concurrent runs need distinct paths, path hashes, native file identities and probable content keys. Missing source evidence prevents overlap. Refresh cannot bypass this check. When a file conflicts with an assigned run, the dispatcher releases its reservation and tries later rows. After that run settles, the file becomes eligible in its current queue position and gets a fresh inspection. For example, if B duplicates A, a second slot can process C while A runs. B can start when A settles, even if C is still running.

Worker commands carry the item, claim, and run identities. Preparation, start, analysis recording, and terminal recording validate the matching active state. Stale commands cannot finish a later retry, and an already terminal run cannot receive another outcome. Replay validates the same assignment rules. An older active run can sit below the runtime high-water mark. History follows terminal recording order.

## Protecting inputs and outputs

Each unsettled output transaction reserves its destination and staging names, including any pending replacement stage. Retiring the original also reserves that input. Before starting a transaction, the engine inspects unfinished inputs and active writes outside the writer. Existing objects use native file IDs to catch hard links and symlinks. Directory IDs and names also protect absent targets. The reducer checks the current queue against these facts before committing the intent. Overwrite permission never authorizes changing another queued input. A collision fails output preparation before staging.

A later add or retry checks its inputs against the same reservations. A conflict or incomplete inspection rejects the entire command. Settlement releases the names. The output manager still checks destination preimages and source continuity because external writers do not participate in these reservations.

## Enqueue

`UserCommandSender::queue_add_paths` accepts native input paths, an operation, and an analysis intent. The engine reads committed scan Settings through the writer before expanding folders. Directly selected files bypass extension filtering. Both selection methods skip staging files and symbolic links. Expansion preserves input order and uses sorted breadth-first traversal within each folder. Filesystem work runs outside the state writer. The shell and frontend supply no scan policy, output target, or item IDs.

After expansion, the writer resolves output targets from its committed Settings and each file’s originating source root. Folder-discovered files retain that root for separate-folder output; directly selected files have no source root. A Settings update committed during expansion applies to the resulting output targets, while the extension filter stays fixed for that expansion. Failed Settings writes roll back before either settings read. Each request carries an input path, optional filesystem facts and one `JobParameters` value. That value groups the operation, analysis intent, output target and overwrite decision. Direct additions and Analysis enqueue converge on this reducer transaction for policy, validation, and ID allocation. Reservation and preparation copy the parameters unchanged. Replay checks them against the queue item. Preparation also freezes the effective overwrite permission in the execution settings. An explicit allow or deny must agree with that permission.

The reducer validates every output target and rejects the whole batch on an invalid target or exhausted item IDs. Paths that cannot round-trip through the JSON journal contribute `PathNotPersistable` to the summary. Duplicate detection compares input paths against unfinished queue items and requests already accepted in the batch. A duplicate contributes `AlreadyQueued` to the summary. Finished rows do not block a new add.

For a path not already unfinished, the reducer invokes `evaluate_enqueue` over the supplied identity and cached content facts. [Policy's verdict and freshness rules](POLICY.md#verdicts-and-freshness) own the evaluation order, exclusions, and `Refresh` bypass; [media eligibility](POLICY.md#media-eligibility) owns resolution and container decisions. Missing facts or unreliable timestamps leave the request queueable. Analyze adds remain available even when an analysis is cached, because qualifying reuse is selected at preparation.

Accepted requests append `Queued` rows in request order. Exclusions create no row and no terminal outcome. The command returns added and skipped counts grouped by [reason kind](POLICY.md#skip-reasons-by-stage) after commit. The desktop reports them as an [add summary](#add-summaries). A request accepted with weaker facts can still become a visible skip after preparation observes the source.

Enqueue uses filesystem facts supplied by the engine and performs no media probing in core.

Analysis actions enqueue selected rows or all published files from one current generation through the same path and ID rules. The engine supplies native paths, and the reducer uses committed output Settings and each scanned row's operational eligibility. Discovered files can enqueue before Basic Scan finishes. This action returns an `AnalysisQueueSummary` with typed selection, scan, and policy exclusions. The [Analysis queue-action contract](ANALYSIS.md#queue-actions) owns generation checks, discovery order, identity deduplication, and exclusion details.

## Add summaries

Direct adds, Analysis actions and server file adds all produce one `AddSummary` from the core queue projection. It holds the number added, skip counts by kind in the order each kind first occurred, and the library entries the server could not read. Core tallies already keep one bucket per reason kind. The summary drops the run IDs and pixel counts those reasons carry, so each kind appears once. Unavailable entries stay a separate count because they are traversal failures rather than a core skip reason. An inaccessible folder counts once.

One desktop function words every summary, both for local Notices and for a controller's queue notice. The first line reads **Added 3 to the queue**. Each kind adds a line such as **2 skipped · Already queued**, and unreadable library entries add **1 skipped · Unavailable**. The notice is a warning when nothing was added or a skip needs action: an unavailable entry, a path the journal cannot store or a failed scan. Routine skips, such as files already converted or queued, leave it informational. The words carry the meaning without colour.

| Kind | Line text | Source |
|---|---|---|
| `LowResolution` | Resolution below threshold | Policy |
| `AlreadyAv1Matroska` | Already AV1 in Matroska | Policy |
| `AlreadyConverted` | Already converted | Direct add |
| `NotWorthwhile` | Previous search found no worthwhile result | Policy |
| `ProbableDuplicate` | Matching content was already processed | Policy |
| `AlreadyQueued` | Already queued | `AddToQueue` |
| `PathNotPersistable` | Path cannot be stored | `AddToQueue` |
| `Folder` | Folder | Analysis selection |
| `DuplicateIdentity` | Duplicate file | Analysis selection |
| `ScanFailed` | Scan failed | Analysis selection |

## Item administration and reorder

| Command | Shipped rule |
|---|---|
| `Edit` | Idle session and queued item only. Resolves a per-item patch for operation, intent, output target, and overwrite. An unchanged patch emits no durable change. |
| `Retry` | Finished item only. If another job for the same input is pending, reserved or running, both views offer **Show existing job** and the reducer rejects the retry. Otherwise, retry preserves its item ID, resets it to `Queued`, and moves it to the end. An unpatched retry is allowed during a session; any supplied patch requires idle, even if its values are unchanged. Previous runs remain intact. |
| `RemoveMany` | Requires a nonempty, unique set of existing queued or finished item IDs. Validates the complete set, then removes it atomically in queue order. Active items cannot be removed. |
| `Clear` | Idle only. Removes queued and finished items. |
| `ClearCompleted` | Removes finished items except `Failed` and `Incomplete`, including stopped and skipped items. Allowed during a session. |
| `ReorderPending` | Requires exactly every queued ID, once each. Unknown, active, finished, duplicate, or omitted IDs reject the complete order. An unchanged order emits no durable change. |

Add, remove, unpatched retry, and reorder remain available during a session within these rules. A prepared job's parameters cannot be edited, and active or finished rows never participate in reorder. Removing a finished queue row does not remove its run or content facts.

## Action eligibility

Core's `queue_actions`, `item_actions` and selection predicates decide which queue commands a view offers. The reducer gates each command on the same rule its verdict reads, and it still validates every submission. Local buttons, menus, keyboard shortcuts, dragging and the edit dialog read these verdicts. The server computes them from its whole queue and ships them with each queue page and row. A controller therefore enables the same actions without reading other pages. Connection readiness, an outstanding request or an open dialog can still disable an action, but never enable one.

In Queue, **Ctrl+Enter** starts work only when **Start queue** is available and no menu or dialog is open. It cannot activate another focused button or confirm a queue removal. Press **Enter** alone to activate the focused button.

| Action | Offered when |
|---|---|
| Start queue | The session is idle, an item is pending, no run is settling and media tools are located. The first unmet condition names the blocker. The reducer accepts a Start with nothing pending, which ends at once, so views do not offer it. |
| Stop after assigned jobs | The session is running. |
| Force stop | The session is running or finishing assigned jobs. |
| Clear queue | The session is idle and the queue holds an item. |
| Clear completed | A finished item is neither failed nor interrupted, so the command removes something. |
| Remove | Every selected item is pending or finished. |
| Move or drag | Every selected item is pending. |
| Retry | The item is finished and no unfinished job has the same input. Any session state allows it. |
| Edit item | The item is pending and the session is idle. |
| Edit and retry | Retry is available and the session is idle. |
| Cancel this file | The item has a prepared run and the session is running or finishing assigned jobs. |

An action applies to a selection when it applies to every selected item. An empty selection allows nothing. Showing details is presentation and needs no verdict.

The desktop uses selected row IDs and the drop position to move a [stable block](../DESIGN.md#view-conventions). It submits the complete pending order for the reducer to validate. Drag feedback leaves engine state unchanged. If the move is rejected or superseded, the table shows the authoritative order.

## Session and run sequence

An engine opens with one local slot by default. Set `CRFTY_LOCAL_SLOTS=2` when launching the standalone desktop, `--headless`, or `--serve` to let that engine run two different files in parallel. The only accepted values are `1` and `2`. A remote controller uses the server's capacity. Each slot processes a whole file, including quality search, retries, and encoding. An empty slot waits when all remaining work already has an assignment.

`Start` requires an idle session and located media tools. It sets the session to `Running`, resets session aggregates, and starts one session dispatcher. The dispatcher holds one tool-path snapshot for the session. In production it runs the bounded capability probe before reserving anything, as specified by [ADR-023, require a user-supplied FFmpeg toolchain](adr/023-require-a-user-supplied-ffmpeg-toolchain.md). Probe failure or cancellation finishes the session without reserving an item. If the session thread cannot start, the queue returns to idle and the user can retry. See [failure boundaries](SUPERVISION.md#failure-boundaries).

Scan extensions, output defaults, hardware decoding, the background Analysis CPU limit and media tool locations can change while the queue is idle. The engine rejects changes to these settings and tool rechecks from session start through drain or force stop. Desktops discard unsaved processing edits when they observe an active session. Privacy settings, log location and the folder picker's starting location remain editable. After an idle tool path edit or recheck, the queue can start once the latest discovery report locates the tools.

The supervisor joins any previous dispatcher before starting a session. The dispatcher prepares one file at a time while assigned runs continue.

1. When a slot is free, the dispatcher submits `ReserveNext`. It requires a running session with no reservation awaiting preparation. The writer skips temporarily blocked IDs and persists the first eligible reservation, its pending position and fresh identities. With only remote capacity, it considers separate-folder conversions with a supported input extension. If no row qualifies, the dispatcher waits for an event while assignments remain active.
2. The dispatcher opens a cancellation scope and checks server library access before inspecting the input. If it cannot open the input or authorize the destination, the row fails with `LibraryAccess` and dispatch continues. No run starts for that row. After a probe failure, local preparation continues without reusable observation facts. A remote slot needs a successful observation and an encode action. If either is missing, the dispatcher releases the reservation and defers that row until a local slot is free. Force Stop during inspection abandons the reservation as stopped.
3. `PrepareCommand::Local` validates the reservation, checks the execution slot and composes execution from current driver-owned settings, verified tools, the observed codec, and the item's overwrite decision. It chooses the action and any reusable analysis, persists changed media facts and the immutable `JobSpec`, creates the run, and marks the item `Claimed`.
4. `Started` persists the start timestamp and marks the matching prepared item `Running`.
5. The assigned slot executes the prepared action, records successful analysis when needed, settles any output transaction, and submits one terminal command. The dispatcher can prepare the next file while that work proceeds if a slot is free.
6. After all active work settles, `Finished` checks the queue under the writer before returning the session to idle. An item added before this check keeps a running session open. An item added after it becomes idle waits for the next Start.

Preparation selects `Skip`, `Analyze`, `Encode`, or `Remux` using the observed content, current policy, analysis intent, and resolved execution. A qualifying cached analysis can satisfy Analyze immediately or let Encode omit search. A fresh successful search is recorded durably before Analyze completes or Encode starts.

Queue preparation uses native evidence only. [Imported History](HISTORY_IMPORT.md) never changes eligibility, even when the source path matches.

## Phases and output boundary

Queue state and job phase answer different questions. `Running` includes preparation, search, output verification, and settlement; phase updates are progress facts, not additional durable queue states.

| Prepared action | Coordinator path |
|---|---|
| Skip | Preparing, then the prepared skip reason becomes a terminal outcome. |
| Analyze | Preparing, optional Analyzing, then Finalizing and Analyzed. |
| Encode | Preparing and destination checks, optional Analyzing, staging creation, Encoding, Verifying, then Finalizing and output settlement. |
| Remux | Preparing and destination checks, staging creation, Remuxing, Verifying, then Finalizing and output settlement. |

[Policy's quality target rules](POLICY.md#analysis-reuse-and-quality-targets) own the search ladder and not-worthwhile decision; its [hardware-decode rules](POLICY.md#hardware-decode) own software retries. The coordinator uses those rules within the same prepared run. The requested `JobSpec` stays unchanged; retained analysis and completion evidence identify the decode mode actually used.

Output intent is durable before staging is created. A successful process result enters verification and finalization; it becomes Converted or Remuxed only after the output transaction proves successful settlement. Cancellation or failure settles staging before the terminal command. Cleanup conflicts remain failures. [ADR-020, own output promotion as a journaled transaction](adr/020-own-output-promotion-as-a-journaled-transaction.md) owns promotion, retirement, and identity-based deletion rules.

The terminal command carries the outcome, completion time, monotonic phase spans, and optional final progress. It validates action-specific evidence and refuses an unsettled output transaction. The durable fold finishes both the queue row and its prepared run together. Progress is lossy; phase spans arrive through the terminal command and do not derive from telemetry. Final progress and its clear publish before the durable finish; updated session aggregates publish afterward.

## Stopping and containment

**Stop after assigned jobs** changes `Running` to `StopAfterCurrent` and closes admission. Assigned runs continue through settlement. The dispatcher cancels any capability or admission probe and returns an unassigned reservation to its pending position. Assignments that commit before the stop continue. A racing `ReserveNext` returns no work.

To cancel a single assigned job in the standalone desktop, select its row, choose **Cancel this file…** in Details, and confirm. The engine validates the run ID and accepts the request in `Running` or `StopAfterCurrent` while that assignment remains active. Cancellation applies to that run through settlement. The other slots keep processing normally, and a running session can assign more jobs as capacity becomes free.

**Force stop** is accepted from `Running` or `StopAfterCurrent`. It sets `ForceStopping` and signals all active scopes. A probe, run scope, or adapter that registers afterward also observes the cancellation. The session awaits reports and output settlement before `Finished` returns it to idle.

Search, encode, remux, and direct probes observe the same kind of sticky cancellation signal. Search, encode, and remux each get a fresh source. The [supervision contract](SUPERVISION.md) defines terminal report precedence and who joins each worker.

CRFty supervises quality search as an official ab-av1 CLI operation and encoding as a direct FFmpeg operation. Direct media and capability probes have deadlines and bounded captures; individual upstream internal probes remain opaque. The [probe boundary](AB_AV1_PROBES.md) and [containment contract](PROCESS_CONTAINMENT.md) record the guarantees and platform limits.

A clean user cancellation records `Stopped` only with absent or safely abandoned output. A cleanup failure remains `Failed`; cancellation after promotion cannot authorize deletion of an identity-mismatched artifact. A completed and settled run can retain success even if Force Stop arrives during its final settlement. Shutdown cancels registered work and joins the session worker before closing the driver.

## Restart and interrupted work

Startup returns a reservation with no prepared run to its recorded pending position. Its runtime IDs stay consumed. Release is not a terminal outcome and does not start processing.

Prepared interruptions are reconciled with the output ledger before terminal recording. A successfully settled output proves Converted or Remuxed with `RecoveredAtStartup` evidence; a conflict produces Failed. Absent or abandoned output produces Incomplete: completion was not recorded, without attributing the interruption to a crash or user cancellation. Recorded analysis survives but cannot establish completion by itself. Recovery uses its actual decision time and supplies no invented phase spans or live size evidence.

When unsettled output requires unavailable media tools, recovery leaves the item active and its transaction intact for a later startup with tools. Incomplete and failed rows remain available for inspection and explicit retry. Stopped records confirmed cancellation. Restart records unresolved interruptions as Incomplete once output has settled.

### Unconfirmed remote processes

The dispatcher prefers available local slots. When they are busy, a registered worker can take a separate-folder conversion with an observed input. `PrepareCommand::Remote` binds the worker’s tool revisions and decoder capabilities, selects compatible analysis and records an exclusive hold on the source in the same commit. The worker can receive its first operation only after that commit. A settled report for the last operation lets the coordinator release the hold. Publication requires confirmed settlement.

When a contributor stops immediately, the coordinator waits for the worker to confirm its process has stopped and for any partial upload to settle. With no output or a safely abandoned stage, the same commit records the run as `Stopped` in History and returns the row to the end of the queue. Its next assignment gets fresh claim and run IDs. A controller cancellation or Force stop before that commit keeps the row finished. A draining worker finishes its assignment, and the coordinator always finishes verification of an accepted upload.

A lost connection or expired lease cannot prove that a process exited. Recovery can record an incomplete run while keeping its source protected. A retry or new add that matches the held path, path hash, native file ID or probable content key fails preparation and identifies the earlier run. The dispatcher continues with other files. Missing identity evidence also blocks the assignment. The hold survives removal of the original queue row, journal compaction and restart. For an interrupted run, an operator may confirm that the worker has stopped. Once the hold is released, retry the file explicitly.

## Source and verification

| Contract area | Implementation and existing coverage |
|---|---|
| Enqueue, administration, and worker transitions | [Core reducer](../crates/crfty-core/src/reducer.rs), [policy](../crates/crfty-core/src/policy.rs), [state and fold](../crates/crfty-core/src/state.rs), and [core decision tests](../crates/crfty-core/src/tests/) |
| Persist before publication | [Driver](../crates/crfty-engine/src/driver.rs) and [durability contracts](../crates/crfty-engine/tests/durability.rs) |
| Session sequence and phases | [Session dispatcher](../crates/crfty-engine/src/coordinator/dispatch.rs), [run phases](../crates/crfty-engine/src/coordinator/session.rs), and [adapter process contracts](../crates/crfty-engine/tests/ab_av1_process.rs) |
| Output and restart | [Output flow](../crates/crfty-engine/src/coordinator/output_flow.rs), [startup recovery](../crates/crfty-engine/src/coordinator/recovery.rs), and [durability contracts](../crates/crfty-engine/tests/durability.rs) |
| Cancellation and process containment | [Supervisor](../crates/crfty-engine/src/coordinator/supervision.rs), [process supervision contracts](../crates/crfty-engine/tests/process_supervisor.rs), and [remux process contracts](../crates/crfty-engine/tests/remux_process.rs) |
| Path-add boundary | [Engine command surface](../crates/crfty-engine/src/coordinator/mod.rs), [engine input expansion](../crates/crfty-engine/src/scan.rs), and [writer settings boundary](../crates/crfty-engine/src/driver.rs) |
| Desktop reorder | [Native Queue view and reorder tests](../crates/crfty-desktop/src/queue.rs) |
| Action eligibility and add summaries | [Queue verdicts](../crates/crfty-core/src/queue_actions.rs), [verdict tests](../crates/crfty-core/src/tests/queue_actions.rs), [shared queue page and add summary projection](../crates/crfty-core/src/queue_projection.rs) and [local and remote view tests](../crates/crfty-desktop/src/remote/tests.rs) |

The [testing strategy](TESTING.md) owns commands and broader suite coverage. Passing those suites does not establish the pending lifecycle fixes or installed alpha acceptance.
