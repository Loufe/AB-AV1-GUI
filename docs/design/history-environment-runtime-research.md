# V3 History: environment, execution, and runtime collection research

Status: living research note; not an accepted design or implementation specification

## Purpose and boundary

This note synthesizes an investigation into which platform, execution, and runtime facts might make History and estimation more truthful, which operating-system sources can provide them, and what the available evidence establishes about their semantics and suitability.

The [History contract](../HISTORY.md) owns the observation model, and this note does not select physical tables or authorize a production collector. ADR-023 requires user-supplied media tools, so the application has no managed FFmpeg artifact whose upstream retention it must guarantee. The [containment contract](../PROCESS_CONTAINMENT.md) owns Windows failed-spawn cleanup and application-exit behaviour.

The labels below mean:

- **candidate required**: structurally necessary to interpret an observation; still subject to the estimation consumers and the evidence-quality contract.
- **candidate best effort**: source and read cost qualify for further evaluation. Typed absence is normal.
- **experimental**: retain only if fixtures and held-out evaluation prove value.
- **reject for initial production**: poor portability, attribution, privacy, or cost outweighs demonstrated value.

## Conclusions

History collects no environment or runtime facts beyond those it already records. No consumer needs them, and the [held-out study](estimation.md#size-prediction) that would have shown their value was dropped. The Linux and Windows accounting candidates also need changes in upstream libraries. The findings below remain for a future proposal with a named consumer.

1. Execution identity is a more immediate estimator gap than exotic hardware telemetry. The [offline evaluator](../ESTIMATION_REPLAY.md) separates targets, profiles, executor groups and tool groups before applying the codec and resolution ladder. A claimed job alone cannot establish the effective settings or tool builds. Mixing materially different settings and tool behaviour should be measured before adding temperature, clock, or device inventory.
2. Runtime evidence must bind to the actual process attempt. A phase total is not enough: both search and encode can retry from hardware decode to software decode, and the current `RunTracker` intentionally merges re-entry into the same phase. Attaching CPU, memory, or I/O to `PhaseSpan` would therefore misattribute failed work to the successful attempt.
3. Keep both attempt cost and end-to-end user-wait cost. A clean successful attempt is useful for throughput modeling; the full run envelope, including retries and cleanup, is the truthful observation for queue-time prediction.
4. Preserve requested and independently verified effective execution settings. All tested SVT-AV1 revisions mapped presets 12 and 13 to effective preset 11. SVT's public API has no effective configuration getter through FFmpeg. Exclude runs with unverified settings from setting-sensitive comparisons. The [separate preset probe](#compatibility-oracle-and-storage) failed the cost and evidence requirements for initial History collection.
5. Keep human-readable FFmpeg/SVT output as a synthetic test oracle. The official ab-av1 JSON and FFmpeg progress protocols remain the application contracts. `-benchmark` is a useful fixture oracle, but its timing excludes FFmpeg startup/teardown, startup failures can emit memory without timing, V3 hard-kill cancellation emits nothing, and its memory meaning differs by platform.
6. Reliable attempt resource counters belong at the process wait/reap or Job boundary, with explicit scope. Linux terminal `wait4` matched the FFmpeg leader's maximum RSS exactly in ten trials while covering more of that process lifecycle, but it is not a process-group aggregate. Windows Job accounting covers the contained tree, which matters when PATH launchers add a shim before FFmpeg. PID polling can miss short attempts and risks reuse. `sysinfo` remains a controlled oracle, not the preferred durable source.
7. Similar names do not imply comparable measurements. Windows Job Object I/O counts all I/O operations; Linux `/proc/<pid>/io` distinguishes characters passed through I/O calls from storage-layer bytes. Windows peak job memory and Linux maximum resident set have different semantics. Preserve the source-specific meaning rather than forcing both into a misleading portable field.
8. PSI and whole-system load do not isolate external contention. A highly parallel encoder creates CPU pressure itself. Store source counters, if selected, and version any derived contention signal; do not label PSI as "background load."
9. No environment fingerprint should be generated. A pathless export is pseudonymous, not guaranteed anonymous, and combinations of ordinary technical facts may still be distinctive. Persist only allowlisted values, disclose linkability, and never serialize raw collector objects.
10. Power, temperature, frequency, and accelerator utilization remain experimental or rejected for initial production. They are vendor-specific and platform-specific, frequently system-wide rather than job-attributable, and introduce native APIs or device identifiers without demonstrated predictive value.

## What V3 already knows

The rewrite already records more execution identity than the estimator uses:

- `ExecutionSettings`: requested VMAF target, fallback floor/step, overwrite rule, and requested decoder preference.
- `AnalysisProfile`: preset, maximum encoded percent, sample count and duration, thorough mode, actual analysis decoder, ab-av1 and FFmpeg executable digests, and encoder reuse key.
- `EncodeCompletion::LiveEncode` records the settled input and output byte sizes and the decoder that completed the encode.
- `ConversionRun`: immutable job specification, analysis, outcome, wall-clock timestamps, and monotonic phase spans.

[Analysis identity](../adr/007-pin-decode-mode-in-analysis-identity.md#tool-evidence) records the selected executable digests and whether the probe could establish bundled SVT-AV1 linkage. An uncertain encoder gets a probe token. A claim alone cannot identify the shared library loaded at execution time. Runtime studies still need independent execution evidence.

The test-only `EstimationModel` reduces eligible history to phase-time per second of video and groups it by codec and resolution bucket. It does not distinguish preset, tool revision, decoder mode, fallback work, available CPU, or resource limits. The offline evaluator uses the same ladder within each verified cohort.

Two existing fallback paths make attempt identity necessary:

- A non-quality hardware search failure restarts the full VMAF ladder in software. The analysis omits the hardware ladder's attempts, and the run's [search trials](../HISTORY.md#search-trials) keep them.
- A hardware encode failure recreates staging and retries once in software; terminal completion evidence records only the successful decoder.

`RunTracker` correctly preserves total user-wait time by merging repeated Analyzing or Encoding entries. Its phase spans cannot also serve as an attempt ledger.

## Evidence layers and availability

The evidence separates into three storage-independent layers.

### Execution identity

Facts fixed before work begins and therefore eligible for cohort selection at claim time:

- application revision and collector contract version;
- platform family and architecture;
- verified tool and effective-setting evidence when the artifact and launch scope can be proved;
- actual analysis decoder once resolved;
- any explicitly observed resource cap or available-parallelism estimate selected through evaluation.

These facts may be used to select historical peers for the current estimate.

### Attempt evidence

One record per real search, encode, or remux process attempt:

- attempt ordinal and kind;
- requested and actual decoder/accelerator role;
- effective settings and tool identity;
- terminal outcome;
- monotonic wall duration;
- source-scoped process/job CPU, memory, I/O, fault, or context-switch counters;
- collector observation or typed absence.

Attempt evidence must survive failed and fallback attempts even when their quality result is not reusable. Immutable History retains only typed failure kinds; operational prose diagnostics remain outside those facts. Raw command lines and environment variables are never attempt evidence.

### Run envelope

The complete claimed-job experience:

- current phase spans and total monotonic duration;
- all attempts, including failed fallback work;
- claim-time and terminal system snapshots when selected;
- cleanup, output settlement, and final outcome.

The envelope is the candidate input for predicting how long the user waits. Attempt evidence is the candidate input for process throughput and quality eligibility. Both are legitimate; substituting one for the other is not.

### Stage leakage rule

A fact may train or adjust a prediction only if the same fact is available at the prediction stage in production:

- Basic Scan cannot use terminal CPU, peak memory, I/O, or end-of-run PSI from the file being estimated.
- Claim-time load can be evaluated for claim-time queue estimates or live ETA.
- Terminal counters can filter, weight, or explain historical samples without becoming same-run Basic Scan features.
- Analysis results and sample evidence may improve Convert estimates only after analysis has actually completed.

## Candidate classification

The table records eligibility for further work. Source qualifiers include the collector revision and the lifecycle boundary. A measured value represents only the source and scope named in its row. Unsupported, unavailable, permission denied, and unverified are distinct from a numeric zero. Experimental candidates remain outside initial collection until a named consumer passes evaluation.

| Candidate | Disposition | Source, scope, unit and quality | Absence or exclusion |
| --- | --- | --- | --- |
| Requested settings | Required | Typed job specification, authoritative per prepared job and attempt. Preset ordinal, sample count and milliseconds, encoded share in basis points, quality metric and ladder in its own units | Missing request evidence disqualifies a setting-sensitive comparison |
| Effective settings | Required for setting-sensitive comparison | Machine-readable executed configuration or artifact-bound compatibility result in its tested domain. Preset ordinal and other typed setting values, with proof revision and attempt scope | Unverified on unfamiliar artifacts, ambiguous results, or unsupported probe domain. Search result remains browsable |
| Application and tool provenance | Required for identity-sensitive comparison and reuse | App release and adapter revision, separate exact local identities for actual execution artifacts, and allowlisted reported tool versions with report provenance. Identity and version are unitless tokens with different strengths | Unknown launch or loaded dependency leaves exact identity unverified. Display version cannot fill that gap |
| Platform family and architecture | Candidate best effort | Coarse OS and supported target architecture enums, from the running worker build | Unsupported values are absent. Raw kernel/build suffixes are excluded |
| Actual decoder and fallback outcome | Required | Supervisor and attempt ledger, typed selected decode backend and role, outcome and ordinal. Build-time support is capability evidence | A failed or unavailable decoder report leaves the appropriate actual-use fact absent |
| Attempt and run wall time | Required | Monotonic duration in milliseconds for an individual attempt and the claimed-job envelope separately. Measured on the executing worker | Recovered wall-clock chronology cannot fill missing monotonic duration |
| Terminal FFmpeg benchmark and SVT startup text | Rejected for initial collection, retained as fixture oracles | Encoder/transcode scope and reported semantics. Timing in seconds and platform-specific process memory. Effective preset is a reported ordinal | Startup failures can produce partial output, hard kill can produce none, and human log formats can change independently of behaviour |
| Available parallelism | Candidate best effort | Rust standard library's approximate recommended thread count at preparation, scoped to the calling worker and subject to affinity/limit visibility | Errors or unavailable scope yield absence. The count cannot establish unconstrained operation |
| CPU, affinity and memory limits | Candidate best effort | Visible Linux cgroup v2 ancestor bounds in quota/period microseconds and bytes. Effective affinity width in logical processors. Owned Windows Job CPU rate in hundredths of a percent and explicit affinity width. Scope and completeness travel with each observation | Record visible constraints even if ancestry is incomplete. A missing or unlimited visible value leaves wider effective capacity unknown |
| Process user/kernel CPU | Candidate best effort | Linux terminal `wait4`, user and system microseconds for leader plus waited usage. Windows settled Job accounting in 100 ns units for the contained tree, with API clock granularity | No terminal snapshot or unsettled membership means absence. Compare cohorts only within compatible scopes |
| Peak memory | Candidate best effort | Linux `ru_maxrss` in KiB, largest participating resident process. Windows API peak process and peak Job commit bytes as separate observed counters | Unsupported or missing is absent. Joint and individual peaks use separate fields |
| I/O | Experimental on Linux and Windows. Reject exited Linux `/proc` byte I/O | Linux `wait4` input and output block operations, kernel/filesystem dependent. Windows all-I/O transfer bytes and operation counts, scoped to the Job | Linux zombie lookup is permission gated. A zero block-operation count can coexist with successful reads and writes |
| Faults and context switches | Experimental | Linux `rusage` minor/major fault and voluntary/involuntary switch counts for waited usage. Windows basic Job page-fault count for the Job | Unsupported fields remain absent. A source without a corresponding counter supplies no substitute |
| Claim-time system CPU/memory | Experimental | Linux `/proc/stat` scheduling-time counters and `/proc/meminfo` available memory. Narrow Windows system APIs. Units and sampling interval are source specific. The scope is shared | Coarse system availability is unknown where scope or interval is unavailable |
| PSI | Experimental, Linux only | Kernel `some` and `full` stall totals or deltas in microseconds within system or cgroup scope. Source is shared and time bounded | Missing input, counter reset, or unresolved scope produces absence. Self-contention and other work can both contribute |
| Derived external-busy estimate | Experimental | Versioned estimate of a share of compatible CPU capacity from same-window system and job counters | Unknown when any input scope, capacity, or interval is incompatible |
| CPU topology/SIMD class, virtualization class and accelerator capability | Experimental | Coarse flags or enums scoped to the executing process or OS. Capability and detection have approximate quality | Incomplete detection yields unknown. Model, serial, and detailed inventory are excluded |
| Temperature, frequency, power and throttling sensors | Rejected for initial collection | Vendor- or platform-dependent device, package or system units. Attempt attribution is unproved | Omit the collector. Deliberate application throttling remains a separate typed fact |
| Raw hardware, host, mount and process identity | Prohibited | Outside the evidence types. Includes device IDs, host and user, private paths, PIDs, command lines, environment values, and cgroup membership | Exclude structurally from portable output. Omit raw fallback fields |

"Required" does not mean every platform call must succeed. It means the logical fact or its explicit absence is necessary to interpret the observation.

## Evidence representation constraints

The evidence-quality contract owns the final evidence types, not this note. Missing values must remain explicit rather than becoming zero, free-form operating-system errors must remain outside the portable core, and operational diagnostics must be bounded and privacy-scrubbed. Units and names must preserve source semantics; for example, Linux `max_resident_kib` and Windows `job_peak_memory_bytes` must not be collapsed into a generic peak-memory field, nor should storage-layer bytes and all-I/O transfer bytes share one name.

## FFmpeg, SVT, and supervisor collection boundary

FFmpeg and SVT are the direct sources for facts about the media pipeline and encoder-effective behaviour. They are not the most complete source for attempt lifecycle resource usage.

| Fact | Preferred source | Contract treatment |
| --- | --- | --- |
| Requested encoder/search settings | V3's typed request and official ab-av1 CLI adapter arguments | Authoritative intent; do not reconstruct by parsing logs |
| Encoder-effective settings | Structured execution report or verified manifest for the actual encoder and configuration | Keep the requested value. Leave the effective value absent without independent proof. |
| Current tool provenance and capability | Executable digests, linkage inspection and synthetic capability checks | The probe scopes reuse. It cannot identify a shared encoder build. |
| Independently reported runtime identity | Candidate allowlisted `ffmpeg -version` fields plus SVT startup version when emitted | Separately sourced revision evidence with typed absence; never retain the complete banner/build configuration or equate a version string with exact artifact identity |
| Encode/search progress | Existing typed ab-av1 adapter updates; FFmpeg `-progress` for direct FFmpeg operations such as remux | Operational machine-readable source; retain durable fields only for a named History consumer |
| Process/job CPU and memory | Linux terminal `wait4` for the FFmpeg leader/waited lineage; Windows Job accounting for the contained tree | Preferred source-qualified attempt evidence because it survives leader hard kill and avoids a human benchmark parser; never imply equal scope |
| FFmpeg self benchmark | Synthetic validation oracle | Do not persist initially; it is partial/absent on important outcomes and its timing scope differs from terminal accounting |
| Exit cause, cancellation escalation, retries, and decoder fallback | V3 supervisor/attempt ledger | Authoritative; FFmpeg cannot see the enclosing orchestration |
| Resource caps and system contention | Narrow OS collector only if a consumer justifies it | Not replaceable by an FFmpeg query |

FFmpeg documents [`-progress`](https://ffmpeg.org/ffmpeg.html) as periodic machine-readable `key=value` sequences ending in `progress=continue` or `progress=end`. V3's remux path already uses this interface. Search and encode already receive typed progress from the official ab-av1 CLI adapter, so History should not introduce a second competing progress parser.

FFmpeg's [`-benchmark`](https://ffmpeg.org/ffmpeg.html) prints transcode real, system, and user time plus maximum memory. [Current FFmpeg source](https://ffmpeg.org/doxygen/trunk/ffmpeg_8c_source.html) starts the timing baseline after option parsing and input/output initialization, uses `getrusage(RUSAGE_SELF)` and `ru_maxrss` on Linux, and uses `GetProcessTimes` plus `PROCESS_MEMORY_COUNTERS.PeakPagefileUsage` on Windows. The memory value is process-lifetime cumulative, but the time values omit startup and teardown. Linux maximum resident set and Windows peak pagefile usage must never share one portable field.

### FFmpeg/SVT lifecycle fixture

All workloads were synthetic lavfi inputs with null outputs. No media path, process ID, command line, host/user name, or device identity was retained. The temporary scripts, archive, and extracted binary were removed after the fixture.

The Windows fixture used FFmpeg 8.1.2. Five successful trials emitted two lines: real/user/system time followed by `maxrss`. Two failures during input initialization or encoder selection emitted only `maxrss`; a parser must therefore support partial terminal evidence rather than one atomic benchmark record.

The Linux fixture used a retained BtbN FFmpeg 8.1 build, with its published SHA-256 verified before extraction. BtbN deletes daily artifacts under its [documented retention policy](https://github.com/BtbN/FFmpeg-Builds#release-retention-policy), which is why CRFty no longer pins or downloads a build and instead verifies whatever FFmpeg the user installed (ADR-023).

On the Linux fixture, normal SVT encodes emitted both benchmark lines. `SIGINT` and `SIGTERM` allowed FFmpeg to emit full benchmark output; `SIGKILL` emitted none. CRFty uses [`process-wrap`](https://github.com/watchexec/process-wrap) to request process-group `SIGKILL` on Unix and `TerminateJobObject` on Windows before waiting for settlement. Therefore stopped/cancelled V3 attempts cannot rely on FFmpeg benchmark evidence.

Across five one-frame and five thirty-frame Linux SVT trials, FFmpeg `maxrss` exactly matched the parent-observed terminal maximum RSS in every trial (91,800-92,680 KiB and 147,620-150,456 KiB respectively). Parent-observed CPU and wall time were slightly larger because terminal accounting included the lifecycle outside FFmpeg's transcode baseline. The self benchmark adds no Linux peak-memory fact and provides a narrower time scope than `wait4`.

The Windows `ffmpeg` command was a Chocolatey launcher shim, confirmed through non-identifying executable metadata. Sampling that leader handle measured the shim rather than the descendant encoder, while FFmpeg's self-report came from the descendant. This is a concrete reason to use the already-owned Job tree rather than leader-PID polling; command launchers are not merely theoretical.

The representative BtbN build contained SVT-AV1 `v4.1.0-279-gd3c4cb394`. One-frame trials across V3's accepted preset range 0-13 showed requested presets 0-11 preserved, requested 12 mapped to effective 11, and requested 13 mapped to effective 11. The existing `MAX_ENCODING_PRESET = 13` and `AnalysisProfile.preset` therefore describe requested intent, not necessarily actual encoder configuration. An estimator cannot treat requested 11, 12 and 13 as distinct workloads when the active encoder executes all three as 11.

This is revision-sensitive behaviour, not a stable meaning of the preset integer. [SVT-AV1 2.3.0](https://gitlab.com/AOMediaCodec/SVT-AV1/-/releases/v2.3.0) documented M12/M13 mapping to M11 while retaining the accepted API range; [SVT-AV1 3.0.0](https://gitlab.com/AOMediaCodec/SVT-AV1/-/releases/v3.0.0) repositioned presets and declared M10 the maximum unique preset; later releases added faster RTC-only modes. The current public header still enumerates M0-M13, so an accepted range or `ffmpeg -h encoder=libsvtav1` cannot establish that each number selects a distinct workload.

SVT 4.1's [public encoder header](https://gitlab.com/AOMediaCodec/SVT-AV1/-/raw/v4.1.0/Source/API/EbSvtAv1Enc.h) exposes `svt_av1_enc_init_handle`, `svt_av1_enc_set_parameter`, and `svt_av1_enc_parse_parameter`, but no configuration getter; its stream-info API exposes pass statistics rather than normalized configuration. FFmpeg 8.1.2's [libsvtav1 wrapper](https://raw.githubusercontent.com/FFmpeg/FFmpeg/n8.1.2/libavcodec/libsvtav1.c) fills a local configuration, passes it to `svt_av1_enc_set_parameter`, and then initializes the encoder without reading effective values back. SVT 4.x adds a global log callback for direct library consumers, but FFmpeg does not register it and callback output remains diagnostic text rather than a typed normalized-config result. V3 therefore cannot query effective SVT configuration through FFmpeg today.

### Exact-artifact and effective-setting fixture

A disposable probe used one 128×128 lavfi frame at 24 frames/s, null output, and the adapter's 10-bit pixel format, 240-frame key interval, disabled scene detection, and fixed CRF 30. It exercised the selected launch as an executable path. The fixture read a bounded stream of up to 64 KiB, capped retained incomplete lines at 2 KiB, and used a three-second deadline. Over-limit output and deadline expiry settled the process group before returning a typed result. A deliberately stalled launcher and a stream with unbounded synthetic output exercised both limits. The fixture stored only typed reports.

Two Linux installations executed all requested presets from 0 through 13. FFmpeg 8.1.4 carried SVT-AV1 4.3.0-152, while Debian FFmpeg 7.1.6 loaded shared SVT-AV1 2.3.0. Both reported requests 0–11 as themselves and requests 12–13 as effective 11. Both rejected a preset above the range and a nonexistent synthetic source filter. The Debian package lacked libvmaf, so its successful encodes establish SVT behaviour only. They also demonstrate why the separate VMAF capability check still matters. The tiny geometry, the pixel format and the chosen encoder options bound the conclusions. Broader resolution, encoder option, decoder and model equivalence requires separate evidence.

Two controlled changes disproved single-file identity assumptions:

1. The same launcher's bytes selected either installation. FFmpeg and SVT-AV1 reports both changed while the selected ffprobe stayed fixed. A CRFty relay or a package-manager shim requires evidence about its actual target.
2. The same Debian FFmpeg bytes and the same reported versions/preset loaded an alternate SVT shared object. The loader selected the temporary object whose bytes differed by an inert trailing canary. The exact library identity changed without a behavioural change in the probe. File and loader observations stayed fixture-local.

Thirty interleaved one-frame runs per mode used two allowed CPUs in the local guest. For the newer build, observation mode took 91 ms median and 110 ms p95, and the same encode with capability-style logging took 87 ms median and 112 ms p95. For the Debian build, they took 224/311 ms and 216/325 ms respectively. Captured diagnostic volume was about 4.4 KB and 3.6 KB. A first execution from a private executable copy after an advisory cache eviction took 40 ms. The advisory operation gives no host-wide cache guarantee. A BLAKE2b read of the 176 MB executable alone took 203–257 ms over five cached reads and 211 ms in one advisory-eviction trial. Tool process cost and artifact hashing exceed the lifecycle budget.

#### Recommended compatibility boundary

- Behavioural capability means a bounded synthetic command completed the expected operation using the resolved launch route. It is useful for tool availability. Its scope is the invocation and tested arguments.
- Exact compatibility requires the actual executable, the resolved launcher target, the active SVT implementation, and the adapter/configuration that used them. A search key also needs the measurement-affecting VMAF implementation and model and the actual decoder. An embedded encoder can share its containing artifact's trusted identity when embedding is established. A dynamic or shimmed tool requires launch and loaded-dependency evidence. Hashing a path before and after the test can show a difference. Matching hashes leave a replacement race and hidden dependency selection unresolved.
- Admit exact evidence only through a structured executed-tool contract or a verified artifact manifest whose relationship to the launched executable and its dependencies is established at use. A trusted manifest can also carry a tested preset equivalence within a defined configuration range. Keep exact matching evidence local to execution/reuse. Portable History can use allowlisted version components and typed proof status. A custom executable hash can itself be a stable distinguishing value.
- Preserve requested preset and verified effective preset as separate facts. A verified coercion may proceed with its effective value recorded and used for applicable timing cohorts. A verified unsupported configuration blocks preparation for that selection. An indeterminate probe can leave the capability available under the existing execution policy, with effective settings absent. Global canonicalization based on the two tested installations would discard intent and assume every installation behaves the same.
- Apply the existing [ADR-007 reuse rules](../adr/007-pin-decode-mode-in-analysis-identity.md#tool-evidence) to saved analyses. Treat execution settings as unverified for estimation when a reused analysis lacks independent proof. A probe token cannot supply that proof.
- Human startup logs are fixture oracles under the engine's contract. The temporary parser emitted typed detected, coerced, rejected, timed-out, output-limit and unverified results. A production implementation needs structured input or manifest-backed compatibility. An unfamiliar human report yields no new authoritative fact.

The pinned ab-av1 parser is not shaped for benchmark collection. `FfmpegOutStream` reads arbitrary 4 KiB stderr chunks, retains a bounded tail, and attempts one parse against only the latest non-empty line per chunk. FFmpeg emits timing and memory as separate adjacent lines that may coalesce into one chunk, and the stream exposes no terminal resource report. Adding a reliable benchmark path would require terminal parsing, partial-field handling, error attachment, and parser-version fixtures, not just adding `-benchmark` to `enc_args`. That integration cost is unjustified while terminal OS accounting is more complete.

`-benchmark_all` remains rejected: it expands unstable human diagnostic parsing without a named consumer. FFmpeg [`-report`](https://ffmpeg.org/ffmpeg.html) is prohibited because it writes the complete command line and log. Ordinary stderr can also contain media paths and metadata, so any SVT runtime parser must emit only typed allowlisted fields and discard raw lines.

## Platform source review

### Portable Rust and `sysinfo`

[`available_parallelism`](https://doc.rust-lang.org/std/thread/fn.available_parallelism.html) is a cheap, safe estimate of default parallel capacity, not a topology or current-load API. Its own documentation records Windows Job Object and affinity overcounting, Linux affinity/cgroup failure modes, VM overcommit, and the cost of cgroup-v1 mount scans. Persist the value with approximate quality and the collector version, never as "logical CPU count."

[`sysinfo` 0.39](https://docs.rs/sysinfo/latest/sysinfo/struct.ProcessRefreshKind.html) offers safe, targeted CPU, memory, and disk refreshes. Its relevant configuration is `System::new()` with narrow refresh kinds, not `System::new_all()` or all-process enumeration. On Linux, "everything" can traverse every task; on Windows, `Process::disk_usage` represents all I/O rather than Unix storage-layer I/O. CPU percentage also needs retained prior state and a sampling interval, while `accumulated_cpu_time` is a cumulative CPU-millisecond counter.

The evidence supports only these roles for `sysinfo`:

- a candidate safe wrapper for claim-time system CPU/memory facts;
- an oracle for comparing a lower-level attempt collector;
- a fallback only if sampling error and missed short attempts are measured and accepted explicitly.

It must never refresh user, cwd, executable path, command line, environment, network interfaces, motherboard, or product identity for this feature.

### Windows

CRFty owns an outer accounting Job through `win32job` and uses an inner `process-wrap` Job for termination. Windows Jobs include child processes by default and preserve accounting for terminated members. The existing settlement query on the outer Job reports active processes, aggregate user and kernel time, the native `TotalProcesses` counter, faults, and all-process I/O. A safe getter in `win32job` can expose peak Job commit from the extended information while the same Job remains open. The integrated prototype used that getter without accessing process identifiers or raw Job handles. [Basic accounting](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_accounting_information), [I/O accounting](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_and_io_accounting_information), [Extended limits and memory](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_extended_limit_information).

Nested Job limits need separate treatment. Parent limits influence descendants, and CPU-rate quotas are relative through the hierarchy. Querying the child Job created by `process-wrap` may not reveal the full effective outer constraint. `available_parallelism` likewise documents that it may overcount Job-limited capacity. Record "not observable" rather than pretending the child limit is the effective limit.

Whole-system CPU deltas are feasible through [`GetSystemTimes`](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-getsystemtimes), but systems with more than 64 processors require processor-group care. System memory is available through standard memory APIs or a safe wrapper. These facts remain experimental until a same-stage estimator experiment shows value.

### Linux

The terminal CPU source is [`wait4`](https://www.man7.org/linux/man-pages/man2/wait4.2.html) plus [`rusage`](https://man7.org/linux/man-pages/man2/getrusage.2.html). Linux reports user/system CPU, maximum resident set in KiB, faults, block-operation counts, and context switches. Some `rusage` members are unmaintained zeros, and `ru_maxrss` for `RUSAGE_CHILDREN` is the largest child rather than a process-tree peak. The collector must expose only documented maintained fields and identify its scope.

Linux [`getrusage`](https://www.man7.org/linux/man-pages/man2/getrusage.2.html) includes grandchildren and further descendants only when every intervening process waited for its children. `wait4` cannot reap an arbitrary grandchild merely because it shares the leader's process group; an unwaited descendant is reparented when its parent exits. Therefore the honest scope is the FFmpeg leader plus descendant usage that was folded into it by intervening waits, not the contained process group. This still captures SVT's encoder threads because they execute inside FFmpeg, but it cannot promise Windows-Job-equivalent tree accounting.

`process-wrap` calls `waitpid` and discards resource usage. Its Unix loop passes the negative process-group ID and says it waits for the group completely, but `waitpid` can return only the caller's waitable children; V3 is not a child subreaper. A reviewed dependency change could use `wait4` and return a safe source-qualified terminal snapshot, but it must not label that snapshot as group aggregate. This is preferable to polling. A Linux-only experiment used `waitid(..., WNOWAIT)` to leave exited direct children waitable before reading `/proc/<pid>/io` and reaping them. Although the [`waitid` contract](https://man7.org/linux/man-pages/man2/waitpid.2.html) supports leaving the child waitable, the WSL fixture returned `EACCES` for the I/O file on successful, killed, and fast-exiting zombies. Terminal `/proc` I/O is therefore not a current recommendation; native/restricted Linux fixtures may explain portability, but cannot turn this failure into a required collector.

[`/proc/<pid>/io`](https://www.kernel.org/doc/html/latest/filesystems/proc.html) distinguishes characters passed through reads/writes from storage-layer bytes, has filesystem caveats, can account cancelled writes, is permission-gated, and can tear on 32-bit systems. Persist only selected numeric counters. Never read or retain `cmdline`, `environ`, `cwd`, `exe`, UID/GID, or process names.

For limits and pressure, [`cgroup v2`](https://www.kernel.org/doc/html/latest/admin-guide/cgroup-v2.html) provides `cpu.max`, `cpu.stat`, effective cpusets, memory limits/peaks, per-device I/O counters, and pressure files. Limits are hierarchical: a leaf default of `max` does not prove the workload is unconstrained by an ancestor. Resolving the current cgroup may require parsing mount and membership paths. Those paths are collector-internal routing data and must be discarded immediately, never journaled or exported. A shared cgroup's usage is not job usage.

[`PSI`](https://www.kernel.org/doc/html/latest/accounting/psi.html) reports time that tasks are stalled for CPU, memory, or I/O, system-wide or per cgroup. It is a contention signal, not an attribution signal. An encoder that deliberately keeps more work runnable than CPUs can raise CPU pressure itself. Evaluate raw counter deltas as an eligibility/weighting signal before trying a derived "external contention" feature.

Creating a dedicated cgroup per attempt could improve attribution but would add a new containment mechanism, privilege/delegation requirements, cleanup, and interaction with the existing process group. It is not an initial production candidate without a required consumer that simpler sources fail.

### Encoder and accelerator relevance

Exact encoder revision is essential. SVT-AV1's [`2.3.0` changelog](https://gitlab.com/AOMediaCodec/SVT-AV1/-/blob/master/CHANGELOG.md) changed `--lp` from a logical-processor target to a level of parallelism; even `--lp 1` can create multiple threads. A numeric setting without the encoder revision is not a stable execution identity.

FFmpeg's [`-hwaccels` documentation](https://ffmpeg.org/ffmpeg.html) explicitly separates build support from actual runtime availability. Therefore device inventory or advertised support cannot replace the actual decoder recorded on each attempt. The initial useful accelerator facts are the chosen decoder, its role (decode, not AV1 encode), and fallback outcome.

Vendor telemetry such as NVML exposes useful utilization, temperature, clocks, and power, but also serial numbers, PCI IDs, process IDs, and other prohibited identity in the same API surface. It is not justified without measured predictive benefit, a strict allowlist wrapper, equivalent AMD/Intel behaviour, and a dependency/unsafe review.

### Power and throttling

Linux exposes some Intel thermal throttle counters and power/energy zones, but availability depends on CPU vendor, kernel drivers, sysfs permissions, and virtualization. RAPL energy is package- or zone-wide, not inherently attributable to one encode. Current frequency can differ from requested policy because of hardware coordination, thermal limits, and power limits. See the kernel's [`powercap`](https://www.kernel.org/doc/html/latest/power/powercap/powercap.html), [`thermal throttle`](https://www.kernel.org/doc/html/latest/admin-guide/thermal/intel_thermal_throttle.html), and [`CPU frequency`](https://www.kernel.org/doc/html/latest/admin-guide/pm/cpufreq.html) documentation.

Windows power policy similarly does not directly provide per-attempt thermal or power attribution. Until these measurements beat simpler execution identity and CPU-time normalization, initial production should omit them rather than ship a mostly-null, vendor-specific collector.

## Windows Job Object evidence

This fixture used a throwaway PowerShell/C# probe to call the documented Win32 APIs directly. It created an unnamed Job Object, assigned a synthetic child, waited for the child to exit, and only then queried accounting. No host, user, path, command-line, process ID, device, or Job handle value was printed or retained.

Environment:

- Windows build 10.0.26100, x64;
- 12 processors reported to the process environment;
- the initial accounting/overhead probe was not already inside an outer Job Object; a follow-up synthetic fixture created controlled outer Jobs for nested-limit behaviour.

The direct-child workload touched a 64 MiB allocation, performed CPU work, and wrote/read/deleted a 4 MiB temporary file. Across five runs:

- accounting remained queryable after `WaitForExit`, with `ActiveProcesses = 0`;
- `TotalProcesses = 1`, user/kernel CPU and page-fault counts were nonzero;
- read transfer was about 4.49 MB and write transfer about 4.19 MB, illustrating that Job I/O includes process/runtime activity in addition to the explicit payload;
- peak process/job memory was 192.5-193.1 MB, not the allocation size, because the counter measures the complete process rather than the test payload;
- `TotalTerminatedProcesses = 0`. This field means processes terminated because of a Job limit violation, not ordinary exited processes, and must not be modeled as an exit count.

A second workload kept the parent allocation alive while spawning a synthetic descendant. The Job reported three associated processes and zero active after wait. Aggregate peak Job memory was 307,531,776 bytes while the largest-process peak was 193,609,728 bytes; aggregate CPU, faults, and I/O also increased. This proves that Job-level evidence captures materially different scope than leader PID polling. The fixture intentionally did not enumerate or retain which helper processes made up that count.

The C# helper measured native calls internally for 10,000 iterations, avoiding PowerShell loop overhead. Five direct-child trials produced:

| Operation | Minimum | Median | Maximum |
| --- | ---: | ---: | ---: |
| Query Job basic + I/O accounting | 0.600 µs | 0.616 µs | 0.618 µs |
| `GetSystemTimes` | 4.067 µs | 4.280 µs | 5.327 µs |
| `GlobalMemoryStatusEx` | 1.322 µs | 1.376 µs | 1.385 µs |

The follow-up fixture assigned the probe to an outer Job with `ActiveProcessLimit = 2`, then assigned its synthetic child to an otherwise unconstrained inner Job. Nested assignment succeeded. After the child tree exited, the outer Job reported three total processes and the inner Job reported two, matching Microsoft's [nested-Job accounting contract](https://learn.microsoft.com/en-us/windows/win32/procthread/nested-jobs) that parent accounting aggregates child Jobs while each Job accounts its own subtree.

Querying the inner Job returned zero limit flags and no active-process limit even though the outer Job reported flag `0x8` and limit `2`. The parent limit remains effective according to the Windows contract, but it is not surfaced by querying V3's inner Job handle. History must therefore represent ancestor constraint as unknown unless a separately authorized parent-discovery API proves it; the owned Job cannot truthfully report effective capacity by itself.

A second outer Job set UI restriction flag `0x1`. Nested assignment still succeeded on Windows build 10.0.26100 and the inner Job again accounted the child subtree, despite current Microsoft prose saying default nesting requires neither Job to set UI limits. Treat this as one platform observation, not a portability guarantee; assignment remains fallible and needs deterministic cleanup.

That cleanup is defective in `command-group` 5.0.1. Both [Windows spawn paths](https://github.com/watchexec/command-group/blob/v5.0.1/src/stdlib/windows.rs) create raw Job/completion-port handles through its [Job helper](https://github.com/watchexec/command-group/blob/v5.0.1/src/winres.rs), spawn the child suspended, and return immediately on `AssignProcessToJobObject` or thread-resumption error before an owning group wrapper exists. Rust child drop does not terminate/reap the process, and the raw handles have no error-path owner. CRFty replaces that retired dependency with `process-wrap`; the [containment contract](../PROCESS_CONTAINMENT.md) records its failed-spawn settlement and regression tests. The resource-accounting exposure remains relevant to upstream extensions.

This supports terminal-boundary collection rather than polling, but it does not yet prove that the containment dependency can expose the snapshot without changing handle, wait, cancellation, or completion-port behaviour. It also does not test CPU-rate limits, affinity restrictions, cancellation, fast children, or restricted host Jobs whose handles V3 cannot access. The throwaway source was removed after recording the fixture.

## Linux and WSL accounting evidence

These measurements establish capability and read cost only; they are not a cross-platform collector benchmark.

Environment:

- Linux 6.18 WSL2 class, x86_64;
- 12 available processors reported by the environment;
- cgroup v2 mounted;
- system CPU, memory, and I/O PSI files readable;
- `/proc/self/stat`, `/proc/self/status`, and `/proc/self/io` readable;
- cgroup root exposed usage/pressure but no leaf `cpu.max` or `memory.max`, demonstrating that a collector cannot assume limit files at the mount root;
- no cpufreq policy or powercap zone exposed; thermal cooling devices alone did not provide a portable temperature/throttle measurement.

A throwaway optimized Rust program performed 10,000 cached open-and-read operations per trial for five trials. It did no parsing or serialization and printed no source contents.

| Operation | Minimum | Median | Maximum |
| --- | ---: | ---: | ---: |
| `std::thread::available_parallelism()` | 22.605 µs | 22.913 µs | 26.284 µs |
| Read `/proc/self/{stat,status,io}` bundle | 36.962 µs | 37.107 µs | 37.683 µs |
| Read `/proc/stat`, `/proc/meminfo`, and three PSI files | 63.950 µs | 65.247 µs | 65.959 µs |

These numbers only show that narrow cached reads are plausible at startup, claim, or terminal boundaries on this host. They do not establish production overhead, parsing cost, Windows cost, cold-cache behaviour, correctness under process exit, or an acceptable polling interval. The throwaway source and binary were removed after measurement.

### Linux terminal/reap fixture

A second throwaway native fixture tested the lifecycle that a modified `command-group` would actually own. For each direct child, the parent called `waitid(P_PID, ..., WEXITED | WNOWAIT)`, attempted allowlisted `/proc` reads, then called `wait4` and checked that `/proc/<pid>` disappeared after reaping. Cases covered normal success, a child that waited for its own descendant, an immediate nonzero exit, and forced `SIGKILL`.

Results on this WSL2 kernel:

- `wait4` returned user/system CPU, maximum RSS, faults, block operations, and context switches in all four cases, including immediate exit and `SIGKILL`.
- The successful direct child reported about 400 ms user CPU, 87 ms system CPU, 67,340 KiB maximum RSS, and 8,192 output block operations after touching 64 MiB and writing 4 MiB.
- When that child waited for a descendant that touched 32 MiB, used CPU, and wrote another 2 MiB, the returned totals rose to about 807 ms CPU, 99,996 KiB maximum RSS, and 12,288 output block operations. This is evidence that waited-descendant usage can reach the leader's terminal `rusage` on this kernel, but it has not been reproduced on native Linux and does not establish a simultaneous process-tree RSS peak.
- `/proc/<pid>/io` returned permission denied after `waitid(WNOWAIT)` in every case. `/proc/<pid>/status` remained readable for the zombie but `VmHWM` was zero, so it did not recover terminal peak memory. The process directory disappeared immediately after `wait4` reaped it.

This materially narrows the Linux recommendation: `wait4` CPU/max-RSS/fault/block/context-switch fields remain candidates, while terminal `/proc` byte-I/O and `VmHWM` are not dependable collectors. Obtaining byte I/O would require active polling, task accounting, or a dedicated cgroup, each of which has more cost and scope complexity and lacks a demonstrated consumer.

## Cross-platform boundary measurements

The same disposable C Linux fixture ran on a local Debian x86-64 guest, an Ubuntu 24.04 hosted VM, its restricted container, and an x86-64 WSL2 guest. A Windows Server 2025 hosted job ran the corresponding Win32 fixture. All input, child files, and descendants were synthetic. The hosted workflows used disposable branches and uploaded no artifacts.

### Process scope, races, and cleanup

- On the hosted Linux VM, the 16 MiB direct workload took about 16.5 ms of terminal CPU and peaked at 17,036 KiB RSS. When the leader waited for a separate 48 MiB descendant, the observed CPU rose to 42.5 ms and the peak to 49,812 KiB. When the descendant ran in the same process group without being waited for, the leader stayed near the direct workload at 17.3 ms and 17,036 KiB. The fixture reaped that orphan separately after killing its group. Its use of a subreaper was strictly for fixture cleanup and provides no broader scope for CRFty.
- Fast nonzero exits and forced termination both retained valid terminal counters on all four Linux environments. Exited-but-unreaped I/O returned `EACCES` in every environment, while the still-running child permitted the same I/O read before cancellation. The local guest returned zero block operations after successful write, flush, and read of a synthetic file. Hosted Ubuntu and WSL2 returned 4,096 output block operations for the direct case and 8,192 after including the waited descendant. Filesystem and kernel accounting govern the meaning of zero and the counter's relationship to payload.
- An independent local fixture first sampled `/proc/<pid>/io` 10 ms after launch. All 160 immediate nonzero exits were unavailable to that poll and all 160 returned terminal CPU via `wait4`. It did not force PID reuse. Keep accounting bound to the supervisor's owned wait and never reopen a process by a stale PID.
- On Windows, the direct workload yielded one process, 34.2 MB peak commit, 2 MiB writes and 32 KiB reads. Launching the same program through a synthetic shim with its own overlapping allocation yielded two processes, 68.4 MB peak Job commit, 4 MiB writes and 64 KiB reads. The largest single process stayed near 34.2 MB. Terminating the live Job captured both members and the two allocations. Fast failure and termination both left zero active processes by the settled snapshot.
- The existing Linux supervisor suite passed all ten tests, including process-group cleanup, cancellation, and concurrent pipe drainage. The existing real-media suite passed all four tests using synthetic sources, including the panic and reuse test. Those tests establish the current engine baseline. The OS fixture exercises a candidate resource read with an already controlled process and does not integrate accounting with the engine's supervisor or exercise panic in that combined path.

### Capacity and attribution

The Windows runner was already inside a Job. The fixture created an outer Job with a 20% hard CPU cap, then ran a child with one allowed processor in an owned inner Job. The child confirmed its one-processor affinity. The outer handle reported its configured cap and the inner handle returned no CPU rate flags or value. The four-processor system count referred to a different scope from either restriction. Querying the caller's Job without a handle gives at most its immediate Job, so an externally owned ancestor can remain unknown. The fixture measured limit visibility, not the effective long-window scheduler rate of the host Job. [Windows Job query API](https://learn.microsoft.com/en-us/windows/win32/api/jobapi2/nf-jobapi2-queryinformationjobobject)

In the hosted Ubuntu VM, a populated delegated leaf returned `max` for CPU and memory beneath an observed parent of 75,000 µs per 100,000 µs and 384 MiB. An unprivileged account could create its child in the delegated subtree. A separate restricted container exposed 50,000 µs per 100,000 µs and 384 MiB at a read-only mount, with terminal usage still available. Numeric reads require no delegation. A visible limit is positive evidence of a constraint. A visible default, missing controller file, or hidden namespace ancestor leaves the effective upper bound incompletely observed. [Linux cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html)

The local Linux guest exposed four allowed CPUs, with descendant cpuset controller files missing and no numeric CPU quota in the visible ancestors. Pinning work to one CPU made two different sources of pressure look nearly identical. One workload alone consumed 400 ms of CPU and raised shared cgroup CPU `some` by 3.9 ms during a 400 ms window. Four runnable workload workers raised it by 197 ms. One workload worker with three unrelated workers raised it by 198 ms, with only 99 ms of CPU charged to the workload. This fixture establishes non-attribution even when a cgroup can be read. It simulated contention inside a VM and did not measure physical host overcommit or scheduling steal time.

### Overhead against collection disabled

The Linux timings alternate `waitpid` and `wait4` over 256 short-lived children per mode on each environment. The timed reap starts after a common `waitid(WNOWAIT)` confirmed exit, which separates the boundary cost from time waiting for the worker. Windows alternates settlement with and without two Job queries over 96 fast failed children per mode. The query bundle reads basic accounting plus I/O and extended limits, including peak memory. All comparison cases use fixed-size, caller-owned result structures with no explicit collector heap allocation. Platform-library allocations and production journal/serialization costs were outside the measurement.

| Environment | Whole fixture with collection disabled/enabled, median µs | Disabled boundary median µs | Enabled boundary median / p95 / max µs |
| --- | ---: | ---: | ---: |
| Local Debian Linux guest | 119.1 / 118.4 | 2.84 | 3.48 / 5.10 / 6.45 |
| Hosted Ubuntu Linux VM | 109.7 / 112.2 | 1.81 | 1.89 / 2.39 / 4.03 |
| Restricted Ubuntu container | 107.4 / 108.6 | 1.84 | 1.96 / 2.51 / 3.84 |
| Hosted WSL2 | 172.1 / 174.3 | 3.60 | 3.90 / 5.90 / 39.80 |
| Hosted Windows Server 2025 | 4,565 / 4,572 | No query | 3.20 / 5.10 / 40.70 |

The first disabled/enabled whole fixture took 153/129 µs locally, 158/133 µs on hosted Ubuntu, 154/85 µs in the restricted container, 368/199 µs in WSL2 and 5,111/4,580 µs on Windows. First use always ran disabled before enabled, so these are process-cold observations with unknown cache state. Warm alternation indicates a sub-millisecond boundary primitive across the matrix. The full 1 ms release gate still applies to the selected snapshot, parsing and recording together, and the disabled/enabled comparison must run through the real supervisor.

Four local synthetic searches ranged from 128×128 to 1280×720 using the same newer tool pair. One separate first-claim preset probe cost 38 ms against 20.94 s of summed probe-enabled searches, or 0.182%. The disabled searches took 20.93 s in total. The latter totals vary with scheduling and order, so the directly timed incremental probe is the share measurement. Hashing the executable was measured separately and was not part of that share. The [first-use comparison](#compatibility-oracle-and-storage) measures the same operation on additional hosts.

### Integrated supervisor and media pipeline

A disposable Rust test build exercised the current supervisor, containment, concurrent pipe readers, and media adapter. Both modes used the same unoptimized build with the allocator observer. Linux enabled terminal `wait4` on the owned leader through a dependency patch while retaining the normal group termination request. Windows reused the existing Job query that verifies all processes have exited and added one extended-limit read for peak Job commit. Both enabled paths mapped the result to source-tagged numbers and serialized compact JSON into a fixed stack buffer. The boundary timer covers the successful terminal read, field mapping and encoding. Fixture bookkeeping and production journal or SQLite work are outside that timer.

The short-child run alternated order across 96 disabled/enabled pairs on each host after one first-use pair. Every fixture exited with status 7 after emitting 8 stdout and 32 stderr bytes. The wall interval covers spawn, settlement and pipe joins, including the supervisor’s existing 20 ms status poll. The largest local paired wall-time difference was 19.2 ms, consistent with one member needing an extra poll interval. The directly measured terminal interval isolates the candidate accounting and encoding from that variation.

| Environment | Wall median disabled / enabled, ms | Boundary median disabled / enabled, µs | Enabled boundary p95 / max, µs | Enabled JSON median / max, bytes |
| --- | ---: | ---: | ---: | ---: |
| Local Debian x86-64 guest | 20.402 / 20.411 | 18.1 / 30.5 | 46.8 / 127.2 | 219 / 220 |
| Hosted Ubuntu 26.04 x86-64 VM | 20.496 / 20.513 | 15.5 / 31.4 | 37.6 / 54.8 | 220 / 221 |
| Hosted Windows Server 2025 x86-64 VM | 33.016 / 33.029 | 5.1 / 19.6 | 29.6 / 56.1 | 189 / 193 |

The allocator’s single-allocation positive control passed. The fast-exit boundaries and the measured media-path terminal boundaries requested zero allocations through the Rust global allocator on the collecting thread. This measurement excludes OS-internal allocation, pipe readers, fixture record storage, and durable History writes. JSON length measures only the candidate payload. The media-path payloads reached 246 bytes on Linux and 216 bytes on Windows. [Hosted Ubuntu result](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49184159044/job/151303774297), [Hosted Windows result](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49184563836/job/151305062331).

The local and hosted Linux supervisors each passed 10 tests in both modes. The hosted Windows supervisor passed 11 tests in each mode. All four real-media contracts passed in both modes on all three hosts. A blocking inspector and real search both cancelled, and the blocked search left no scratch entries or advancing heartbeat. A live encode cancelled, and a separate live encode panicked in its telemetry consumer. Both removed the output candidate and the same runtime produced a verified AV1 encode afterward. One settled boundary record survived each of those cancellation and panic cases in enabled mode. Linux's timed blocking reap includes time waiting for the killed encoder to exit. On the local Debian guest, the cancel and panic spans took 11.7 and 14.3 ms disabled and 14.1 and 11.0 ms enabled, respectively, in one run per mode. The enabled JSON encoding within those two spans took 21.8 and 16.8 µs. The fast-exit and normal-completion timings isolate the terminal read more directly than the blocking spans. The Windows settled query and serialization took 31.0 µs for encode cancellation and 29.6 µs for the injected panic, compared with 8.7 and 8.6 µs for the existing settlement query in the respective disabled cases. Each interval timed a single Job query that found zero active processes, plus encoding in the enabled case. [Hosted Windows result](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49184563836/job/151305062331).

The Windows accounting Job reported a raw `TotalProcesses` of two on every fast-exit invocation in both modes, even though the fixture itself created no descendants. A separate control assigned one running child to a new outer Job and then to an inner Job. Deduplicated live membership contained one process. Both Jobs reported one before exit and one after settlement. Both charged 171.875 ms of CPU, 4,194,304 write-transfer bytes, and 1,635 page faults. That control rules out nesting by itself as an explanation for the integrated count. The exact integrated count remains unexplained. Keep it out of unique process counts and estimator inputs. [Integrated Windows result](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49184563836/job/151305062331), [Nested Job control](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49184697626/job/151305494687), [Windows nested Job accounting](https://learn.microsoft.com/windows/win32/procthread/nested-jobs).

#### Compatibility oracle and storage

The compatibility fixture used the supervisor to run one 128×128 lavfi frame through the installed FFmpeg and SVT. It used human-readable output only as a test oracle. The reported effective preset was 11 for requested preset 12. The denominator for compatibility share is the sum of three successful synthetic searches with generated 128×128, 640×360 and 1280×720 inputs using one tool pair on each host. The numerator is the wall time of the separate first invocation of a private executable copy. Fixture generation, copy time, artifact hashing, and production journal writes are outside the measured share.

On the local Debian guest, the private executable copy lived on an ext4 mount. After flushing the file and requesting cache eviction, `fincore` reported zero of its 175,646,256 bytes resident immediately before launch. The first invocation took 143 ms and the immediate repeat took 80 ms. The three searches totaled 16.21 s, yielding a 0.887% first-use search share. This single trial establishes guest file-cache coldness for the executable. Host cache, rotating media, and network storage were outside its scope. The hosted Ubuntu first and repeat launches took 141 and 40 ms, with 13.46 s of searches for a 1.051% share. File residency was unverified on that host. [Hosted Ubuntu result](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49184159044/job/151303774297).

On hosted Windows, ab-av1 reported version 0.11.7 and FFmpeg reported build `n8.1.4-18-g22b33bc196-20261213`. The fresh FFmpeg copy launched in 1,026 ms and the immediate repeat took 75 ms. Eight warmed observation-mode launches each took about 72 ms. The three searches totaled 14.77 s, so the first-use probe alone consumed 6.950% and exceeded the 5% aggregate budget for that workload. File-cache residency was unverified. The warmed runs underestimate the first-use cost observed on this host. [Hosted Windows result](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49184563836/job/151305062331).

Exclude the extra FFmpeg invocation from initial History collection. The probe exceeded the [search budget](history-collection-budgets.md) on the Windows fixture. Its diagnostic text describes only the synthetic encode and cannot verify the encoder and settings used for the actual search. The existing tool capability check stays in place.

#### Windows launch reads after a remount

The [Windows experiment](https://github.com/Loufe/AB-AV1-GUI/actions/runs/50592549473/job/156109440181) timed the existing [SVT capability check](../../crates/crfty-engine/src/tools/probe.rs) in isolation. This check encodes a single synthetic frame at preset 8. The [disposable harness](https://github.com/Loufe/AB-AV1-GUI/commit/4437b059f57dcd03678fa59954b1f231cc007bc9) copied only FFmpeg to a fresh 512 MiB virtual disk formatted with the New Technology File System (NTFS). Its SHA-256 was `639a0e6acd74cb423631ae2acfc7e6bb16ae9fdf817689dc0b6c01782c327f36`. Warm the launcher once from the original path, then mount the copy read-only for each pair and dismount it afterwards.

Measure wall time from process start through exit. Sample the logical volume's cumulative read bytes before and after an idle interval, then after each launch. Allow two seconds for each counter refresh outside the timer. Each mount reported 278,016 bytes before the idle interval. Idle and repeat deltas were zero in all five pairs.

| Pair | First launch (ms) | First read (bytes) | Repeat (ms) |
| --- | ---: | ---: | ---: |
| 1 | 226.03 | 19,150,848 | 65.04 |
| 2 | 207.20 | 19,000,320 | 64.83 |
| 3 | 211.20 | 19,000,320 | 65.02 |
| 4 | 198.61 | 19,008,512 | 69.87 |
| 5 | 206.68 | 19,008,512 | 65.76 |

The median first launch took 207.20 ms against 65.04 ms on repeat. The read deltas verify a cold launch at the guest volume boundary. They include filesystem and background activity on that volume. They cannot establish host cache residency, physical device traffic or cold system libraries. The experiment isolates the existing executable launch. It excludes terminal collection, so keep it outside the incremental History budget.

#### Terminal payload and SQLite write

The Linux storage spike used disposable synthetic records on a Debian x86-64 guest with four allowed logical CPUs, Linux 6.12.121, `gcc` 14.2.0, Rust 1.100.1, and the engine's bundled SQLite 3.54.1. It compared the guest's ext4 volume with writable tmpfs on the same host. The two media ran in a quiet slot without concurrent project encodes, searches, or builds. Host storage, cache residency, and externally imposed limits were unverified.

To reproduce the reap comparison, alternate which mode runs first over 1,024 pairs of disposable direct children. Every fourth pair starting with the first exits immediately with status 7, and the remaining pairs exit immediately with status 0. Call `waitid(P_PID, ..., WEXITED | WNOWAIT)` in both modes before starting a monotonic timer around the successful `waitpid` or `wait4` call. Check the returned child and exit status, and retain only the elapsed time and selected `rusage` fields. Build the fixture with `gcc -std=c17 -O2` and discard the first 16 pairs from the reap summary. This isolates the owned reap and leaves spawn, child execution, pipe transport, and waiting for exit outside the timer.

To reproduce the write comparison, add a temporary test alongside the existing History terminal tests and use their successful Analyze fixture. Seed 2,000 pathless native observations with `history_store::workload::Corpus::native`, using run IDs starting at 1,000,000 to avoid colliding with new runs. Add the temporary table, checkpoint and close the database, and make a fresh copy for each mode. Keep production `HistoryStore::append_operations_at`, including the normal terminal fold, the operational row, the observation, and SQLite commit. Run it with `record_paths=false`. Give each Analyze fixture fresh synthetic IDs and commit its preparatory deltas outside the timer. Run three rounds per medium and rotate the order of the three modes across rounds. Each fresh writer receives 12 warmups followed by 160 measured terminals. Keep SQLite's production `WAL`, `synchronous=FULL`, foreign keys, 4,096-byte pages and 1,000-page automatic checkpoint. Run the Rust test with `cargo test --locked --offline -p crfty-engine --features contract-test-fixture --lib` in the ordinary unoptimized test profile, filtered to the disposable test.

The disabled mode writes the usual terminal in SQLite. Collect/discard maps the previously captured counters and encodes compact JSON in a 1,024-byte stack buffer before writing the same terminal. Collect/store additionally puts that payload in a single `BLOB` row, keyed to the just-inserted observation by a `WITHOUT ROWID` primary key and foreign key, using the writer's pre-commit hook. Bind the payload and the prepared observation identity to `INSERT ... SELECT seq, ? FROM observations WHERE identity = ?` and check that it adds one row. All three modes have the same temporary table in the template database. This models one extra table write within the existing durable transaction. The test checks payload row count, total payload length and foreign keys, and injects an error after inserting a payload to confirm that reopening finds neither that payload nor its terminal observation. Remove the temporary schema and harness after measurement.

The payload carries a format version and the `linux_wait4_leader` source tag. Each indexed attempt value carries an ordinal, search kind, decoder role, outcome, user and system CPU in microseconds, maximum RSS in KiB, minor and major faults, input and output block operations, and voluntary and involuntary context switches. Three quarters of terminals have one successful software-labelled attempt and an empty second slot. The others have a failed hardware-labelled attempt followed by successful software. These labels reproduce payload shapes with synthetic children. The case supplies the decoder and outcome labels, and the C fixture verifies each exit status. The payload contains only the listed typed fields.

The warmed `waitpid` and `wait4` medians were 2.73 and 2.97 µs. Across 1,008 pairs, their paired increment was 0.24 µs median, 1.50 µs p95 and 59.09 µs maximum. Collection increment adds Rust mapping and serialization to the matched `wait4` minus `waitpid` time for one or two attempts. The statement interval covers buffer copying, parameter binding, SQL execution, and the foreign-key check inside the transaction. The append interval covers the whole normal writer call including commit. Full terminal increment pairs matching trial positions within a round, subtracts the disabled append from collect/store, and adds the paired collection increment. The numbers use nearest-rank percentiles across 480 warm terminals per mode and medium. The result includes normal scheduling and checkpoint variation in the writer differences.

| Warm measurement | ext4 median / p95 / max | tmpfs median / p95 / max |
| --- | ---: | ---: |
| Collect/store collection increment, µs | 18.9 / 30.1 / 103.6 | 11.6 / 18.3 / 35.0 |
| Extra SQL statement before commit, µs | 25.6 / 38.2 / 146.0 | 22.1 / 31.2 / 141.2 |
| Disabled terminal append, ms | 8.654 / 12.464 / 19.358 | 1.738 / 2.041 / 6.250 |
| Collect/discard terminal append, ms | 8.511 / 11.531 / 23.060 | 1.768 / 2.125 / 2.811 |
| Collect/store terminal append, ms | 8.625 / 13.182 / 25.116 | 1.780 / 2.199 / 2.933 |
| Full paired terminal increment, ms | 0.015 / 4.421 / 16.479 | 0.064 / 0.419 / 1.084 |

The prototype's selected memory-resident collection stayed below the 1 ms boundary cap in all warm trials. Its first collect/store collection in each fresh database copy took 36–46 µs on ext4 and 29–32 µs on tmpfs before subtracting the control reap. The full paired increment exceeded 1 ms in 46 ext4 pairs and two tmpfs pairs. Mean full increments were 86.6 and 68.4 µs respectively. The ext4 collect/discard append median was lower than the disabled median, and variation in complete commits was much greater than the directly timed extra SQL. The paired differences quantify the spread under this workload. They cannot assign a particular tail event to the added payload, the default checkpoint, or the guest's storage scheduler. The 1 ms cap binds memory-resident collection. The policy sets no separate storage latency threshold. [History collection budgets](history-collection-budgets.md).

Compact JSON occupied 297–527 bytes per terminal, averaging 354 bytes over the warm workload. After truncating the write-ahead log at the end of each database copy, the main database grew from 4,636,672 bytes in the disabled copies to 4,706,304 bytes in the collect/store copies on both media. The extra 69,632 bytes covers 172 stored terminal payloads, including warmups, or about 405 bytes per terminal with SQLite page overhead in this fixture. It measures retained database size after checkpoint and excludes cumulative write traffic. The experiment used a single writer, synthetic child exits, and these two guest filesystems. The 5% aggregate search share, final schema, real workload checkpoint pressure, slow and network storage, and Windows persistence remain unmeasured by this spike.

#### Hosted terminal writes

The [paired run on Ubuntu and Windows](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49227100918) isolated the incremental cost of storing a payload in the existing transaction. It used SQLite 3.54.1 and the [disposable test](https://github.com/Loufe/AB-AV1-GUI/commit/89e8196ab75a2235d9dfebd482b29ba19109b3ec). The two payload lengths match the rounded mean and maximum from the Linux experiment. Neither runner collected process counters.

To repeat, run `cargo +stable test --locked -p crfty-engine --lib hosted_terminal_write -- --nocapture --test-threads=1` at the test revision. Each trial rotates the order of control, 354 bytes and 527 bytes. Give each arm a fresh temporary History database with the same empty payload table and commit the synthetic Analyze setup before timing. Time the terminal append through commit. The two payload arms also time the parameter copies and insert keyed by observation identity inside that transaction. Reopen each database after timing to verify the observation, payload and foreign keys.

Discard 12 warmup trials. For each of the remaining 120 trials subtract that trial’s control append from each payload append before computing nearest-rank percentiles. Each cell gives the median and P95 in that order.

| Runner | Extra bytes | Append (ms) | Extra statement (µs) | Paired difference (ms) |
| --- | ---: | ---: | ---: | ---: |
| Ubuntu | 0 | 2.087 / 2.557 | — | — |
| Ubuntu | 354 | 2.149 / 6.310 | 22.0 / 25.7 | +0.054 / +2.965 |
| Ubuntu | 527 | 2.170 / 5.850 | 22.0 / 26.2 | +0.061 / +1.837 |
| Windows | 0 | 6.013 / 8.130 | — | — |
| Windows | 354 | 6.269 / 7.825 | 21.1 / 25.9 | +0.020 / +1.800 |
| Windows | 527 | 6.227 / 8.056 | 20.8 / 24.5 | −0.058 / +2.159 |

Commit variation dominates the added statement. The Windows 527-byte arm had a negative median difference and a maximum increase of 63.787 ms. This spread prevents a reliable speed comparison between payload lengths. The experiment covers the first terminal in each database. It cannot establish cold executable startup, recurring checkpoints, storage performance on user machines or the aggregate cost of collection during a search.

#### Terminal writes during analysis

The [disposable test](https://github.com/Loufe/AB-AV1-GUI/commit/ba8a5f66f0c3fc3c41d7cd8dfa5828a0118fda81) ran one real Analyze search per fresh database through the engine and supervisor. Both runners reported ab-av1 0.11.7 and FFmpeg `n8.1.4-43-gfc652537fd-20261219`. The fixture generated a two-second 1280×720, 24 fps FFV1 clip with audio. The search requested software decode, preset 12, VMAF 80 and a single one-second sample. Run `cargo +stable test --locked -p crfty-engine --all-features --test ab_av1_real_media measured_analyze_terminal -- --ignored --nocapture --test-threads=1` with the workflow's media tools. The test alternates which mode runs first. Exclude the warmup pair to leave eight pairs per runner.

Both modes used the same SQLite schema with `journal_mode=WAL` and `synchronous=FULL`. The control wrote the usual terminal. Enabled mode also serialized a versioned attempt with ordinal, requested decoder and target, completion, elapsed microseconds and source-specific counters. Windows reused the settled Job query for user and kernel CPU, faults, read and write operations and transfer bytes. Ubuntu measured changes in `getrusage(RUSAGE_CHILDREN)` over the search for user and system CPU, minor and major faults, block operations and context switches. These process-wide Linux counters require isolation from other child exits. Concurrent searches still need accounting at the owned reap.

Collection time sums the enabled start and finish intervals. It includes reading and mapping counters, encoding compact JSON and handing off the payload. On Windows the timer includes field extraction from the existing Job query and excludes the query itself. Extra statement time includes copying and binding the payload, looking up the observation by identity and inserting one linked row. Transaction time spans the normal terminal batch through commit and includes that statement when enabled. Values are medians. The final column also gives the full range of paired differences.

The [36 timing records](analyze-terminal-cost.csv) retain execution order. Pair zero is the warmup. Sum `begin_ns` and `finish_ns` on enabled runs to reproduce collection time. The disabled rows use zero for the absent payload, SQL and CPU fields. For each median, average the two middle values.

| Runner | Payload (bytes) | Collection (µs) | Extra statement (µs) | Transaction control / enabled (ms) | Enabled minus control (ms) |
| --- | ---: | ---: | ---: | ---: | ---: |
| [Ubuntu 26.04](https://github.com/Loufe/AB-AV1-GUI/actions/runs/50592212755/job/156108415740) | 313 | 43.7 | 35.2 | 2.598 / 2.704 | +0.088 (−0.028 to +109.271) |
| [Windows Server 2025](https://github.com/Loufe/AB-AV1-GUI/actions/runs/50592212755/job/156108415442) | 287 | 38.2 | 48.6 | 10.158 / 10.346 | +0.031 (−5.775 to +3.260) |

Even including warmup, each measured collection boundary took at most 42.4 µs on Ubuntu and 79.6 µs on Windows, below the [1 ms cap](history-collection-budgets.md). Summed collection took 0.351 ms across 33.37 s of measured enabled searches on Ubuntu and 0.311 ms across 45.69 s on Windows. Search time spans supervisor launch through protocol classification. Two measured enabled Ubuntu transactions took 56.7 and 111.9 ms despite extra statement times below 46 µs. Eight pairs cannot isolate the cause of the long commits.

After shutdown, every database reopened with the same native observation as journal replay, the requested preset and decoder, a search duration and valid foreign keys. Enabled databases returned exactly one byte-identical payload with positive CPU time. Controls returned none. This fixture covers one successful attempt with fixed tool configuration. The results do not establish costs across fallback chains, verified execution groups, sustained checkpoint pressure or a representative workload.

### Privacy and selection gates

The compatibility fixture fed canaries for host, user, path, command, process, cgroup and device into its diagnostic stream, including chunk splits and canaries inside otherwise plausible version and effective-setting lines. Typed serialization contained only fixed status values, bounded numeric version components, and preset values. Conflicting effective-setting lines produced unverified evidence. None of the seven canaries survived. This verifies the fixture boundary. The production evidence type and export must repeat these canaries, including nested error variants and platform collectors. Internal mount resolution, launcher routing, PID handles and exact local artifact tokens are outside the portable type.

The lowest-risk implementation candidates are existing typed intent and actual-attempt facts, a proven artifact/setting contract where available, and source-scoped terminal accounting through the existing containment owner. The Linux candidate uses a safe `process-wrap` API for reaped usage. On Windows, the existing accounting Job supplies settled totals through `win32job`. First-party unsafe calls, PID polling with `sysinfo`, terminal `/proc` byte-I/O, per-attempt cgroup creation, vendor GPU/power libraries, and a human-log application contract do not qualify for initial production. System snapshots, PSI, I/O, topology, and any coarse capacity feature remain experimental until a consumer earns them.

Freeze source-work assignments and execution groups before measuring any candidate's effect. A qualifying execution group requires external, per-run evidence of the executor that performed the work, the effective operation profile, and the versions of the tools actually used for the target phase. This applies to local and remote runs alike. The benchmark operator assigns opaque cohort IDs from that evidence. A remote slot, an OS/architecture label, a declared command path, and the tool revisions in History alone cannot establish a group. In a search cohort, verify ab-av1 and the relevant executed FFmpeg, encoder, decoder and VMAF configuration. A matching version string from a different executable or invocation leaves the required execution evidence missing. Preserve fallback context for phase measurements and compare compatible attempt scopes.

Keep deliberately throttled, otherwise constrained, and unknown-capacity runs out of the unthrottled cohort. A known constraint may qualify for a separately declared group that verifies its effective scope and settings per run. Keep missing or inferred evidence as explicit absence. Available-parallelism estimates, unexplained process counts, and shared pressure readings cannot establish execution capacity. Host, hardware, account, and deployment identities stay outside portable group evidence. Even an externally verified cohort ID is a pseudonym. At pre-run prediction stages, use attempt counters only as historical facts and ablate each optional variable against the same-stage baseline. The fixture data demonstrate availability and distinguishable execution conditions. Apply the prospective point, calibration, coverage and paired improvement gates in the [estimation design](estimation.md) and its evaluation protocol before interpreting the results as estimator accuracy.

The release gate still needs the final selected fields and persistence shape measured together through the production supervisor on a representative search workload spanning verified tool groups and slow or network storage. Portable tool identity and effective settings still need a structured evidence source. ARM64, independently identified bare-metal runs, and a physical overcommit oracle remain unmeasured.
