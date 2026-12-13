# Alpha delivery scope

Status: accepted delivery scope; requirements below define acceptance and do not claim shipped behaviour

## Purpose and boundary

The alpha is an installable Windows and Linux desktop application for exercising the complete analysis and conversion workflow. It covers clean setup, the analysis and conversion workflow, restart recovery, and browsing the resulting History. V2 History import is optional.

GitHub owns work order, blockers, and acceptance evidence. The [alpha issues](https://github.com/Loufe/AB-AV1-GUI/issues?q=is%3Aissue%20is%3Aopen%20label%3Aalpha) track required work within the `v3.0` milestone. An alpha requirement closes only on executable evidence for its shipped behaviour.

## User workflow

A clean installation discovers user-supplied FFmpeg and ffprobe and verifies their capabilities before conversion. Users can select files or a folder, discover content, run Basic Scan, select rows, and enqueue Analyze or Convert. The first Analysis presentation is a flat table showing relative folders. Stable row identity preserves selection through streamed updates; replacing a generation cannot apply an action to stale selections.

Basic Scan shows observed metadata and current applicability. Unsupported pre-analysis estimates are absent. A completed quality search exposes ab-av1's predicted output size and duration for the applicable source and execution profile, labelled as predictions. Historical prediction evidence cannot upgrade a file's level or suppress required work. The historical estimator family and its evaluation contract remain as decided in `estimation.md`; alpha does not require that estimator.

The queue exposes progress, contextual errors, Stop after assigned jobs, and Force Stop. After completion or restart, the user can inspect retained results through History. Basic keyboard access, focus handling, and visible failures belong to these workflows.

## Lifecycle and durable evidence

Every direct media probe and session capability check has a deadline and supports cancellation. The synthetic ab-av1 search has a deadline for the whole invocation. Ordinary searches can run until completion or Force Stop, including during input reads and internal probes. The [probe contract](../AB_AV1_PROBES.md) defines how to verify each case. Cancellation settles owned tasks and contained processes before the engine advances; cleanup failure stays visible. Windows spawn failures leave no child or native handle behind. Required fixes may land through reviewed pinned dependencies without waiting for upstream acceptance or the complete shared supervision implementation.

Output promotion and source protection keep their existing transaction guarantees. Source changes during processing require an explicit output disposition and honest evidence. Assigned run identifiers are never reused. User cancellation, operation failure, and crash interruption have distinct outcomes. Reservation-only crash handling is resolved in the terminal contract before History adopts the identity.

The minimum History contract specifies stable observation identity, retries, terminal outcomes, source and execution facts, metric-tagged predictions and measurements, and optional values. A reportable completion and its observation commit atomically. Discovery, Basic Scan, and queue skips do not create History observations. Failed, stopped, and incomplete work retain sparse evidence even if dedicated browsing filters arrive later.

Storage selection proves these writes, deterministic pages, restart recovery, and a single writer on Windows and Linux. Representative fixtures include missing evidence, repeated work, and source changes. Prediction and measurement pairs survive as separate facts. ADR-004 selects one database transaction for the operational row log and History tables while retaining fold and replay; [History storage](history-storage.md) specifies the remaining proof obligations. Research collectors, future bundle packaging, and the final estimator query strategy do not gate this minimum contract.

Pre-release builds may require a fresh data directory. The [released History upgrade contract](../HISTORY.md#release-upgrades) applies from 3.0.0 onward; alpha restart acceptance does not establish upgrades between pre-release builds.

## Installation and product truthfulness

CI-built alpha artifacts are exercised from an installed location, first with no media tools reachable and then with a user-installed FFmpeg configured through Settings. Tool discovery, the session-start capability probe, execution, restart, and native conversion must pass on both supported platforms, and the install guidance shown for each platform is followed on a clean machine.

Filesystem work and History queries leave the interface responsive. Command failures stay visible in context. The complete notices panel can follow. A privacy control is enabled only when every path-writing feature available in the app enforces its promise. Until then it is disabled and explicitly unavailable. Existing anonymized logs and pathless records retain their protections, and records without readable paths expose no path actions. Pathless History remains pseudonymous, as its [privacy contract](../HISTORY.md#pathless-is-pseudonymous-not-anonymous) explains.

## Completion beyond alpha

V3 retains historical size and time estimation, approved environment and content collectors, Statistics over first-class observations, V2 History import, History scrubbing, background analysis, final Analysis presentation, and supervision consolidation. Alpha work includes focused correctness tests; it does not wait for broad cleanup or the complete later acceptance suites.

Portable export and pooled research remain post-3.0.
