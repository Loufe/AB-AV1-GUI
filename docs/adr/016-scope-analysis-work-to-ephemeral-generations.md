---
status: accepted
date: 2026-07-21
---

# Scope analysis work to ephemeral generations

## Context and problem statement

The Analysis view must stream a large directory tree before probing finishes, cancel obsolete work when the selected roots change, reject late worker results. Its rows are a working view over filesystem observations and durable content facts, not new durable facts themselves. Putting the tree in the journal would persist stale filesystem topology; keeping it only in the desktop would let engine work and UI state diverge.

The application already has one ordered stream and reducer-owned standing ephemeral state for the conversion session, tools, aggregates, and telemetry. Analysis needs the same ownership discipline without sending the complete tree after every incremental batch.

## Decision drivers

* Obsolete discovery and probe workers must be unable to mutate a newer view
* Incremental batches must remain bounded; full-tree replacement per batch is unacceptable
* Durable observations and their Analysis presentation must appear in causal order on the stream
* Filesystem paths, cancellation handles, workers, and child processes must remain outside pure core state
* UI expansion, selection, sorting, and scroll position must not become domain state

## Considered options

* Persist the Analysis tree in `DurableState`
* Keep the tree and generation entirely in the frontend
* Keep the generation in the engine and trust workers to check cancellation
* Own a foldable ephemeral Analysis model in core and consume it in the desktop
* Publish a complete Analysis snapshot after every batch

## Decision outcome

Chosen option: **own a foldable ephemeral Analysis model in core, scoped by a reducer-allocated generation, and consume it in the desktop**, because this keeps the reducer as the final stale-result guard while allowing the engine and UI to consume bounded incremental deltas.

The complete ownership split is:

| State | Authority | Lifetime | Contents | Startup behaviour |
| --- | --- | --- | --- | --- |
| Durable facts | Core `DurableState` | Journaled across restarts | Stable media observations, full path bindings, content records, native analyses, verdicts, runs, outputs | Included in `AppSnapshot` |
| Analysis standing model | Core `AppState.analysis` | Process-local, not journaled | Current generation id, activity, public row facts, projected row statuses | A fresh engine starts without a generation |
| Analysis execution | Engine generation registry | Current generation only | Untouched native `PathBuf`s, row allocation, cancellation source, pending work, scan workers, child processes | Not replayed; a process restart has no generation |
| Analysis presentation | Desktop read model | Window lifetime | Core fold of row updates and activity | Defaults to an empty generation |
| Interaction state | UI components | Window lifetime | Expansion, selection, sorting, columns, scroll | Reconciled by `(generation, row_id)`; never sent to core |

No projection or renderer performs filesystem access. Durable facts enter only through durable commands; a row is a projection, not another durable fact.

