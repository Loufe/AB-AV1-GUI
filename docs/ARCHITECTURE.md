# CRFty architecture

CRFty is a desktop application for quality-targeted AV1 conversion: it searches for the lowest CRF that still meets a VMAF target, then encodes at that CRF. V3 is a Rust rewrite of the Python application on `main`, with a native egui frontend.

This file is an index and stays one. Each subsystem's behaviour is contracted in its own document, each cross-module decision in an ADR, and nothing is specified in two places.

## Guiding principle

The Python application held its invariants together with documentation and discipline: rule files, thread-safety comment blocks, and review habits. V3 relocates each of those invariants into a mechanism that enforces it: the type system, a module boundary, the crate graph, the storage format, and lints. The reducer is the largest single instance, turning single-threaded ownership, mutation-implies-notification, and the queue-edit-during-a-run edge cases into the literal shape of the program. The goal is a system whose rules are self-enforcing, so that documentation describes the system rather than holding it together.

## Workspace

- `crfty-core`: pure domain. State, reducer, fold, policy, projections, and the journal codec, with no filesystem, process, clock, or async runtime.
- `crfty-engine`: external processes and filesystem I/O. Driver, ab-av1 adapter, scanning, output settlement, media tool discovery and verification, logging. The [read model](design/event-stream.md) applies engine events for all three consumers. No GUI dependencies.
- `crfty-network`: authenticated HTTP between a controller or worker and the coordinator. Wire types, the Linux host, and the worker client, with no GUI dependencies.
- `crfty-desktop` builds `crfty` for standalone use and remote control with optional contribution.
- `crfty-cli` runs a worker on Linux or Windows. On Linux it also serves the queue, processes pending work once or confirms a worker stop. See [launch modes](design/distributed-execution.md#launch-contract).

Crates split by dependency boundary under ADR-001. The synchronous driver and reducer own mutation under ADR-002. Each crate carries subsystem rules in its AGENTS.md.

## Subsystems

| Subsystem | Specified in |
|---|---|
| Crate boundaries and language discipline | this file; ADR-001 (separate core, engine, and shell), ADR-005 (forbid first-party unsafe Rust) |
| Driver, reducer, and durable state | ADR-002 (centralize mutation in a driver reducer), ADR-004 (persist state in an append-only journal), ADR-009 (compact the operational journal) |
| Eligibility and conversion policy | `docs/POLICY.md`; ADR-007 (pin the actual decode mode in the analysis identity), ADR-013 (filter queue adds at enqueue) |
| Content identity and durable facts | ADR-019 (key durable facts by sampled content identity) |
| Analysis pipeline | `docs/ANALYSIS.md`; ADR-016 (scope analysis work to ephemeral generations), ADR-017 (keep analysis paths engine-native) |
| Queue and job coordination | [Queue contract](QUEUE.md); ADR-002 (centralize mutation in a driver reducer), ADR-013 (filter queue adds at enqueue) |
| Job lifecycle, cancellation, and output settlement | [App lifecycle](design/lifecycle.md); [Supervision contract](SUPERVISION.md); ADR-018 (unify job cancellation and completion), ADR-020 (own output promotion as a journaled transaction) |
| ab-av1 adapter | ADR-003 (official CLI JSON search and direct FFmpeg encoding); ADR-021 (owned media processes) |
| Remote control and distributed execution | [Remote guide](REMOTE.md); [distributed execution](design/distributed-execution.md) |
| Desktop commands and events | [Desktop commands and events](design/event-stream.md); ADR-006 (use a native desktop frontend) |
| History and statistics | `docs/HISTORY.md`; `docs/design/history-storage.md`; ADR-004 (persist state in an append-only journal) |
| V2 history import | `docs/HISTORY_IMPORT.md`; ADR-025 (import history as keyed translated observations) |
| Media tools | this file; ADR-023 (require a user-supplied FFmpeg toolchain) |
| Privacy and logging | ADR-014 (scrub paths inside the log sink) |
| Single-instance ownership | ADR-008 (take an engine-owned data-directory lock) |
| Testing strategy and gates | `docs/TESTING.md` |
| Delivery sequence | `docs/PLAN.md` |
| Working research and design notes | `docs/design/` |

The engine commits the operational row log and terminal observations together in SQLite (ADR-004). The desktop and server read History and Statistics from SQLite on workers. A Statistics request sees native runs, prepared skips and imported evidence in one read transaction. [History](HISTORY.md) defines the observations and query contracts. [History storage](design/history-storage.md) describes the database and recovery behaviour.

## Media tools

CRFty uses user-supplied ab-av1, FFmpeg, and ffprobe (ADR-023). The engine discovers each tool with a fixed precedence: the `CRFTY_AB_AV1`, `CRFTY_FFMPEG`, or `CRFTY_FFPROBE` environment override, then the path configured in Settings, then a search of `PATH`. An explicit tier that does not name a file fails closed and reports the tool missing rather than falling through. Discovery spawns nothing and runs at engine start, on request, and whenever the configured paths change; its result is ephemeral `ToolAvailability` on the event stream.

Located tools are only pending. Each session start runs a bounded, cancellable capability probe before the first claim: ffprobe's JSON version document, a one-second synthetic `libsvtav1` encode, and a `libvmaf` comparison of two synthetic inputs, each judged by exit status. The probe then queries FFmpeg for every hardware decoder CRFty can name. The verified revisions and the available decoders are the tool facts the reducer composes into every claim's execution (`compose_execution`). A changed toolchain therefore invalidates analysis reuse (ADR-007), and hardware decode is selected from probe evidence rather than by a lazy engine lookup. A failed probe ends the session with a typed reason and no reserved item; missing tools reject session and Basic Scan starts while the queue, history, statistics, and settings stay usable. The Settings view shows tool locations, verification failures, and installation guidance.

## Release boundary

V3 targets packaged Windows and Linux desktop use. Settings shows the installed version and opens the GitHub releases page in the system browser. The following stay outside this release:

- automatic installation updates,
- portable mode,
- tray behaviour and native notifications,
- pause as a first-class state, and the resource automation behind it (user, low-disk, and low-battery triggers), since Stop covers the need,
- stall watchdogs,
- full-file duplicate confirmation,
- per-scene encoding.
