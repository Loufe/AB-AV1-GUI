# Analysis pipeline

Each folder choice starts a new Analysis generation. Discovery streams names without probing. Basic Scan uses the files in the engine’s native path registry for that generation. It does not walk the folders again. The desktop displays the rows and activity published by core.

## Production view

**Choose folders…** opens the native multi-folder picker. **Choose server folder…** starts discovery from a server library. See the [local and connected views](../DESIGN.md#local-and-connected-views) for the differences in scope and available data. The flat table shows file names and relative folders, current applicability, media facts, and applicable search predictions or measured input and output sizes. Before conversion, the input size comes from inspection. After conversion, the input and output sizes describe the same run, including when the output replaced the original at the scanned path. Folder failures appear alongside files. Healthy folder rows supply presentation context without becoming selectable work. Discovered files and basic scans have no pre-search size or time estimates. Search predictions are explicitly labelled and never derived from historical standing. A failed refresh retains labelled previous metadata and withholds the old prediction.

Scan, Analyze and Convert target the selected files, including any hidden by the filter. The menu next to each action offers a one-time override for all published files. When a filter matches files, the visible option submits their row IDs, including matches outside the current scroll area. Remote Analysis filters only the current page. On a multi-page discovery, **Visible** targets the current page even with an empty filter. **All** spans every page. Neither override changes the selection. Counts exclude unreadable folders. With no selection, the buttons show the total and target all files. Selecting only a folder failure disables the default action. Cancel scan remains available during discovery and probing. The returned enqueue summary appears in Notices as an [add summary](QUEUE.md#add-summaries) with added counts and every exclusion reason; rejected and uncertain commits remain visible beside the action. Added jobs run when the user starts Queue, and subsequent stream updates expose completed search predictions in Analysis.

Selection uses stable row identities through streamed updates, filtering, and navigation. A replacement generation clears the table selection, and results from a superseded generation cannot update its feedback. Connected Analysis keeps the last page available for inspection during reconnect, with file commands disabled. A fresh response for the same server generation and page preserves selection and focus. A different generation or page clears selection. Cancelled and failed generations remain inspectable and require a new folder choice for further work.

**Saved** shows input size minus output size. Negative values indicate growth. Predicted rows use the search result and converted rows use measured sizes. The local summary covers all files with current predictions, even when a filter hides some of them.

The table renders a bounded window. Ctrl+F focuses the filter. The local Sort menu and column headers control the same ordering. Connected pages follow server order. Missing values sort last. A resizable inspector shows paths, lossy-path warnings, failure reasons, and prediction details. For a stale search, the inspector explains that the earlier result cannot be reused and points to Analyze when it can produce a current prediction. Display paths never enter queue commands. See the [large-folder table verdict](design/ui-verdicts.md) for interaction and accessibility evidence.

Discovery reads scan extensions directly from committed engine Settings through the state writer when the request starts. That filter stays fixed for the generation; a subsequent discovery reads the latest committed filter. Neither the shell's event read model nor the frontend supplies discovery settings.

## Stage results

The engine reports what it observed. The [core reducer](../crates/crfty-core/src/reducer.rs) checks the generation and stage, then publishes the resulting rows and activity. The [generation contract](adr/016-scope-analysis-work-to-ephemeral-generations.md#decision-outcome) also applies to late results after cancellation or a new folder choice.

| Sender | Facts sent to core | Result |
| --- | --- | --- |
| Folder picker or server request | Root display text | Core allocates the generation and starts discovery. |
| Discovery worker | New row IDs, parent IDs, file or folder kind, display names and display paths | Folders start without a failure. Files start in `Discovered`. |
| Directory reader | Existing folder ID and typed failure | Only that folder’s failure changes. Its children and siblings remain available. |
| Basic Scan worker | Existing file ID and an identity check, stable observation or typed failure | Core decides whether to reuse facts, request a probe, refresh the row or record a failure. |
| Stage completion | Discovery or Basic Scan finished | The generation becomes `Discovered` or `Ready`, respectively. An empty all-files scan also finishes. |
| Stage failure or cancellation | The failing stage and its diagnostic, or a cancellation request | The generation ends as `Failed` or `Cancelled`. Published rows remain visible. |

## Background analysis

In **Settings → Files & output**, enable **Limit CPUs and run at low priority** under **Analyze jobs**. Choose a logical CPU limit and save. In a connected window, use **Settings** to set the limit on the server. This option starts off. Enabling it selects one logical CPU until you change the value.

The host applies the limit to fresh quality searches for queued **Analyze** jobs, including retries. Concurrent background searches share the same set of CPUs. If the host has fewer CPUs available, the searches can use only those available. Each job keeps the setting it had when the engine prepared it. A lower limit takes full effect when earlier jobs finish. Basic Scan, tool verification, cached results and **Convert** jobs keep their usual behaviour.

A background search can still supply a quality setting and predicted size. Its timing reflects the CPU restriction, so the foreground encode time shows a dash. A running encode can still show its own live estimate. See [process scheduling](PROCESS_CONTAINMENT.md#background-searches) for platform limits.

## Basic scan

`begin_analysis_basic_scan(generation, selection)` changes a `Discovered` or `Ready` generation to `BasicScanning`. The engine rejects an empty selection, unknown IDs and folder IDs before starting. Selected scans probe each distinct selected file row once at most. Unselected rows retain their previous state, so `Ready` can include unscanned files. The engine snapshots the current ffprobe executable and runs a fixed native-thread pool:

* worker count is `available_parallelism`, clamped to four through eight and then to the number of files;
* workers take one file at a time from a shared iterator over the selected tasks;
* each ffprobe has a 30-second deadline, a 1 MiB JSON head, and a 4 KiB diagnostic tail;
* cancellation drops unscheduled jobs, signals every running process group or Windows job, drains both pipes, and joins every worker before the generation runtime moves on;
* one file's failure becomes typed row state and does not fail its siblings.

Every worker first submits current path hash, destructive identity, and timestamp reliability to the core reducer. Core owns the freshness decision. A reliable exact cache hit publishes the cached media facts without another durable write. Unknown, coarse, recent, touched, replaced, or unbound files go through supervised ffprobe and cancellable content sampling. Identity is checked before probing, after probing, and after sampling; a change at either boundary publishes no observation.

The reducer records `MediaObserved` when the binding or metadata changes, then publishes the row update. Translated History records never affect this decision.

Replace-mode recognition follows ADR-017. With a reliable timestamp, an exact settled destructive identity is recognized before the stale source-path binding and needs no ffprobe. Unknown/coarse/recent timestamps reobserve and recognize the output only after stable probable-content comparison.

## Row contract

A file row is one of four scan states: `Discovered` (no observation yet), `Scanned` (a stable observation with its content key and media facts), `SettledOutput` (the file is the settled output of a conversion, keyed by both the source and output content), or `Failed` (a typed scan failure). A `Scanned` or `SettledOutput` row also carries an `AnalysisRowStatus`, the reducer's answer to what a claim on that file would do now.

The status has four fields.

* `applicable`: the tier a claim would reuse. `Scanned` carries a reuse standing (`Unanalyzed`, `Inapplicable` when searches exist under other profiles or targets, or `ToolchainUnverified` while the located tools have not been probed). `Analyzed` carries the ab-av1 prediction of the search a claim would reuse. `Converted` carries the measured summary of the verdict that decided the content.
* `historical`: the highest tier reached through native searches and verdicts. It is never below `applicable`.
* `analyze` and `convert`: what a claim for each operation would do before any filesystem check: `Eligible`, `Remux`, or `Skip` with the same typed reason a claim reports.

The reducer projects status from current facts. It uses the same `compose_execution`, `decide_job`, and reusable analysis selection as a claim. Eligibility reads the metric and fallback floor from the configured execution even while the tools are unverified. A settled output row reports the source content's conversion together with the output file's own eligibility.

A fresh probe of a shared or unrecognized encoder can leave a row historically `Analyzed` with no applicable prediction. A successful search on that content [prunes expired probe entries](adr/007-pin-decode-mode-in-analysis-identity.md#probe-lifetime). Completed runs retain their measurements.

A stable observation updates the path binding and cached metadata. Each row uses its own observed metadata, even if another row has the same content key. A Basic Scan result therefore updates just the named row, after any durable write. Observations made while preparing a queue job leave the scan rows intact.

A recorded analysis or finished job can change shared facts. Core then checks every row observing that content, including both keys of a settled output. A tool change, base execution change or hardware decode setting change affects every row. Core publishes changed statuses once each in discovery order, in batches of at most 128 rows. Only discovery introduces row IDs. Cancelled and failed generations retain their last published state.

The desktop folds Analysis updates with `crfty_core::fold_analysis`. The native table uses the generation and row identities to keep selection tied to discovered files.

### Basic scan reducer cost

Run `cargo test --release --locked -p crfty-core --lib basic_scan_cost -- --ignored --nocapture` to time the current reducer. The [fixture](../crates/crfty-core/src/tests/analysis_scan/benchmark.rs) includes two overlapping roots, a repeated path, a distinct copy and a settled output. The cold pass populates discovered files. The next two passes repeat the same observations and use reliable cache hits. The last two passes change metadata for the first 500 files and then for every file.

The table shows total milliseconds inside the reducer for one release run per strategy on a shared four-vCPU Linux VM (Ryzen 5 5600X, Rust 1.100.1). The timer excludes command construction, probing, disk writes and display. Scheduling noise affects individual measurements. Full traversal checks the generation after each durable observation. The batch experiment collects changed keys and checks the generation once per 128 commands, including the last partial batch. Direct lookup uses the existing row ID map.

| Files | Strategy | Cold | Unchanged | Cache hits | 500 changes | All changed |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1,000 | Full traversal | 27.39 | 1.25 | 1.26 | 10.86 | 26.02 |
| 1,000 | Batch | 3.73 | 1.25 | 1.41 | 1.33 | 10.26 |
| 1,000 | Direct | 2.64 | 1.24 | 1.52 | 0.72 | 1.50 |
| 10,000 | Full traversal | 2,069 | 30.24 | 26.52 | 176.18 | 2,754 |
| 10,000 | Batch | 124.87 | 36.58 | 43.98 | 28.40 | 305.20 |
| 10,000 | Direct | 30.99 | 14.89 | 15.89 | 0.95 | 18.98 |
| 50,000 | Full traversal | 136,327 | 89.38 | 81.71 | 1,540.71 | 143,651 |
| 50,000 | Batch | 2,487 | 162.81 | 178.37 | 71.75 | 5,378 |
| 50,000 | Direct | 154.72 | 73.36 | 76.89 | 1.28 | 91.87 |

For 500 changes among 50,000 files, the 99th percentile writer time per command was 7.82 ms for traversal and 4.04 µs for direct lookup. Direct lookup adds no persistent memory and needs no batch buffer. It also avoids waiting for a batch to fill. Recorded analyses and finished jobs still walk the generation. The benchmark holds the number of settled output transactions at one, so it does not measure growth in that separate lookup.

## Queue actions

`analysis_enqueue` accepts an `AnalysisQueueRequest` with the current generation, `Analyze` or `Convert`, and either `AllFiles` or selected row IDs. The engine resolves native paths from that generation's registry. The reducer captures the published rows when it handles the command; it adds no files discovered later. The action performs no traversal, probe, or content sampling. Display paths never become operational paths.

Requests follow ascending row ID order, which preserves discovery order. Repeated selections, repeated native paths, and matching observed content keys count as duplicate identities; the first row wins. Bulk actions include files only. A selected folder is counted as a folder exclusion rather than expanding it. Discovered files may enqueue before Basic Scan finishes. They carry no enqueue facts, so claim-time inspection applies any decided verdict and reports a skipped row. Failed scans and failed refreshes count as scan failures. Unknown rows, stale generations, cancelled or failed generations, and a separate-folder mode without a folder reject the whole action.

The chosen operation reads its current `analyze` or `convert` eligibility. A policy skip keeps its typed `PolicySkipReason`. Historical levels, estimates, and cached-search presence do not filter otherwise eligible files. The shared `AddToQueue` rules still prevent a second pending item at the same path and skip paths that cannot round-trip through the JSON journal as `PathNotPersistable`. The command returns an `AnalysisQueueSummary` with the number added and exclusion counts by reason. It emits no queue-add stream summary. A journal failure returns `durability_unknown`, because the adds may have persisted.

Output targets come from the reducer's committed Settings at enqueue, with the native source root retained for separate-folder output. Every accepted add gets a reducer-allocated queue ID. The journal retains the highest allocated ID after removal and compaction, so concurrent actions and restarts cannot reuse an ID. Excluded files consume no IDs, and an exhausted ID range rejects the entire batch. Claim-time source inspection remains authoritative.

## Failure and privacy contract

File failures distinguish missing/unavailable input, timeout, tool rejection, invalid or truncated JSON, process-supervision failure, change after probe, and change during sampling. ffprobe diagnostics are bounded before they enter core and the probed path is replaced with `<input>` and its file name with `<media>` (ADR-014). Starting a new generation or cancelling the current one remains the primary cleanup action; the reducer's generation check is the final correctness gate for any late result.

## Implementation references

The design deliberately follows established bounded-work patterns:

* [Git's racy-stat documentation](https://git-scm.com/docs/racy-git) explains why matching size and timestamp cannot be trusted on coarse or recently written files and why ambiguous metadata falls back to content work.
* [Syncthing's scanner block queue](https://github.com/syncthing/syncthing/blob/5fa3d9f418c8bc2413d063970d501483939d325e/lib/scanner/blockqueue.go) uses fixed hashing workers, cancellation, and file checks around hashing; CRFty applies the same shape to probe plus sampled identity.
* Rust’s [`available_parallelism`](https://doc.rust-lang.org/std/thread/fn.available_parallelism.html) supplies the host parallelism hint.
* [The Rust Book's thread-pool chapter](https://doc.rust-lang.org/stable/book/ch21-02-multithreaded.html) demonstrates fixed workers consuming shared queued jobs and joining them at shutdown.
* [ffprobe's JSON output documentation](https://ffmpeg.org/ffprobe.html) defines the machine-readable contract used here; human-oriented output is never parsed as media data.

Avoid unbounded task spawning, detached children or reader threads, size-only cache hits, fake metadata for sparse imports, filesystem access in projections, and row updates emitted before their durable observations.
