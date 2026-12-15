---
status: accepted
date: 2026-07-20
---

# Filter queue adds at enqueue

## Context and problem statement

The V2 application decided queue membership interactively and late: adds popped conflict dialogs (replace / keep both), re-adding a path could create a second copy, one edit wrote a suffix or folder across every pending item, and Analyze adds were pre-filtered against cached analyses. In V3 every mutation rule lives in the pure reducer (ADR-002) and the queue replays from the journal (ADR-004), so queue semantics must be decidable from command payloads plus durable state, and each deliberate divergence from V2 needs a recorded rationale. This record covers the shipped queue-command semantics as one decision.

## Decision drivers

* Enqueue decisions must be computable in the reducer from command payloads (path hash, file stamp) plus durable state, no I/O, no dialogs (ADR-002)
* Replay validation requires a journaled `QueueAdded` to fold to a `Queued` item; born-finished rows would weaken that invariant
* Adding a folder where most files are already converted is the routine case, not an error: it must not interrupt with modal dialogs
* Facts improve over time: enqueue has only a path and stamp, while claim time holds a content observation, so each tier filters on what it can trust
* The queue keeps dispatched rows in dispatch order and pending rows in user order. Active jobs keep their parameters.

## Considered options

* Port V2 semantics: conflict dialogs with keep-both, duplicate items per path, bulk writes across pending items, Analyze adds pre-filtered
* Filter at add with a typed summary; one item per path; per-item edit; retry in place; Analyze adds unfiltered
* Enqueue everything and skip only at claim time, as visible skipped rows
* Snapshot the whole settings object into each queue item (FastFlix's approach; rejected: it produced deep-copy sprawl and brittle deserialization in the field, and the claim already freezes the resolved `JobSpec`)

## Decision outcome

Chosen option: **filter at add with a typed summary**, together with the command semantics below.

Direct adds apply [enqueue policy](../POLICY.md#verdicts-and-freshness) to cached facts. The reducer counts exclusions by reason in a `QueueAddSummary`. Without reliable facts it accepts the request and leaves the decision to preparation. Analysis uses its row preview for policy decisions. Both paths check for unfinished items at the same path and exclude paths the journal cannot store (ADR-017).

Creating finished items at enqueue would weaken the replay rule that `QueueAdded` produces a queued item. Deferring every check to claim would fill the queue with work already known to be unnecessary. When preparation discovers a reason to skip an existing item, the row stays visible with its terminal reason. `AnalysisIntent::Refresh` bypasses verdict checks.

At most one unfinished item exists per path. When a finished item shares that path, Retry directs the user to the unfinished item. Re-adding a queued path is counted in the summary rather than duplicated or offered a keep-both dialog; `Edit` changes what happens to that path. Editing is strictly per-item (operation, intent, output target, overwrite) and allowed only while no session is running. A run's work is frozen at start, so operation and output are not editable mid-run. V2's write-to-all-items bulk edits are deliberately not ported because a frontend loop over per-item commands batches into one fsync. `Retry` resets a finished item in place and moves it to the queue's end, preserving the shape invariant instead of re-adding. Analyze adds are not pre-filtered against cached analyses. Claim-time reuse makes a cached re-analysis near-instant, while earlier filtering would duplicate profile matching on weaker facts.

The reducer allocates queue IDs only for accepted requests. `QueueAdded` advances a durable high-water mark that survives removal, restart, and compaction; callers never supply IDs. Allocation and membership belong to the same durable batch, and exhaustion rejects that batch without partial additions.

The writer reserves the first eligible row in pending order. Strict head-of-line dispatch can strand a worker when an earlier row needs a busy local slot or conflicts with an active source. The dispatcher defers those rows until the needed capacity or source becomes available. Each reservation records its pending position to preserve priority on release or restart. Replay validates that position, the queued job and the next identity pair. The dispatcher’s temporary exclusions stay in memory because they depend on live assignments.

Analysis actions use one current generation and native paths supplied by the engine registry. Scanned rows filter by the chosen operation's current eligibility, which Basic Scan derived from the same policy. Rows still awaiting Basic Scan carry no enqueue facts, so they enqueue unfiltered and defer every verdict to claim time. All rows then pass through `AddToQueue`'s shared path rules. The action's typed result is its only summary and counts selection, scan, and policy exclusions. Historical levels and estimates do not prevent enqueue. The complete action contract is in [`docs/ANALYSIS.md`](../ANALYSIS.md).

### Consequences

* Good: Ineligible files with enqueue facts never occupy the queue or the journal; routine adds stay non-interactive end to end
* Good: Every filtering rule is pure, deterministic, and covered by reducer decision tables; replay invariants stay strict
* Bad: A skipped file is visible only as a count in the summary toast, not as an inspectable row: finding out *why* a specific file was skipped requires re-adding with `Refresh` or consulting history
* Bad: An Analysis row enqueued before Basic Scan reaches it skips a decided verdict only at claim, as a visible skipped row
* Bad: Bulk operations cost one command per item on the wire (mitigated by driver batching)

## More information

The command surface these rules ride on, including why bulk edits are frontend loops over per-item commands rather than one bulk command, is in `docs/design/event-stream.md`.

See ADR-002 (reducer owns mutation), ADR-004 (journal replay), the enqueue policy in `crates/crfty-core/src/policy.rs`, and the replay validation in `crates/crfty-core/src/journal.rs`.
