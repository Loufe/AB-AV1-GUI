---
status: accepted
date: 2026-07-20
---

# Pin the actual decode mode in the analysis identity

## Context and problem statement

A CRF search measures VMAF against decoded frames. Hardware decoders (Cuvid, QSV) and software decoding can produce different decoded frames for the same bitstream, so their measurements are not interchangeable. `AnalysisProfile` is the exact-match cache key for durable analyses (`FileRecord.analyses`). Decode availability resolves per machine and file, while the hardware→software retry ladder can make the mode a run uses differ from the mode its spec requested. The identity must therefore decide whether to include decode mode and at what granularity.

## Decision drivers

* A reused analysis must describe measurements the current execution would reproduce
* Decode resolution depends on the machine and file; specs must stay honest about what was requested versus what ran
* The retry ladder records results under a profile the spec did not request
* Hardware decode is parity-mandatory and participates in analysis reuse, a rule settled in prose during design (now in `docs/POLICY.md`); the rewrite needs it pinned as a record

## Considered options

* Keep the actual `DecodeMode` (decoder-granular) in `AnalysisProfile`
* Key by a coarse hardware/software bit only
* Exclude decode mode from the identity and treat measurements as universal

## Decision outcome

Chosen option: **keep the actual `DecodeMode` in `AnalysisProfile`**, because it is the only option under which a cache hit is a claim the current execution can reproduce.

Mechanics, fixed by this record:

* `AnalysisProfile.decode_mode` carries the mode the search actually ran with. `select_analysis` is an exact-profile lookup, so an analysis recorded under `Hardware(H264Cuvid)` is not returned for a software execution, and, being decoder-granular, not for a `Hardware(H264Qsv)` execution either; those re-search. This is the accepted cost of honesty: switching GPUs re-analyzes.
* Requested-versus-actual provenance needs no extra type: the request lives in `ExecutionSettings.decode_preference`, the search's actual mode in `spec.execution.profile.decode_mode` (and, post-ladder, in the recorded result's profile), and encode divergence in the terminal evidence's `encode_decode` field.
* The hardware→software retry ladder records its fallback result under the software-decode variant of the prepared profile. The durable gate for `AnalysisRecorded` (`permitted_profiles(&ExecutionSettings)`) accepts exactly the prepared profile plus that variant, at both live apply and journal replay. The `JobSpec` is never rewritten.

### Tool evidence

The coordinator and contributing workers use one [probe](../../crates/crfty-engine/src/tools/identity.rs). It hashes the selected ab-av1 and FFmpeg executables with BLAKE2b-512. Copies at different locations have the same identity. The ffprobe JSON version check tests its own capability. An independently installed ffprobe cannot identify either binary.

A successful synthetic encode establishes that FFmpeg can run SVT-AV1. A native launcher can forward that request. The probe also requires the SVT wrapper’s `svtav1-params` option key in the executable’s read-only data before accepting bundled linkage. To decide whether the executable digest also covers the encoder, the probe reads native import tables with the `object` crate. Its Executable and Linkable Format (ELF) and Portable Executable (PE) readers share the existing `memchr` dependency. The PE reader includes delayed library imports. Parsing these tables directly avoids running a platform dependency viewer or interpreting human output.

| Evidence after the synthetic encode | Encoder key and reuse |
| --- | --- |
| Linux ELF64 with static linkage or only recognized runtime dependencies | `bundled:blake2b:<FFmpeg digest>` allows matching claims on either site |
| Windows PE64 with only recognized system libraries in the regular and delay import tables | Same bundled key |
| Shared SVT or libavcodec, unrecognized dependency, unsupported format, unreadable import table, or Linux loader preloads or auditing | `probe:<random 128-bit token>` permits reuse only under that probe |
| Cannot hash a selected executable or generate the token | Verification fails before a claim |

A library name alone cannot identify the installed bytes. Even unchanged FFmpeg and ffprobe binaries can load a different SVT library after an upgrade. A new probe therefore gets a fresh token whenever linkage is uncertain. This token conveys scope and makes no claim about the version of the shared library. Workers send the exact same three revision fields as local claims. Registration accepts only canonical lowercase digests and a matching bundled key or a well-formed probe token.

These rules assume trusted native FFmpeg builds with ordinary linkage, stable tools and libraries for the lifetime of a probe, and honest workers. Use the real binaries. Native launchers, custom runtime loading, code injection and in-place tool changes during execution fall outside that contract. The probe cannot attest a running process or identify every system library. Restart the worker or start a new local session after changing tools.

### Probe lifetime

The local probe can serve both local slots until verification changes. A worker can claim again while its lease is live and it has yet to request shutdown, even while busy or between offers. When linkage is uncertain, each new probe gets a fresh token. Exact profile matching prevents it from using an earlier probe’s results, even before the cache releases them.

Reclaim space when a successful search adds a result for the same content. Keep all profiles and targets for the reporting probe, the verified local probe and workers that can claim again. Keep bundled results across probes. A report accepted before lease expiry can reach the writer afterwards. Keeping that result until the next search preserves the historical Analysis level even when no probe can reuse it.

The journal records which other probes with cached results still qualify. Replay can then check subsequent claims without a live worker registry. Pruning touches one content record and leaves run evidence, source holds, output recovery and History intact. The [retention measurements](../design/history-storage.md#probe-retention) show why a sweep at every disconnect or startup is unnecessary.

### Consequences

* Good: Equivalent bundled tools and decoder settings share analyses across execution sites
* Bad: A dynamic or unfamiliar build can require another search even when its installed libraries stayed the same
* Good: The ladder's divergent results stay durable without lying about mode
* Bad: Changing decoder hardware (Cuvid ↔ QSV) invalidates cached analyses and re-searches, even when scores would likely match
