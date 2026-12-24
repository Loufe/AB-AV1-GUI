# Rewrite plan

Living state of the V3 rewrite. Decisions get an ADR; long-form design goes in `docs/design/`. GitHub issue bodies own active scope and execution order. The [alpha work](https://github.com/Loufe/AB-AV1-GUI/issues?q=is%3Aissue%20is%3Aopen%20label%3Aalpha) identifies the acceptance issue and required deliverables within the `v3.0` milestone.

## Current phase

The branch has the official ab-av1 CLI adapter, job coordinator, SQLite-backed queue and restart recovery, queue commands, and the native desktop interface. Queue, History, Statistics, and Settings have production views over the current model. Analysis has a production flat table connecting streaming discovery, bounded Basic Scan, deterministic selected and bulk queue actions, and applicable search predictions (`docs/ANALYSIS.md`). Queue additions and reservations allocate durable identities, startup releases unprepared work, and prepared interruptions have distinct outcomes. CRFty's own media inspection and capability probes are bounded and cancellable; ab-av1's internal probes stop with the outer CLI process (`docs/AB_AV1_PROBES.md`). Process containment uses the maintained `process-wrap` dependency, with failed-spawn and application-exit contracts (`docs/PROCESS_CONTAINMENT.md`). Search and output use the prepared source baseline. The ledger preserves verified output on source conflict and exposes its location in Queue. Source conflicts can retain unqualified search attempts in History. Compacted snapshots revalidate terminal evidence and derived verdicts.

The delivery target is the runnable alpha defined in [the alpha delivery scope](design/alpha.md). It combines a usable Analysis-to-Queue workflow with durable terminal observations, History browsing, and clean Windows and Linux installation. Native terminal observations commit with operational state, and the desktop browses them through bounded SQLite queries. Clean setup and installed workflow tests take priority. Historical estimation remains V3 work beyond alpha.

## Decided

- Three-crate split (core/engine/desktop) with one state owner: ADR-001, ADR-002
- SQLite persists the operational journal and History together. Quiescent compaction replaces the operational snapshot and covered rows: ADR-004 and ADR-009
- Official ab-av1 CLI for quality search with directly supervised FFmpeg encodes; user-supplied ab-av1, FFmpeg, and ffprobe verified by a capability probe: ADR-003, ADR-023
- In-process native Rust desktop, with egui, eframe, and shared domain folds: ADR-006
- History shows bounded SQLite pages. Statistics separate native and imported observations. See `docs/HISTORY.md`.
- One immutable observation per terminal run with file standing derived; History owns eligibility and estimation owns weighting: ADR-024
- V2 History import uses the original record keys for idempotent writes under ADR-025. See `docs/HISTORY_IMPORT.md`.
- The History logical model: immutable observations beside a deletable path row, a writer-assigned recording sequence and revision, atomic terminal recording, and bounded keyset browsing (`docs/HISTORY.md`, Logical model)
- History survives released-version upgrades from 3.0.0; pre-release builds may require a fresh data directory. One database transaction commits operational completion and History, with exact numeric storage and persistent runtime-ID continuity (`docs/design/history-storage.md`)
- [An explicit local reset](adr/027-discard-incompatible-operational-state.md) discards incompatible operational state while preserving History and runtime identity continuity.
- Analysis identity pins decode mode; queue adds filter at enqueue: ADR-007, ADR-013
- Analysis work is scoped to ephemeral generations and its paths stay engine-native: ADR-016, ADR-017
- Path scrubbing happens inside the log sink: ADR-014
- No first-party unsafe Rust: ADR-005; engine-owned data-dir lock: ADR-008
- Durable facts keyed by sampled content identity: ADR-019
- Output promotion owned as a journaled transaction: ADR-020
- Shared job cancellation, completion, and worker ownership: ADR-018 and the [supervision contract](SUPERVISION.md)
- Each media operation owned through the process supervisor, with the official CLI in its own process: ADR-021
- Every V2 statistic survives as a V3 consumer, with richer evidence where collection allows; the consumer matrix and field dispositions are frozen (`docs/design/history-consumer-matrix.md`)
- [History collection budgets](design/history-collection-budgets.md) apply during development. All search collectors together must cost less than 5 percent of the search time on the benchmark corpus. Collection is event-driven, with no periodic resource sampling or independent media or network I/O. Scan and startup collection add no process or file read. History excludes the [extra preset probe](design/history-environment-runtime-research.md#compatibility-oracle-and-storage).
- No [content](design/history-content-evidence-research.md#evidence-selection-and-qualification) or [environment](design/history-environment-runtime-research.md#conclusions) collectors. The app keeps ab-av1's size projection unchanged after a search.
- Durable quality evidence names its metric once per record, VMAF the sole initial variant; the metric joins the analysis identity and aggregates never blend metrics: ADR-022
- Content records retain observation and update times. History keeps per-stream audio metadata. A not-worthwhile verdict retains the smallest predicted output when available (`docs/design/history-consumer-matrix.md`)
- History browsing guardrail: first paint under 100 ms at 50,000 records, a regression tripwire rather than an engine-forcing constraint
- Failed and stopped runs are browsable behind default-off History filters and excluded from Statistics aggregates; deliberately throttled runs carry a provenance flag and never enter unthrottled time cohorts
- Export and the portable bundle ship post-3.0 while import stays in V3; pooled research over contributed bundles is the bundle's long-term consumer (`docs/design/history-bundle.md`)
- Runnable alpha: the workflow and acceptance boundary in `docs/design/alpha.md`; 3.0-complete adds Statistics over first-class observations, the failed and stopped filters, wired scrub, and V2 import
- [Historical estimation](ESTIMATION.md) uses History eligibility, kernel-weighted quantiles and point estimates subject to the evaluation gates in ADR-026. The [offline replay](ESTIMATION_REPLAY.md) compares the native candidate with the median ladder on prepared captures and qualified History observations.

## Open questions

- Which evidence can establish a safe repair of a damaged SQLite generation under the [repair boundary](design/history-storage.md#repair-boundary)?
- Which execution cohorts and video-stream measurements in native History qualify for estimates under the [evaluation protocol](design/estimation.md#evaluation-protocol)?

Issue conventions: AGENTS.md "GitHub issues". Milestone: `v3.0`.
