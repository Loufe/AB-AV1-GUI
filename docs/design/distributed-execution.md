# Remote control and distributed execution

Status: working proposal for CRFty V3. The source baseline is `d8856c0`.

A Linux VM hosts a media library, runs the queue and keeps its History. A Windows desktop can manage the VM without installing media tools or mounting a share. When the user enables contribution, that desktop can encode a different file alongside the VM. Standalone mode keeps its in-process engine, native picker and direct file access.

The unit of scheduling is a file. The unit of execution is one attempt at a media operation. Keeping those units distinct lets one machine reuse a downloaded input through search, fallback and encode while the coordinator decides whether each next operation is still valid.

## One video per assignment

**Separate devices convert separate videos.** The queue represents a library. The VM takes A and the desktop takes B. Whichever finishes first can take C. If only A exists, exactly one device works on A and the other stays idle. Extra devices can reduce the time to finish a library. They cannot accelerate an individual file.

The coordinator assigns a complete video to one slot for the lifetime of a run. All fresh CRF searches, quality retries, decoder retries and the entire encode for that run execute on that device. Steps identify reports within a run. They are never independently schedulable. The VM can inspect the original, validate a returned file and publish it without encoding any part of the desktop's video. No segments, shared frames, speculative duplicate encodes, partial handoffs or merging results.

**Lost contact.** An expired heartbeat revokes authority but cannot establish that the encoder stopped. Keep the affected source blocked across disconnection, controller retry, removal and re-addition, aliases and coordinator restart. Persist the assignment before authorizing execution. Clear the block only on confirmed process settlement or explicit operator confirmation that the original worker has stopped. Retry alone never clears it. Unrelated videos remain eligible. If a device disappears permanently, the trade-off is manual confirmation for that file. A new run begins from the whole input.

## Design map