The reducer allocates a monotonically increasing `AnalysisGenerationId` when new roots or an explicit rescan supersede the current generation. The engine reports [stage results](../ANALYSIS.md#stage-results) tagged with that ID. Core rejects stale results and checks each command against the current activity. Only core constructs public row states and chooses the next activity. This keeps late work harmless even if a worker cannot stop immediately.

| Event | Core transition | Engine action | Late/stale behaviour |
| --- | --- | --- | --- |
| Select roots / explicit rescan | Allocate next id; Reset to `Discovering` and no rows | Create native registry and cancel the prior registry | Prior-generation work may finish but mutation is rejected |
| Discovery batch | Insert new folders and discovered files during `Discovering` | Retain native paths under the same row IDs | Reject duplicate IDs and invalid parents |
| Directory failure | Attach a failure to an existing folder | Continue with other folders | Reject a missing row or file ID |
| Stage failure | Mark the current stage’s generation `Failed` | Stop the affected stage | Reject a failure from a different stage |
| Discovery complete | `Discovering` to `Discovered` | Finish traversal | Repeated stale completion is rejected |
| Start Basic Scan | `Discovered`/`Ready` to `BasicScanning` | Start a bounded probe pool for selected files | A missing-tool request is rejected before transition |
| Scan result | Update an existing file after any durable observation | Inspect, probe or report a file failure | Reject results outside `BasicScanning` |
| Scan complete | `BasicScanning` to `Ready` | Join workers and release child handles | Prior-generation completion is rejected |
| Tool, execution, or content fact | Re-project affected row statuses after the fold; publish changed rows in bounded batches | None | An ended generation is left as it ended; a `Discovered` or `Ready` generation accepts only existing row ids |
| Cancel | Current activity to `Cancelled`. Repeated cancellation is accepted without a delta | Drop pending work and signal the active task after acceptance | A later batch cannot change the cancelled/new generation |
| Process restart | `AnalysisSnapshot::default()` | Registry starts empty | Durable facts survive; the directory tree is intentionally rediscovered |

The driver and desktop apply the shared Analysis fold to bounded deltas. Journal replay restores durable facts. A fresh desktop starts discovery when the user selects folders.

All Analysis deltas use the driver's post-durable position. Discovery-only updates have no durable deltas, so the same ordering is harmless there. This extends the existing `SessionAggregates` rule: a consumer never receives a fact's projection before the fact itself.

Starting a new generation cancels the prior driver-local generation and immediately replaces its public state. Late results remain harmless even if the underlying OS operation cannot be interrupted.

| Requested work | Conversion active | Basic Scan active |
| --- | --- | --- |
| Discovery | Allowed | Starts a replacement generation |
| Basic Scan | Allowed with its own bounded worker pool | Rejected if already active |
| Conversion | Active conversion jobs continue | Allowed with separate workers |

Every `Scanned` or `SettledOutput` row carries an ephemeral `AnalysisRowStatus` projected by `project_row_status`. Projection and claim preparation both use `compose_execution`, `decide_job`, and the same reusable analysis selection. `applicable` is the tier a claim would reuse, `historical` the highest tier the content is known to have reached, and `analyze` and `convert` the action a claim for each operation would take.

| Current facts for the freshly selected `ContentKey` | Applicable level | Historical level |
| --- | --- | --- |
| Stable record, no native search | `Scanned` with `Unanalyzed` | `Scanned` |
| Searches exist, none under the profile and targets a claim composes now | `Scanned` with `Inapplicable` | `Analyzed` |
| Located tools not yet verified | `Scanned` with `ToolchainUnverified` | Unchanged |
| Native search satisfying the current reuse contract | `Analyzed` with its prediction | `Analyzed` |
| Native `NotWorthwhile` verdict | `convert` is `Skip` when the request's floor is at or above the recorded one | `Analyzed` |
| Converted or Remuxed content verdict | `Converted` with the measured summary | `Converted` |

Historical level is the maximum supported by native analyses and verdicts. A row requires an observed file. Translated observations belong to History and contribute to the separate imported Statistics cohort (ADR-025).

Native analysis reuse is exact except for the documented target relation:

| Input to reuse decision | Rule |
| --- | --- |
| Content identity | The record must be the one selected by the row's freshly observed probable `ContentKey` |
| Requested target | A result at or above the new requested target may satisfy it |
| Fallback result | A result below the requested target is reusable only for the identical requested target, floor, and step |
| Preset / maximum encoded percent | Exact match in `AnalysisProfile` |
| Sample count / sample duration / thorough mode | Exact match in `AnalysisProfile` |
| Actual decode mode | Exact decoder-granular match; software, CUVID, and QSV are distinct |
| ab-av1 / FFmpeg / encoder revision | Every revision must match exactly |
| Decode preference | Not separately compared; the actual decode mode above is the measurement identity |
| Overwrite/output settings | Do not affect a CRF-search measurement |
| `AnalysisIntent::Refresh` | Explicitly bypasses reuse even when the applicable level is `Analyzed` |

Basic Scan publishes the observed row after any durable write. Other rows keep their own metadata, including rows with the same content key. A recorded analysis or finished job can change shared facts, so core refreshes the rows observing that content after folding the command. See [Basic scan reducer cost](../ANALYSIS.md#basic-scan-reducer-cost) for the measured cost of each approach. Tool, base execution, or hardware decode changes refresh every row. Changed rows are published in batches of at most 128 rows. Historical estimates and confidence remain outside this record.

### Consequences

* Good: Cancellation races cannot leak stale rows across generations
* Good: Discovery and probing remain incremental and bounded
* Good: The UI never owns domain freshness or level decisions
* Good: Durable observations precede the rows that summarize them
* Bad: The desktop retains one process-local read model
* Bad: Restart intentionally discards in-progress discovery and scanning

## More information

See ADR-002, ADR-004, ADR-006, ADR-007, and ADR-025.

Implementation references:

* Rust's [`std::fs::read_dir`](https://doc.rust-lang.org/std/fs/fn.read_dir.html) documentation specifies that entry order is platform/filesystem dependent, may change between calls, and must be explicitly sorted for reproducible output. It also notes that advancing the iterator can independently fail.
* [`walkdir::WalkDir`](https://docs.rs/walkdir/latest/walkdir/struct.WalkDir.html) demonstrates the standard iterator-of-results error model and link-following controls, but its depth-first traversal does not provide this ADR's breadth-first row-allocation contract.
* [`ignore::WalkBuilder`](https://docs.rs/ignore/latest/ignore/struct.WalkBuilder.html) is useful prior art for non-followed links and iterator/visitor traversal. Its ignore-file, hidden-file, and glob semantics are intentionally not part of Analysis discovery.
* [ripgrep's deterministic-output discussion](https://github.com/BurntSushi/ripgrep/blob/master/FAQ.md#how-can-i-get-results-in-a-consistent-order) documents that its sorted output disables parallel traversal. Level 0 makes the same ordering-over-parallelism tradeoff because stable row IDs and batches are part of the public contract.
