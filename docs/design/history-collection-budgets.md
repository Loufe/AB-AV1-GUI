# History collection budgets

Status: working design note; the freeze outcome is recorded in `docs/PLAN.md`, and the derivations and thresholds here are what the measurement spikes cite

## Purpose and boundary

Collection budgets are policy caps on what History collection may cost each pipeline stage, fixed before field and collector selection so that a candidate collector earns its place inside a stated ceiling instead of negotiating one after the fact. This note derives candidate caps from the measured evidence in `docs/design/history-content-evidence-research.md` and `docs/design/history-environment-runtime-research.md` and records each derivation.

It selects no fields and no collectors, defines no observation shapes, and measures nothing itself. A cap is a product decision about acceptable cost. The measurements below inform where a cap can sit; they do not turn the cap into a measurement.

## Evidence labels

- **measured** and **read from source**: cited from the recorded runs and source readings in the two research notes.
- **derived**: computed from cited values, with the derivation stated.
- **policy**: a proposed product ceiling, chosen rather than measured.

## What a budget binds

The [project plan](../PLAN.md) caps search collection as a share of search time. Basic Scan, startup and browsing have absolute targets. The following clarifications describe how to measure them.

- A cap binds the aggregate of all collectors at its surface, not each collector separately. The user experiences the sum, and per-collector caps invite additive creep.
- A cap binds the increment attributable to History collection, not work the stage already performs. Basic Scan's probe and identity sampling and startup's tool discovery are existing costs outside these budgets.
- A share cap is evaluated at selection time as an aggregate over the representative workload, never enforced per file at runtime. Per-file share varies inversely with attempt count and search length: the window pass measured 1.37 to 3.92 percent across successful searches and 10.68 percent against a search that failed after one attempt, with nothing wrong.
- A cap binds History collection reads, not operational streams the pipeline already consumes. The adapter's typed updates and the remux `-progress` output sit outside every cap here, including the polling prohibition.
- The 1 ms lifecycle cap covers reads of memory-resident local OS accounting. Storage and network costs depend on the medium. The original budget measurements used one NVMe-backed host. The [hosted terminal writes](history-environment-runtime-research.md#hosted-terminal-writes) add two runner environments. Network storage remains untested.

## Candidate caps

| Surface | Form | Candidate cap |
| --- | --- | --- |
| Quality search | share of the informed search | 5 percent, aggregate |
| Lifecycle boundaries (job claim, attempt start, attempt reap, job terminal) | absolute per boundary | 1 ms, boundary reads only, no periodic sampling |
| Basic Scan | absolute per file | no added process, no added file read, 1 ms added CPU |
| Startup | absolute on the critical path | 10 ms aggregate, no process launch |
| Browsing | absolute | first History paint under 100 ms at 50,000 records (decided) |

### Quality search: 5 percent, aggregate

**Measured.** Across the twenty collected fixtures the window filter pass cost 1.37 to 3.92 percent of every successful search it would inform, spanning animation, film, live action, motion, grain, and three frame sizes. The whole-file packet pass cost 0.03 to 0.67 percent on moderate-bitrate fixtures and 15.33 percent on the 86 Mbps grain-heavy fixture. The spatial pass produced no usable value on any of the twenty fixtures.

**Derived.** The share form is stable for decode-bound passes because they and the search scale with the same drivers, sample count and pixel rate. It is not stable for whole-file demux, whose cost scales with container bytes and storage speed, so the packet pass as designed blows through any search-relative ceiling on high-bitrate sources. Excluding that byte-bound outlier, the worst measured packet-plus-window total stays 3.94 percent, on the shortest successful search.

**Policy.** All added collectors together must stay below 5% of search wall time over the benchmark workload. A packet collector must bound its reads to qualify on high-bitrate sources.

**Measured.** The [matched default windows](public-window-cost.md#hosted-default-windows) used 2.46–4.00% across two searches per runner and tool group. One Windows search reached 4.86% for the window collector alone. These measurements leave little room on that input and cannot establish a margin across hosts.

**Measured.** On hosted Windows, the first [separate FFmpeg preset probe](history-environment-runtime-research.md#compatibility-oracle-and-storage) took 6.95% of the combined time for three synthetic searches. File-cache residency was unknown. This invocation alone exceeded the aggregate allowance, so initial History collection omits it.

**Read from source.** Retaining the trial facts ab-av1 already streams to the adapter adds no process and no pass, so its stage cost is negligible by construction; its cost is storage, covered below.

### Lifecycle boundaries: 1 ms, no sampling

**Measured.** A Windows Job accounting query took under a microsecond, Linux terminal usage arrives with the reap the supervisor already performs, and the claim-time system snapshot bundle read in about 65 µs.

**Policy.** Allow one millisecond per boundary. Take one reading at the event. Polling can miss short attempts or attribute work to the wrong attempt and would require a new budget. The largest measured boundary in the [integrated Analyze experiment](history-environment-runtime-research.md#terminal-writes-during-analysis) took 79.6 µs. The [Windows remount experiment](history-environment-runtime-research.md#windows-launch-reads-after-a-remount) measures executable launch cost. Cold reads of the accounting data remain unmeasured.

### Basic Scan: nothing the scan is not already doing

The content-feature pass runs with Analyze and never during Basic Scan, so the surviving scan-stage candidates are facts parsed from ffprobe output the scan already fetched and from the identity sampling it already performs.

**Policy.** No added process, no added file read, and at most 1 ms of added CPU per file, held by a tripwire: a Basic Scan over the representative workload with collection enabled regresses its wall time by less than 2 percent against collection disabled.

### Startup: 10 ms, no process launch

**Measured.** The constant-time environment reads are microseconds: the parallelism estimate about 23 µs, the limit and pressure file bundle about 65 µs.

**Policy.** Allow ten milliseconds total on the startup critical path. Startup collection adds no file read or process launch.

### Browsing: one tripwire for the whole surface

First History paint under 100 ms at 50,000 records is decided in `docs/PLAN.md` as a regression tripwire. The proposal to extend it to filter toggles, sort changes, and the Statistics recompute was dropped at the freeze as not worth a recorded decision; a measured interaction regression reopens it.

## Storage is a cost these caps do not bind

An analysis keeps about one in six of the trials that produced it. History keeps them all as [search trials](../HISTORY.md#search-trials), at a [measured cost](history-storage-workload.md#search-trial-storage) of about 424 bytes per attempt with no added page or Statistics read time. The [terminal payload experiment](history-environment-runtime-research.md#terminal-payload-and-sqlite-write) models retry chains. The [integrated Analyze runs](history-environment-runtime-research.md#terminal-writes-during-analysis) measure a single successful attempt through the supervisor and SQLite commit on Ubuntu and Windows. The freeze sets no storage threshold. Measure the bytes that any further collector adds per search on the representative workload before shipping it.

## The workload every tripwire assumes

Each tripwire above measures against a representative workload, and no such fixture corpus exists yet. Defining it belongs to the measurement work that consumes these caps, and no tripwire is acceptance-testable before that corpus lands. The corpus must span storage classes, local NVMe and network-attached spinning disks at least, because scan and demux costs vary by orders of magnitude across storage while CPU-bound costs do not.

## Freeze outcome

- The [project plan](../PLAN.md) records the 5% aggregate share, the periodic-sampling prohibition and the scan and startup rules.
- The absolute millisecond values above survive as spike pass-or-fail thresholds only; they are documented targets, never shipped mechanisms.
- The browsing tripwire stays first paint alone, and storage stays deliberately unbudgeted; neither carries a recorded decision beyond this note.

## Distillation

Derivations worth keeping move into the contract documents that replace the research notes, and this note is deleted once the measurement spikes stop citing it.