| Question | Design boundary | Existing contract to preserve |
| --- | --- | --- |
| What starts, and what closes with the window? | [Launch modes](#launch-contract) and [controller lifetime](#the-controller-boundary) | [Desktop commands and events](event-stream.md) |
| Who resolves a file chosen from Windows? | [Files and settings](#files-and-settings) | [Analysis](../ANALYSIS.md) |
| Can B finish while A is running? | [Queue order](#the-concurrency-contract) and [stop races](#dispatch-and-cancellation-races) | [Queue identities](../QUEUE.md) and [History](../HISTORY.md) |
| Which machine decides whether to retry? | [Media attempts](#the-execution-boundary) | [Supervision](../SUPERVISION.md) |
| When can the desktop discard its copy? | [Transfer and settlement](#network-and-publication) | [Output ownership](../adr/020-own-output-promotion-as-a-journaled-transaction.md) |
| Which tests prove the boundaries hold? | [Acceptance experiments](#capability-boundaries-and-acceptance-experiments) | [Testing](../TESTING.md) |

### One conversion across two hosts

The controller selects a Linux folder by reference. The VM observes the source, chooses the desktop slot and freezes its execution profile. The desktop downloads the file once. After search, the VM commits the measurement and opens the output transaction before authorizing encode. The desktop streams back a candidate. The VM verifies and publishes it, records History and acknowledges settlement.

| Interruption | Authority and visible outcome |
| --- | --- |
| Window closes during a VM encode | The VM continues. Reconnecting restores progress |
| Contributing window closes during its own encode | Offer finish and close or stop and close. Keep the process alive until the local worker settles. A separate headless worker is independent |
| Worker loses contact before the VM accepts the candidate | The VM can revoke the assignment. A stale report cannot finish the item. Show interruption and offer explicit retry after confirmed process settlement |
| Worker loses contact after acceptance | The VM finishes settlement. The worker queries status before discarding its candidate |
| VM restarts | Invalidate sessions and recover the ledger before dispatch. Refresh the controller view and reject expired references |

### Proposed choices to verify

A service on a minimal Linux installation, a loopback listener behind an encrypted tunnel, and strict queue order are working choices. Their tests are a clean install, a connection from a separate Windows host and a busy local slot with a server-only job at the head. The cost of strict order is visible idle capacity. The [explicit exclusions](#explicit-non-goals) apply regardless of these results.

## Ownership

```text
Desktop views ── user actions and queries ──► Local connection or HTTP client
                                                     │
                                                     ▼
                                         Coordinator on the media host
                                           │        │           │
                                  single writer   file I/O   run supervisor
                                      │                         │
                              SQLite and Settings       one slot per active file
                                                         │               │
                                                  local adapter    remote worker
                                                         │               │
                                                  server paths      scratch paths
```

| Decision | Owner | Boundary |
| --- | --- | --- |
| What can run and which evidence qualifies | Core reducer and policy | Pure decisions over supplied facts. No I/O or wall clock reads |
| What the source and destination mean | Coordinator in the engine | Native paths, probes, reservations, publication and recovery |
| What a tool actually did | Executor on the assigned host | One typed attempt, bounded diagnostics, progress and a settled report |
| What survives a crash | Existing driver and History store | Commit before acknowledging a durable transition |
| What crosses machines | Network adapter | Explicit role-specific requests and replies. No internal commands or filesystem handles |
| What the user sees and selects | Desktop | Presentation, connection, focus and stable selections |

Keep the existing crates through local refactoring. Add a network crate when the remote client exists. Keep transport dependencies there.

## Available capabilities

The [controller guide](../REMOTE.md) describes the supported desktop and server workflows. The server runs one or two local slots. The [worker session protocol](../../crates/crfty-engine/src/worker.rs) accepts registration, renewal and reports on a separate authenticated route. A [connected desktop or headless worker](../REMOTE.md#worker-sessions-and-recovery) can convert a separate video while local slots are busy. The server streams the returned candidate into its journaled stage and owns verification and publication.

## Launch contract

Each archive ships `crfty` for interactive use and `crfty-cli` for unattended work. Select a validated launch mode before creating a window, locating media tools or taking a data-directory lock. Double-click opens the existing standalone application. A saved connection identifies the server and its credentials. The following examples use the profile `home`.

| Invocation | Presentation | Queue owner | Execution on this host |
| --- | --- | --- | --- |
| `crfty` | Native window | Local, private | Local |
| `crfty-cli --serve` | Linux service | Local, listening | Local |
| `crfty-cli --headless` | Linux, one pass | Local, private | Local |
| `crfty-cli --confirm-worker-stopped RUN` | Linux, recovery | Local, private | None |
| `crfty --connect home` | Native window | Remote | None |
| `crfty --connect home --contribute` | Native window | Remote | Contributing worker |
| `crfty-cli --worker home` | Headless | Remote | Contributing worker |

These launch presets cover the supported combinations. A server starts a local slot by default. The coordinator retains local inspection and publication tools. The desktop contribution control and the launch flag use the same worker lifecycle. A user who wants contribution independent of the window can run the headless worker alongside a controller-only window. Give each worker exclusive ownership of its scratch workspace.

Parse once into an enum with one variant per mode. Model the remote window's contribution as a field on that variant. Reject combined hosts, missing profiles and stray flags before side effects. Never fall back to standalone when a requested connection fails. A desktop connection owns views and optional contribution. Closing it cannot shut down the VM. A headless worker owns neither a library nor a History database.

### Startup and packaging

The desktop and Linux service use the engine's shared startup code for data paths, local capacity, locking, logging and recovery. The desktop supplies a repaint callback. Service commands allow sleep and run without a display or session bus. A connected window and a separate worker skip local coordinator startup.

Only the desktop opens a window or native dialog. Windows builds of `crfty-cli` accept the worker mode. Keep `crfty-media-relay.exe` beside the Windows programs so the worker and standalone desktop use the configured FFmpeg and ffprobe.

The release workflow packages both programs from the same build. Linux acceptance starts the service with `crfty-cli` and controls it with `crfty`. The [testing guide](../TESTING.md#linux-headless-acceptance) covers command-line dependencies, signal handling and recovery.

### Explicit non-goals

- Automatic worker discovery, peer-to-peer transfers and shared filesystem optimizations
- Intelligent load balancing, video chunk distribution and automatic mid-encode migration
- A distributed database and multiple independent Analysis sessions
- A web frontend and a custom network protocol

Use saved connections, a single coordinator, one shared Analysis generation, ordered whole-file assignments and standard HTTP. A retry starts a new attempt. No execution state moves between hosts.

Use concrete Rust types for the official CLI and FFmpeg. Local and remote are ways to reach the same implementation. A generic encoder plug-in interface adds no value here. Keep synchronous engine calls off the async reactor and off the renderer. File transfers, probes and process waits never occupy the writer.

## The controller boundary

The [desktop event contract](event-stream.md) already handles startup, backlog and reconnection. The coupling extends beyond command submission.

| Existing code under `crates/` | Refactoring boundary |
| --- | --- |
| `crfty-desktop/src/app.rs` and `runtime.rs` | A connection owner handles startup, subscription and shutdown. Only an owned local runtime receives shutdown on close |
| `crfty-desktop/src/history.rs` | Local and remote reads use `UserCommandSender::read_history` for bounded pages, keyset cursors, filters and revisions |
| `crfty-desktop/src/queue.rs`, `analysis.rs` and `settings.rs` | Separate choosing media from native dialog calls. Gate reveal, open, drag-in and executable selection by host capabilities |
| `crfty-engine/src/coordinator/mod.rs` | Keep `UserCommandSender` local. Translate public actions into its operations. One server subscriber drains engine events even with no connected window |
| `crfty-engine/src/driver.rs` | Build a view after committed batches. Preserve ordering between a fresh baseline and later changes |

**History pages.** The host keeps the cursor because its sort key can contain a file name. The controller receives an opaque token. The engine checks the cursor against the order, direction, outcomes and search text before it opens the database. The host rejects an unknown token or a cursor from another query. A stopped engine or a storage failure makes History unavailable. Storage diagnostics stay on the host.

**Report refresh.** Each queue poll carries the host namespace and the [engine subscriber’s](../../crates/crfty-engine/src/driver/read_model.rs) History, Statistics and Analysis revisions. A job can finish outside the visible queue page between polls. A scrub can also remove names without changing the queue. The controller discards invalidated History and Statistics results, including replies that precede the poll in the same exchange. It requests only the visible report. Controls stay enabled during a routine poll. An action chosen then waits for the reply, and the controller sends it only if the refreshed view still allows it. Active scans keep their regular polling interval. Each server start creates a new namespace. A changed namespace invalidates prior replies, pages, selections and cursors even if the revision numbers match. Within one namespace, selections follow the [reconnect rule](../../DESIGN.md#local-and-connected-views).

**HTTP exchanges.** Controller and worker clients open one authenticated loopback connection per request. JSON requests share a deadline that covers the connection, request and bounded response. Media streams use the same connection setup with separate byte checks, cancellation and stall limits. The worker may retry an idempotent request once after a lost response. A controller that loses a mutation reply refreshes the view before offering another action.

**Controller data.** The protocol uses the same Analysis selection, History sort order and direction, and library role as the local code. The host limits a selection of individual rows to one page. Server settings expose scan extensions, hardware decoding, background Analysis capacity and privacy. Executable paths and output defaults stay on the server.

**Shared presentation.** Project queue rows, available actions, Analysis facts and worker summaries once, using the existing core rules. Local mode can feed the projection from its folded model. Remote mode projects on the server and sends display values and IDs. Keep the same row renderer and interaction code. No fake local paths, synthetic durable journal or second implementation of eligibility policy.

**Reconnect.** Use one controlling desktop and one shared Analysis generation. The server drains the existing single subscriber. A reconnect acquires a fresh committed view plus all active progress. A bounded notification stream can tell the client which view to request again. Subscribe before fetching, retain notifications during the read and refresh on overflow. The controller sends every exchange in order from one long-lived request thread, so polling never starts another thread. A broken link leaves the last view visible with mutations disabled. Discard replies from an old connection or generation. A timed-out mutation has an unknown result. Refresh before offering another submission.

The existing `AppSnapshot` includes durable records and Settings. The controller needs the visible queue, Analysis view, tool readiness, active runs and aggregates. Keep History paged. Send elapsed durations in place of process-local `Instant` values. Measure large scans before designing remote deltas. A progress update must never require downloading the whole library.

### Visibility after queue edits

For a confirmed queue edit or session command, the host asks the driver for a marker on the existing event stream. The driver publishes the command's changes before acknowledging it. It emits the marker between committed batches. The host applies events through that marker before answering the next request. Only one marker can be outstanding because the host processes these requests serially. The marker stays inside the engine connection.

An unknown command result, a full command channel, a lost subscriber or a marker timeout requires a fresh snapshot. The host disables edits during recovery and replaces the stream so a late marker cannot satisfy the next edit. It never resubmits the mutation. A fatal event stops the service.

The table shows medians from 11 alternating release trials per case on a four-vCPU Linux VM with a Ryzen 5 5600X and Rust 1.100.1. Each synthetic Analysis generation had one queue item and one operational media record per ten discovered rows. One item was stopped and the rest were pending. After loading the initial snapshot, the host moved the third item up, retried the stopped item and removed the second original item. Both paths used the same driver, SQLite on tmpfs, event forwarder and queue projection.

Each pair gives **snapshot / marker**. Visible time starts at the driver's acknowledgement and ends with the first projected queue page, excluding HTTP and rendering. Writer time covers the subsequent snapshot or marker request from dequeue through publication. Allocations are cumulative bytes from jemalloc's per-thread counters over those same intervals, rounded to decimal kB. They exclude the forwarder and the original edit transaction.

| Analysis rows | Edit | Visible (ms) | Writer (ms) | Writer (kB) | Host (kB) |
| ---: | --- | ---: | ---: | ---: | ---: |
| 1,000 | Move | 20.170 / 0.055 | 0.083 / 0.003 | 421 / 0.26 | 400 / 41.8 |
| 1,000 | Retry | 20.185 / 0.038 | 0.083 / 0.003 | 421 / 0.26 | 400 / 6.3 |
| 1,000 | Remove | 20.178 / 0.034 | 0.104 / 0.003 | 421 / 0.26 | 400 / 6.4 |
| 50,000 | Move | 22.405 / 1.015 | 10.980 / 0.006 | 20,831 / 0.26 | 400 / 2,005 |
| 50,000 | Retry | 22.129 / 0.078 | 7.961 / 0.005 | 20,831 / 0.26 | 400 / 6.3 |
| 50,000 | Remove | 22.350 / 0.101 | 4.572 / 0.004 | 20,831 / 0.26 | 400 / 6.4 |

The snapshot path polls every 20 ms. Receiving the marker directly avoids that wait and the writer's full copy. The host still folds the pending order on moves, so its allocation grows with queue length.

## Files and settings

Use server-configured library roots with distinct read and write permissions. Browse one directory at a time. Give each listing an opaque reference scoped to the current server session. Resolve it on the host and reject expired references. Check the resolved object against the allowed root on use, including symlinks and reparse points. Restrict the service account to the intended directories.

The browser reference selects a folder or file. The existing [Analysis generation and row IDs](../adr/017-keep-analysis-paths-engine-native.md) select discovered rows. A queue add resolves references while valid and persists native paths through the existing writer. The host resolves both references and checks readiness before replying, then expands the selection on its own thread so slow storage cannot exceed the exchange deadline. It accepts one add at a time. Each queue view carries the latest add as running or finished with its counts by skip kind, file error, rejection or unknown result. The host publishes the finished state only after the queue view includes the added rows. The controller reports the outcome from the first later view after its add was accepted. Paths that cannot round-trip through the journal still produce `PathNotPersistable`. Browsability alone does not guarantee queue eligibility.

A separate-folder target needs the source root as well as the chosen destination. Keep the current distinction between adding a folder and adding an individual file. Resolve the output on the VM. Check prospective destinations against other sources, including queued inputs. A replace request for `film.mp4` can target a separate queued `film.mkv`. Report this as a conflict even when overwrite is enabled. Serial execution alone cannot protect that second input.

| Scope | Examples |
| --- | --- |
| Server | Library roots, queue, quality policy, destination, overwrite, History privacy |
| Worker | Local executable locations, scratch directory, participation and capacity |
| Desktop | Active connection, window, theme, display preferences |

Remote management requires no local tool probe. A contributing desktop verifies its own tools. The VM still needs its media tools for inspection, local work, verification and recovery. Preserve degraded mode when tools are missing.

Initialize logging once per process, including a desktop that also contributes a worker. Apply the existing [log privacy contract](../adr/014-scrub-paths-inside-the-log-sink.md) to both hosts. Exclude credentials, raw request bodies and authorization headers from diagnostics even when path masking is off. Keep hostnames out of durable worker evidence.

## The concurrency contract

The [queue contract](../QUEUE.md) uses a **dispatched prefix in dispatch order and a pending tail in user order**. A dispatched row can be active or finished. Completion keeps the row in place. Retry moves a row to the tail. A released reservation returns to its recorded position in the pending tail. Keep selection by `QueueItemId`. The [event-stream contract](event-stream.md) covers reconnect progress for all active runs.

```text
Queue order       A queued     B queued     C queued     D queued
Two assignments   A running    B running    C queued     D queued
B finishes        A running    B finished   C queued     D queued
Reorder pending   A running    B finished   D queued     C queued
Next dispatch     A running    B finished   D running    C queued
```

One server dispatcher prepares one file at a time while existing encodes continue. It chooses the first eligible file in queue order and keeps remuxes and standalone searches local. If only the VM can serve the first file and it is busy, a worker can take the next eligible conversion. A file blocked by an active source waits for the conflicting assignment to settle. The dispatcher releases the reservation in both cases and checks other rows.

The [local dispatcher](../../crates/crfty-engine/src/coordinator/dispatch.rs) prepares one reservation at a time and runs up to two assignments concurrently. Each local slot owns an encoder runtime. The [supervision contract](../SUPERVISION.md) covers wakeups and cancellation. Live admission and journal replay validate active identities, slots, and resource conflicts.

The writer alone grants assignments. Store the binding once and derive occupancy. A slot is local to a registered worker session. Keep socket handles, heartbeat timers and live credentials out of durable state. Record the execution profile and any worker provenance needed to interpret History. Worker display names can identify people and should stay out of anonymized records.

Resolve names and collect native identities outside the reducer. Submit comparable resource facts for one atomic admission decision. Existing files require native identity checks for aliases. For absent targets, compare the resolved parent and host-native name. Fail closed on ambiguous destructive conflicts. Hold reservations through output settlement. External writers still require source and destination reassessment.

If a previous worker has unknown termination status, exclude its source from dispatch while allowing other files through. If observed content matches work in flight, wait for that run and inspect again before preparing. Apply the existing `Refresh` and duplicate policy. A sampled content key predicts duplicate content. It cannot authorize replacement or prove transfer integrity.

**Stop and recovery.** Drain closes admission while allowing assigned work to settle. Force Stop latches cancellation for every active scope. Cancelling one run leaves other slots available. An ordinary worker disconnect affects its assignment. An unknown SQLite commit result stops dispatch and requires recovery. Preserve [atomic terminal recording](../HISTORY.md) and quiescent compaction. Recover the active runs before accepting new work. Terminal order can differ from allocation order.

### Dispatch and cancellation races

Keep one session thread behind `Effect::StartWorker`. The driver already coalesces that effect in `reconcile_effects`. Starting a session thread per slot would fight both that rule and the supervisor's stop-and-join behaviour. Let the session thread manage a bounded set of run tasks. A remote slot advertises availability to that dispatcher. HTTP handlers never run a second reservation loop.

1. On capacity, reserve the first eligible row through the writer. Allow several prepared runs and at most one outstanding unprepared row. Register its probe cancellation before inspecting the source.
2. Supply the observation, eligible slot and verified facts to preparation. Recheck the reservation, stop state, slot availability and conflicts in the writer. A slot lost during the probe leaves no published assignment. Release or wait for a capacity change, then reassess the source.
3. Hand the committed assignment to its run task. The dispatcher returns to admission. The run task alone sequences attempts, checks and settlement. At completion it wakes the dispatcher and releases the slot after the writer accepts the outcome.
4. When no eligible item remains, wait for a queue addition, a capacity change or settlement. Check pending and active work together in the writer before changing a running session to idle. A queue add committed before that decision keeps dispatch alive. An add committed after idle waits for Start.

Assignment is the drain boundary. The writer releases an unassigned reservation and lets assigned work finish. Targeted cancellation applies to one run. Force Stop also reaches later registrations in the same session.

## The execution boundary

[Session orchestration](../../crates/crfty-engine/src/coordinator/session.rs) already chooses skip, remux, analysis or encode. [Job orchestration](../../crates/crfty-engine/src/coordinator/job.rs) interleaves policy, source checks, tool launches and settlement. Extract the launch and report exchange from that code. Keep the surrounding decisions in one coordinator.

```text
Coordinator                                      Assigned slot
observe → prepare → freeze profile
authorize input ───────────────────────────────► materialize once
check source → Search(target, mode) ───────────► ab-av1 crf-search
assess source ◄───────────────────────────────── measurement or typed failure
choose retry or durably record analysis
check source → Encode(crf, mode) ──────────────► supervised FFmpeg
assess source ◄───────────────────────────────── settled report and candidate size
authorize upload ──────────────────────────────► stream candidate
verify → promote → terminal commit
acknowledge settlement ────────────────────────► release scratch
```

A local slot uses the original and journaled stage directly. A remote slot gets a private directory with safe names and a coordinator-selected container extension. Keep the local copy through retries. The search adapter creates each temporary directory in the assigned scratch location.

Use small purpose-specific messages. The following shapes illustrate the division of responsibility.

```rust
enum Attempt {
    Search(SearchParameters),
    Encode(EncodeParameters),
}

struct AssignedAttempt {
    run: RunId,
    step: StepId,
    operation: Attempt,
}

enum AttemptResult {
    Searched(SearchMeasurement),
    Encoded(CandidateFacts),
    Failed(AttemptFailure),
    Cancelled,
}
```

The coordinator checks that a report matches the authorized operation and step. A step distinguishes two retries within the same run. Keep the existing claim and run identities. Only the server constructs `WorkerCommand`, `OutputDelta`, `SourceAssessment` and `ItemOutcome`. A remote worker never supplies a command line, executable, final path or verdict.

- **Search.** Use the official CLI JSON adapter. Check the VM source before and after each settled attempt. Report every completed trial with the search outcome, including a cancelled or failed one. Reject a report that lists more trials than ab-av1's CRF range and step allow. Local and remote slots classify a settled search through the same code. A result that no measurement can hold ends the search on either slot, and the software restart never retries it. Record successful analysis before authorizing encode. A cache hit skips the search.
- **Encode.** Use the existing directly supervised FFmpeg command and machine progress parser. Send one settled report. A failed hardware decode can trigger the existing software retry only after confirmed process cleanup and source reassessment. Local retries retain journaled restaging. Remote retries recreate only worker-owned scratch.
- **Profiles.** Split portable verified revisions and decoder support from `LocatedTools`. Feed the chosen worker's facts into `compose_execution` before `select_job_action`. Preserve `permitted_profiles` and record actual decoder use. Analysis can show a cached prediction with its profile. Final reuse is decided at assignment.
- **Timing.** Keep search and encode durations separate from transfer and queue wait. The worker measures tool time locally. The coordinator orders events and records wall-clock outcomes. No comparison of monotonic clocks across hosts.

The extra round trip at each attempt boundary preserves source checks and fallback rules. It costs no extra media download. A brief disconnect can let a running tool finish. Starting a new attempt requires the coordinator again.

## Network and publication

The loopback listener separates controller requests at `/controller/v1` from worker requests at `/worker/v1`. An independent credential enables the worker endpoint. Workers initiate all connections. Small typed requests carry control information. A streamed body carries media. A controller subscription carries notifications and progress. Keep a separate path for heartbeats so a slow upload cannot block cancellation. Use authentication even on a private network. Start on loopback behind an existing encrypted tunnel. Direct local network access needs authenticated encryption and explicit pairing. Keep controller and worker permissions distinct.

The server accepts at most 16 live worker registrations. A worker uses a fresh random 32-byte nonce per registration and reuses it to recover a lost registration reply. The server assigns a random session ID and a slot. A valid exchange renews a 30-second lease on the server’s monotonic clock. Restart drops all sessions. A separate controller connection has no bearing on the lease.

The worker polls on its control thread. During a transfer or media operation that thread renews the lease independently. Each operation runs in a scoped thread that owns its blocking work through process settlement. The worker checks the exact step again after download and before upload. A waiting reply keeps the verified input available between steps. An idle reply releases it. A matching search report accepted before expiry can still reach the queue writer after expiry. Only a live session can start another operation. The writer checks source continuity and execution profile before recording a reusable measurement.

The [media client](../../crates/crfty-network/src/http/media.rs) sends the session and step in a sensitive `crfty-assignment` header. The input response and candidate request carry an initial `crfty-media` header with the container extension, exact byte count and lowercase BLAKE2b-512 digest. The sender hashes the file before streaming. The receiver counts and hashes the body independently. HTTP 204 with matching metadata confirms receipt. The worker protects the candidate on disk before upload. After a receipt or an ambiguous response it queries settlement for the exact step. It keeps the copy while verification is pending or the result is unknown. Only confirmed settlement or rejection permits cleanup.

The coordinator commits the assignment, source hold and start before exposing an operation. A worker polls for its current step and reports its result with the exact slot, claim, run and step number. The server retains the last accepted report for retries. Only the coordinator can advance to a new step. Cancellation restricts a pending step to a cancellation acknowledgement. Lost contact invalidates authority and leaves the [source hold](../QUEUE.md#stopping-and-containment) intact. Worker facts include the platform, hardware decoders and the same [tool revisions](../adr/007-pin-decode-mode-in-analysis-identity.md#tool-evidence) as local claims. Durable measurements exclude addresses, credentials and command lines.

| Exchange | Retry contract |
| --- | --- |
| Request work for a slot | Return its outstanding assignment if the original reply was lost |
| Request current step | Return the same step until a matching result advances it. The worker retains its in-flight or completed attempt |
| Report a result | A matching duplicate receives current status. A conflicting result or obsolete step cannot advance the run |
| Renew or request cancellation status | Use server monotonic time. A lost controller connection has no effect on a worker lease |
| Transfer input | Bind the stream to the authorized run and observed source. Restart a failed transfer after reassessment |
| Transfer candidate | Allow one writer. Settle a partial stage before authorizing another transfer. Never append to partial bytes |
| Query settlement | A lost final acknowledgement prompts a status read. Only the coordinator publishes or records a terminal observation |

Bind authorization to the worker session, slot, active claim, run and expected operation. Validate on entry and again before accepting the result. Route cancellation, lease expiry and upload completion through one per-run owner. After a complete candidate has been accepted for server verification, the VM owns finalization even if the desktop disappears. An expiry before acceptance revokes authorization, closes the transfer and awaits cleanup before retry. A lost connection cannot prove a remote process has exited. Reject late results and let the worker settle its own process tree.

The coordinator keeps one record per worker session. Its readiness offer is unoffered, open or taken, and each offer names the run the worker last cleaned up, so a repeated offer answers a lost reply without opening the slot again. Its reservation is available, reserved, preparing or bound. A bound reservation carries the run, its cancellation and, once the run task binds it, the input source. Only an encode attempt carries an upload. The upload is staged, unused, writing, abandoned or received. A staged upload holds the empty output stage until a single transfer takes it. An unused upload closed that stage because the attempt ended before any transfer. An abandoned upload lost its writer before acceptance, which revoked the attempt. A received candidate is verifying, accepted or acknowledged. The slot takes no new assignment while the coordinator has accepted a candidate that the worker has not yet acknowledged through a settlement query. The record also keeps the step of the previous accepted candidate, so a worker that lost that reply can still settle it.

A contributor’s immediate stop revokes the current step. The slot retains that request across lease expiry because a settled report can outlive the session. Only a confirmed settlement passes the request to the writer. If the run ends as `Stopped`, the writer records its History and requeues the row atomically. Controller cancellation and Force Stop take precedence until that commit. An accepted candidate still follows normal verification and publication.

On restart, invalidate worker sessions and use [startup recovery](../../crates/crfty-engine/src/coordinator/recovery.rs). Release unprepared reservations, settle output transactions and preserve prepared interruptions and unresolved source blocks. A retry gets a fresh claim and run. Require explicit retry after a prepared interruption.

**Publication invariant.** Protect destination intent from the start of the encode. If the VM first samples the destination at upload time, an intervening file can become the apparent authorized preimage. Use [the existing output transaction](../../crates/crfty-engine/src/coordinator/output_flow.rs) before dispatching encode. Journal intent, create the stage exclusively and record its identity. Remote encoding leaves that stage empty until upload. Revalidate ownership on the opened staging handle before writing. Never truncate a path just because it has the expected name.

Stream directly into that stage with bounded memory, expected length and a digest calculated during transfer at both ends. Compare the digests before publication. Preserve the normal sync, media inspection, source checks and promotion path. A transfer digest establishes agreement about the transmitted bytes. Before a remote encode the server captures the source duration and stream mapping. Candidate checks include size, stable identity, AV1 codec, duration and mapped streams. FFmpeg copies all streams except data and encodes the first video as AV1.

A truncated file can retain a complete duration header. The [replacement rehearsal](../TESTING.md#validate-replacement-on-the-target-storage) also compares per-stream packet spans. This requires reading through both files and uses a bounded streaming probe. Separate-folder jobs avoid these extra passes. Neither check can establish the honesty of an untrusted encoder. Restrict participation to trusted hosts.

Keep complete verified candidates on source conflict under the [existing retention policy](source-continuity.md). Only remove partial stages with proven ownership. A worker cleans its own scratch after confirmed settlement or confirmed rejection. Retain a completed local candidate across an ambiguous upload response. Check capacity on the worker and destination independently, and handle disk exhaustion during the write.

### Tdarr comparison

The closest comparison is an [unmapped node](https://docs.tdarr.io/docs/nodes/nodes/). It exchanges a working file without mounting the library. Tdarr [separates server and node roles](https://docs.tdarr.io/docs/installation/getting-started/) even when they run together. The [public project](https://github.com/HaveAGitGat/Tdarr) documents the product and packaging. Its internal scheduling algorithm and recovery guarantees remain unverified.

| Observed behaviour | CRFty design |
| --- | --- |
| Tdarr [workers](https://docs.tdarr.io/docs/nodes/workers/) finish their current file when disabled. Cancelling a file leaves the worker eligible for more work | Distinguish **Finish and stop contributing**, **Cancel this file** and **Stop contributing now**. Close admission before cancelling for immediate stop. Show why a connected device is idle |
| Unmapped processing transfers the working file. Additional files can stay behind on the node. Even a quick remote health check transfers the entire input | Keep discovery, probes, standalone analysis and remux on the VM. A desktop receives a conversion only after eligibility checks. Return one self-contained candidate. Never infer the output name from the scratch name |
| Tdarr advises a dedicated cache because its cleaner removes unrelated files there | Treat the configured directory as a parent. Create a private workspace for each run. Only remove owned artifacts after settlement. Preserve unrelated files and outputs awaiting acknowledgement across restart |
| [Job reports](https://docs.tdarr.io/docs/other/job-reports/) preserve the sequence of work on a file | Use the existing Queue inspector and History. Show the failed phase, transfer byte counts and recovery action. Retain the previous run when retrying. Apply the existing privacy rules |
| The public [replacement plugin](https://github.com/HaveAGitGat/Tdarr_Plugins/blob/a4968bf8767e1bdb0d9ae313aad8888c41696d65/FlowPluginsTs/CommunityFlowPlugins/file/replaceOriginalFile/1.0.0/index.ts) stages beside the destination and attempts rollback. Its [copy helper](https://github.com/HaveAGitGat/Tdarr_Plugins/blob/a4968bf8767e1bdb0d9ae313aad8888c41696d65/FlowPluginsTs/FlowHelpers/1.0.0/fileMoveOrCopy.ts) checks byte counts and attempts a flush on the copy path | Retain the VM's journaled publication. Treat a failed sync as a failed publication even after all bytes arrive. Keep staged files out of discovery. Re-scan after restart to verify the completed verdict |

A worker can still renew while its transfer makes no progress. Track the last byte advance separately from worker contact. Test a large synthetic candidate stalled mid-upload while heartbeats continue. Surface the waiting phase, allow cancellation, settle the writer before retry and let unrelated files proceed. Distinguish a stalled transfer from server verification after the last byte.

## Implementation evidence

| Boundary | Research finding and consequence |
| --- | --- |
| Service lifecycle | [systemd process termination](https://www.freedesktop.org/software/systemd/man/latest/systemd.kill.html) distinguishes signalling the whole group from signalling the main process first. Test the packaged unit with an active child and forced shutdown. A manual shell run cannot establish service behaviour. |
| Data placement | The History store requests write-ahead logging in `history_store/database.rs`. [SQLite's write-ahead logging restrictions](https://www.sqlite.org/wal.html) require a local database. Keep the data directory on the VM's local filesystem even when the VM mounts media storage. |
| Root containment | [Linux path resolution](https://man7.org/linux/man-pages/man2/openat2.2.html) offers directory-relative constraints. Review safe Rust APIs against a directory swap between listing and use. Audit separately any path reopened by external media tools. |
| Exclusive execution | [Job execution semantics](https://kubernetes.io/docs/concepts/workloads/controllers/job/#handling-pod-and-container-failures) illustrate how a job configured for one completion can still start twice. Keep the source blocked when worker termination is uncertain. |
| Cancellation | [Tokio blocking tasks](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html) can continue after their caller aborts. Require a settled process report before releasing a slot. |
| HTTP retries | [HTTP semantics](https://www.rfc-editor.org/rfc/rfc9110.html#section-9.2.2) distinguish retryable effects from ambiguous writes. Look up assignment or settlement state before repeating an operation whose reply was lost. |
| Bounded transfer | [Hyper’s HTTP/1 buffer](https://docs.rs/hyper/1.13.0/hyper/client/conn/http1/struct.Builder.html#method.max_buf_size) limits buffered data. [Limited](https://docs.rs/http-body-util/latest/http_body_util/struct.Limited.html) bounds controller JSON requests to 4096 bytes, worker JSON requests to 64 KiB and responses to 1 MiB. The longest valid list of search trials takes about 52 KiB. The History search limit derives from the controller request bound, with room for the six-byte JSON escape of a control character. The client declines an oversized request without sending it and reports HTTP 413 as a rejected request. Media uses a separate streamed byte budget. [Intermediaries may discard trailers](https://www.rfc-editor.org/rfc/rfc9530.html#section-6.4), so require the initial digest header even for chunked input. |
| Publication | [TempPath persistence](https://docs.rs/tempfile/latest/tempfile/struct.TempPath.html#method.persist_noclobber) can leave a staging link after successful publication. Verify recovery with both names present. [Linux rename](https://man7.org/linux/man-pages/man2/rename.2.html) can replace an existing destination. A prior identity check alone cannot exclude a racing external writer. Document the supported filesystem assumptions. |

## Capability boundaries and acceptance experiments

Each capability below can be exercised independently. Remote control has value with a single sequential server worker. Parallel scheduling can be proved entirely on one machine. Running separate videos on two devices needs both.

| Capability | Evidence that the boundary holds |
| --- | --- |
| Local controller separation | History paging, Analysis selection, queue editing and shutdown pass through the connection owner. The renderer performs no engine wait |
| Headless control | A Windows controller without media tools browses Linux directories, scans, starts a queue, disconnects and returns to the correct active view. No share or GUI session on the VM |
| Concurrent scheduling | A and B start. B completes. C starts. A is stopped. Replay every committed prefix. Check IDs, row order, telemetry, verdicts and one History observation per terminal run |
| Portable attempts | A real search followed by an encode runs from an isolated workspace. Force a retry, a cancellation and a cleanup failure. The coordinator alone decides what follows |
| Remote contribution | Run one VM slot and one desktop slot. Drop the link in each phase. Repeat a report, lose an upload acknowledgement and return an expired result. The current assignment alone can publish |
| Destructive output | Exercise same-path replacement and separate retirement, two inputs with one stem, aliasing, a changed destination, a full disk and a crash after each journaled output transition |

Extend the reducer and journal tests with deterministic interleavings. Exercise the real store in `durability.rs` and `history_storage_crash.rs`. Use existing real-process fixtures in `ab_av1_process.rs`, `ab_av1_real_media.rs` and `process_supervisor.rs`. Drive transport failures over loopback. Verify the mixed Windows and Linux pair separately with synthetic files, including a Linux filename Windows cannot create.

Compare standalone behaviour against the same source build before refactoring. Record completed videos per library, queue wait, probe time, transfer bytes, scratch peaks, memory, frame responsiveness and reconnect size. Include a busy storage volume and an interrupted upload. Measure the same multi-file library in separate trials on the VM alone and on both hosts with distinct files per device. Report elapsed library time. Include a single-file control where the second device remains idle. Preserve the existing [History performance guardrails](history-storage-workload.md).

Keep standalone execution independent of sockets, serialization and media copies.
