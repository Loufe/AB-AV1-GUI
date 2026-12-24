# V3 History: sample-attempt and content-complexity evidence research

Status: living research note; not an accepted design or implementation specification

## Purpose and boundary

This note records what the completed measurement passes established about two candidate sources of History evidence. The first is the per-sample and per-trial facts that ab-av1 produces during a quality search. The second is content-complexity features that inexpensive FFmpeg collectors can compute before encoding.

It does not select fields, choose between typed content columns and versioned feature payloads, or authorize any collector to run in production.

The legacy measurement harness lives outside this repository. The multi-window fixture has a repository-local [replay recipe](history-content-window-fixture.md) and [pathless records](history-content-window-fixture.json).

## Evidence labels

- **measured**: a value produced by the harness run recorded in this note.
- **measured, single environment**: measured once, on one host and one toolchain, with no repetition and no second machine.
- **derived**: computed from measured values, with the derivation stated.
- **read from source**: established by reading pinned dependency or first-party code rather than by measurement.
- **unverified**: carried from earlier investigation or from reasoning, not reproduced by this run, and not admissible in a contract.

## What the pinned adapter receives

**Read from source and verified on the pinned tools.** The VMAF-mode protocol has three message types. The fixture was FFmpeg's 320×180 `testsrc2` at 24 fps for 6 s, encoded to H.264 with x264 preset ultrafast and CRF 12. Searches used SVT-AV1 preset 11 with `lp=2`, VMAF target 90 without VMAF resizing, three requested 1 s samples, and `--cache false`. Protocol semantics come from the [ab-av1 0.11.7 NDJSON specification](https://github.com/alexheretic/ab-av1/blob/v0.11.7/stdout-format-json.md) and [ADR-003](../adr/003-invoke-the-official-ab-av1-cli.md).

| Message or outcome | Typed facts | Fixture result |
| --- | --- | --- |
| `sample-encode-done` | CRF, mean VMAF, all-samples cache flag, predicted output bytes, predicted percent of input, predicted encode seconds | Four rows with a 1,000% size ceiling and two with a 0.001% ceiling. Both runs reported `from_cache: false`. |
| `crf-search-done` | Same fields for the selected CRF. It can repeat an earlier trial. | Exit 0. The terminal result repeated the fourth trial, CRF 44.25 at VMAF 90.19. |
| `crf-search-error` | Failure type and a diagnostic string. The preceding trial supplies the numeric facts. | Exit 1. The event followed the second trial at CRF 57. |
| Tool error | Nonzero exit and potentially a prefix of completed trials without a terminal message | Missing input exited 1 with empty stdout. |

Upstream also exposes a mean XPSNR field when requested. CRFty selects VMAF. Predicted bytes and seconds are search projections, and the cache flag does not report per-window cache hits. Sample indices, selected frame ranges, per-window scores and byte counts, per-window encode timings, and trial start times are absent from NDJSON. Human stderr remains diagnostic. [Upstream sample aggregation](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/command/sample_encode.rs#L415-L425)

The adapter keeps every completed trial. History stores them as [search trials](../HISTORY.md#search-trials), ordered by run, attempt and trial. The terminal result selects a trial without adding a second trial row. [Adapter protocol](../../crates/crfty-engine/src/ab_av1/protocol.rs), [History](../HISTORY.md)

### Joining a content window to a search

**Read from source.** For a sampled pass, ab-av1 divides the time left after accounting for all requested windows into equal gaps. It rounds the window frame count from nominal duration and probed frame rate. It floors each requested seek to a whole second when the sample duration reaches 2 s. It cuts by stream copy with an input seek and a frame limit. If the requested windows cover at least 85% of the input, it uses the full input as one sample. [Window selection](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/command/sample_encode.rs#L159-L180), [Window geometry](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/command/sample_encode.rs#L444-L462), [Stream copy](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/sample.rs#L12-L49)

**Measured.** A 10 s, 24 fps H.264 clip with a fixed two-second GOP yielded the results below. The probe used `sample-encode --keep --samples 3` with the same encoder and VMAF options as above and mapped the retained sample frames back to source frames using FFmpeg frame checksums. Frame numbers are zero-based.

| Requested duration | Seek positions (s) | Stream-copy first source frames | Direct-decode first source frames | Frames per copied sample |
| --- | --- | --- | --- | --- |
| 1 s | 1.75, 4.5, 7.25 | 0, 96, 144 | 42, 108, 174 | 24 |
| 2 s | 1, 4, 7 | 0, 96, 144 | 24, 96, 168 | 48 |
| 3 s | Full input | 0 | 0 | 240 in full input |

A window evidence record needs the content identity, stream selection, sample policy and index, requested start and length, actual selection basis, and filter parameters. A directly decoded nominal window can serve as a pre-search feature. An exact join to sample quality requires evidence of the same selected frames and a structured per-window observation. Nominal offsets alone identify neither. Window overlap and full-pass selection follow from the stream and sample policy. The `--keep` fixture files establish seek behaviour only, and their names carry no production contract.

**Read from source.** The upstream cache key includes encode arguments and an SVT-AV1 banner-derived version for `libsvtav1`. The version reader keeps the numeric prefix and falls back to empty on a failed probe. The fixture tool printed `4.3.0-152-g5fdf6b2f3`, which the pinned version parser reduces to `4.3.0`. If two installations have the same prefix or both probes fail, the version part cannot distinguish them. CRFty disables the upstream sample cache. [Cache key](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/command/sample_encode/cache.rs#L11-L37), [Version extraction](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/ffmpeg.rs#L248-L295)

## Where the harness lives

The harness is at `~/crfty-spike95-harness/` in WSL. It is local, standalone, and deliberately outside the repository: it is Python, the rewrite forbids committing Python, and it is never imported by the application. Nothing in it is a build input, and nothing in it should be salvaged into the repository. Its `README.md` covers toolchain setup and how to rerun the pass.

It contains:

- `README.md`: setup, toolchain install, rerun instructions, and the analysis contract the results must be evaluated under.
- `collect.py`: the per-fixture collector. One run performs the baseline ffprobe, the demux-only packet pass, the window filter pass over ab-av1's deterministic sample geometry, the spatial pass at a fixed analysis scale, and the ground-truth quality search, timing each independently and writing one record to `results/`.
- `prep.sh`: cuts downloaded sources into the labeled fixtures, including plain segments, x264 re-encodes of pristine y4m masters, controlled-grain variants, and one deliberately low-headroom recompressed source.
- `download.sh`: re-fetches every source. Open content only, Blender open movies through archive.org and Xiph derf masters.
- `run_all.sh`: preparation plus the collection loop, run sequentially so the timings stay clean.
- `results/`: one JSON record per fixture, self-describing, with toolchain versions and the ab-av1 arguments recorded inside each record.
- `pipeline.log`: the run record for the passes reported in this note.

The working area is `~/spike95/` in WSL, holding the pinned toolchain under `bin/`, the cut `fixtures/`, and `scratch/`. All of it is disposable and re-creatable by rerunning `download.sh` and `prep.sh`; only the harness directory itself carries anything worth keeping.

The harness README also fixes the analysis contract. Held-out comparison must group by source film, because segments of one film share style and a naive split leaks between train and test. Prediction targets are best CRF, predicted encode percent, and search wall time. Baseline features are codec, width, height, duration, frame rate, bitrate, and bits per pixel per frame.

## The measured corpus

**Measured, single environment.** Collection ran in two passes on one WSL2 host against fixtures cut from open content (Blender open movies and Xiph derf masters): an initial four-fixture pass and a completion pass covering the remaining sixteen. Every record carries identical recorded toolchain versions, so the twenty records form one comparable corpus. Timings from this environment are meaningful as ratios between passes on the same host, not as absolute costs on user hardware.

| Setting | Value |
| --- | --- |
| Encoder preset | 6 |
| Minimum VMAF | 95.0 |
| ab-av1 sample cache | disabled, so no attempt replayed a cached timing |
| ab-av1 | 0.11.5, invoked as a CLI with `--stdout-format json` |
| FFmpeg/ffprobe | master build `N-126175-g0056dd32fd-20260816` |
| Analysis scale for the spatial pass | 480x270 |
| Sample window duration | 20 s |

**Measured.** Fixture durations run from 10.0 to 183.3 s, and under ab-av1's sampling geometry every fixture contributes exactly one sample window, so nothing in the corpus exercises a window series.

The measurement harness used ab-av1 0.11.5 CLI JSON output and a master FFmpeg build. Production requires the official 0.11.7 JSON contract and a verified user-supplied toolchain; the measurements do not independently validate every production toolchain.

### Fixtures

**Measured.** All twenty prepared fixtures are collected: fourteen segments of three open films, three x264 re-encodes of pristine Xiph derf masters, two controlled-grain variants of Sintel content, and one deliberately low-headroom recompressed source.

| Fixture | Category | Codec | Resolution | FPS | Duration (s) | Size (bytes) | Bitrate (kbps) | Bits per pixel per frame |
| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: |
| bbb1080_s30 | animation 1080p60 | h264 | 1920x1080 | 60 | 182.7 | 75,518,749 | 3,307 | 0.02658 |
| bbb1080_s240 | animation 1080p60 | h264 | 1920x1080 | 60 | 183.3 | 95,100,559 | 4,151 | 0.03336 |
| bbb1080_s450 | animation 1080p60 | h264 | 1920x1080 | 60 | 181.2 | 91,074,971 | 4,021 | 0.03232 |
| bbb2160_s30 | animation 4K60 | h264 | 3840x2160 | 60 | 182.7 | 151,454,805 | 6,632 | 0.01333 |
| bbb2160_s240 | animation 4K60 | h264 | 3840x2160 | 60 | 183.3 | 189,502,727 | 8,272 | 0.01662 |
| bbb2160_s450 | animation 4K60 | h264 | 3840x2160 | 60 | 181.2 | 184,040,719 | 8,125 | 0.01633 |
| bbb_recompressed | already compressed | h264 | 1920x1080 | 60 | 180.0 | 31,035,177 | 1,379 | 0.01109 |
| sintel_s60 | animation film 2K | h264 | 2048x872 | 24 | 180.9 | 43,622,367 | 1,929 | 0.04502 |
| sintel_s300 | animation film 2K | h264 | 2048x872 | 24 | 182.9 | 53,914,773 | 2,358 | 0.05502 |
| sintel_s540 | animation film 2K | h264 | 2048x872 | 24 | 180.9 | 53,965,313 | 2,387 | 0.05569 |
| sintel_s720 | animation film 2K | h264 | 2048x872 | 24 | 178.0 | 70,811,816 | 3,182 | 0.07424 |
| sintel_grain6 | grain mild | h264 | 2048x872 | 24 | 180.0 | 264,679,140 | 11,763 | 0.27446 |
| sintel_grain14 | grain heavy | h264 | 2048x872 | 24 | 180.0 | 1,941,447,064 | 86,285 | 2.01316 |
| tos_s30 | live action low bitrate | h264 | 1920x800 | 24 | 180.1 | 31,920,622 | 1,418 | 0.03847 |
| tos_s240 | live action low bitrate | h264 | 1920x800 | 24 | 181.4 | 38,118,124 | 1,681 | 0.04560 |
| tos_s480 | live action low bitrate | h264 | 1920x800 | 24 | 181.1 | 53,814,533 | 2,377 | 0.06448 |
| tos_s630 | live action low bitrate | h264 | 1920x800 | 24 | 107.3 | 29,187,660 | 2,175 | 0.05901 |
| crowd_run_1080p50_x264 | motion extreme | h264 | 1920x1080 | 50 | 10.0 | 66,458,284 | 53,167 | 0.51280 |
| ducks_take_off_1080p50_x264 | motion detail | h264 | 1920x1080 | 50 | 10.0 | 105,925,835 | 84,741 | 0.81733 |
| old_town_cross_1080p50_x264 | near static | h264 | 1920x1080 | 50 | 10.0 | 60,517,872 | 48,414 | 0.46696 |

## Search outcomes

**Measured.** Seventeen of the twenty searches ran to a successful result.

| Fixture | Best CRF | Achieved VMAF | Predicted encode percent | Predicted output (bytes) | Attempts | Search wall time (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| bbb1080_s30 | 35.25 | 95.05 | 69.42 | 50,661,504 | 5 | 199.8 |
| bbb1080_s240 | 37.75 | 95.07 | 50.31 | 47,841,357 | 3 | 129.1 |
| bbb1080_s450 | 58.75 | 95.39 | 9.96 | 8,823,377 | 6 | 220.5 |
| bbb2160_s30 | 45.25 | 95.05 | 44.18 | 66,917,709 | 5 | 745.9 |
| bbb2160_s240 | 44.00 | 95.16 | 39.67 | 75,178,151 | 4 | 787.1 |
| bbb2160_s450 | 62.75 | 95.64 | 5.29 | 9,343,186 | 7 | 1,561.0 |
| bbb_recompressed | failed | failed | failed | failed | 1 | 47.9 |
| sintel_s60 | failed | failed | failed | failed | 5 | 129.4 |
| sintel_s300 | 35.75 | 95.01 | 68.33 | 36,841,955 | 4 | 122.3 |
| sintel_s540 | failed | failed | failed | failed | 4 | 98.3 |
| sintel_s720 | 61.00 | 96.16 | 12.05 | 4,940,931 | 7 | 142.0 |
| sintel_grain6 | 35.50 | 95.08 | 22.11 | 58,512,724 | 5 | 129.4 |
| sintel_grain14 | 27.75 | 95.09 | 11.84 | 204,939,230 | 4 | 117.0 |
| tos_s30 | 30.25 | 95.07 | 73.45 | 21,367,732 | 5 | 96.3 |
| tos_s240 | 29.50 | 95.18 | 70.63 | 19,989,804 | 4 | 68.3 |
| tos_s480 | 35.25 | 95.05 | 63.07 | 29,737,764 | 5 | 84.4 |
| tos_s630 | 68.50 | 95.79 | 5.16 | 1,505,808 | 6 | 92.9 |
| crowd_run_1080p50_x264 | 39.75 | 95.35 | 37.27 | 24,769,150 | 5 | 158.8 |
| ducks_take_off_1080p50_x264 | 32.00 | 95.16 | 57.09 | 60,474,435 | 5 | 161.3 |
| old_town_cross_1080p50_x264 | 35.50 | 95.03 | 5.19 | 3,139,326 | 5 | 132.9 |

**Measured.** All three failures report the same cause, no suitable CRF. In each ladder the VMAF floor was reachable only at predicted sizes above the input: the closest miss on sintel_s540 hit VMAF 95.05 at 153.85 percent of input size. The recompressed fixture fails by design; the two plain Sintel segments fail as ordinary film content whose sources are already efficient. Not-worthwhile outcomes therefore arise inside natural libraries, not only in contrived fixtures.

**Measured.** The three 1080p Big Buck Bunny segments share codec, resolution, frame rate, and duration within 1%, and their bitrates fall inside a 25 percent band. The current estimator groups on codec and a resolution bucket, so it would treat these three files as one cohort and predict one number for all of them. Their actual outcomes span best CRF 35.25 to 58.75 and predicted encode percent 69.42 to 9.96, a factor of seven in predicted output size.

**Measured.** The completion pass shows that spread is not an animation artifact. The four Tears of Steel segments agree on codec, resolution, and frame rate, and their predicted encode percents span 73.45 to 5.16, a factor of fourteen. Of the four plain Sintel segments, two failed outright while the two successes span 68.33 to 12.05 percent, so files one cohort would average differ even in whether a target is reachable.

That spread is the headroom a content signal would have to capture. It exists independently of whether any feature measured below actually captures it.

## Attempt ladders

**Measured.** Ninety-five attempts were produced across the twenty searches: eighty-five by the seventeen successful searches and ten by the three failures. Seventeen, one per successful search, correspond to the selected result that an analysis retains. The other seventy-eight, including every attempt of the three failed searches and their 275.6 s of paid search time, are kept only as [search trials](../HISTORY.md#search-trials).

**Measured.** Each attempt is a paid-for CRF-to-VMAF observation on known content at a known preset. The searches spent between 47.9 s and 1,561 s producing them, and an analysis alone keeps roughly one in six of what they bought. Per-attempt ladders for every fixture live in the harness results.

**Measured.** Ladders from the first pass show the interpolation model overshooting badly enough to spend an attempt far from the target CRF. The bbb1080_s450 search jumped to CRF 70 and measured VMAF 77.43 against a target of 95, then walked back through 57.75, 58.25, and 58.75. The bbb1080_s30 search jumped down to CRF 18 and measured VMAF 97.86 at a predicted encode percent of 203, meaning a predicted output twice the size of its input. Search trials are exactly the data a better prior would be fitted on.

**Measured.** Log lines are a worse source than the structured stream for the same run. On the four fixtures of the first pass, parsing ab-av1's stderr recovered boundaries for only 16 of 19 attempts and no per-sample score lines, while structured output carried every attempt. This supports consuming structured CLI messages rather than adding a log parser.

## Collector cost

**Measured, single environment.** Three independently timed collector passes ran per fixture. They were a whole-file demux-only packet pass, a sample-window filter pass computing scene change, entropy, bit-plane noise, and crop detection in one decode, and a sample-window spatial-information pass at a fixed 480x270 analysis scale.

| Fixture | Packet pass (s) | Window filter pass (s) | Spatial pass (s) | Search wall time (s) | Packet pass share of search | Window pass share of search |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| bbb1080_s30 | 0.098 | 4.818 | 7.326 | 199.8 | 0.05% | 2.41% |
| bbb1080_s240 | 0.094 | 4.999 | 7.489 | 129.1 | 0.07% | 3.87% |
| bbb1080_s450 | 0.109 | 5.048 | 7.702 | 220.5 | 0.05% | 2.29% |
| bbb2160_s30 | 0.201 | 18.792 | 9.544 | 745.9 | 0.03% | 2.52% |
| bbb2160_s240 | 0.256 | 21.083 | 10.369 | 787.1 | 0.03% | 2.68% |
| bbb2160_s450 | 4.165 | 43.602 | 20.790 | 1,561.0 | 0.27% | 2.79% |
| bbb_recompressed | 0.291 | 5.118 | 8.593 | 47.9 (failed) | 0.61% | 10.68% |
| sintel_s60 | 0.613 | 2.969 | 5.284 | 129.4 (failed) | 0.47% | 2.29% |
| sintel_s300 | 0.483 | 2.034 | 3.938 | 122.3 | 0.39% | 1.66% |
| sintel_s540 | 0.547 | 2.236 | 3.880 | 98.3 (failed) | 0.56% | 2.27% |
| sintel_s720 | 0.778 | 2.202 | 4.362 | 142.0 | 0.55% | 1.55% |
| sintel_grain6 | 1.586 | 2.167 | 3.800 | 129.4 | 1.23% | 1.67% |
| sintel_grain14 | 17.934 | 4.590 | 5.498 | 117.0 | 15.33% | 3.92% |
| tos_s30 | 0.434 | 2.105 | 4.231 | 96.3 | 0.45% | 2.19% |
| tos_s240 | 0.455 | 1.818 | 3.583 | 68.3 | 0.67% | 2.66% |
| tos_s480 | 0.528 | 1.645 | 3.438 | 84.4 | 0.63% | 1.95% |
| tos_s630 | 0.196 | 1.659 | 3.205 | 92.9 | 0.21% | 1.79% |
| crowd_run_1080p50_x264 | 0.423 | 2.204 | 3.827 | 158.8 | 0.27% | 1.39% |
| ducks_take_off_1080p50_x264 | 0.666 | 2.217 | 3.993 | 161.3 | 0.41% | 1.37% |
| old_town_cross_1080p50_x264 | 0.409 | 2.174 | 3.768 | 132.9 | 0.31% | 1.64% |

**Measured.** The spatial pass produced no usable value on any of the twenty fixtures. Every run completed, consumed between 3.2 s and 20.8 s, and recorded an error in place of the expected summary block, so no spatial-information or temporal-information value exists anywhere in the corpus. Whatever this pass cost, the corpus bought nothing with it, and the spatial slot in the feature set remains unmeasured rather than filled.

**Derived.** Window pass cost scales with pixel rate rather than window length. Between 1080p and 2160p cuts of identical content and frame count, the window filter pass rose by factors of 3.90, 4.22, and 8.64 while the search rose by factors of 3.73, 6.10, and 7.08.

**Derived.** The share form is stable for the decode-bound window pass because it and the search scale with the same drivers, sample count and pixel rate. Its share of the informing search stays between 1.37 and 3.92 percent across all seventeen successful searches, spanning animation, film, live action, heavy motion, grain, and three frame sizes. Against the shortest failed search it reached 10.68 percent, because the denominator collapsed after one attempt. Absolute per-file seconds still do not transfer: a two-hour film draws about ten sample windows under the same geometry rather than one.

**Measured.** The packet pass is not uniformly cheap. Its share spans 0.03 to 0.67 percent on moderate-bitrate fixtures, 1.23 percent on the mild-grain variant, and 15.33 percent, 17.93 s, on the 86 Mbps, 1.9 GB heavy-grain fixture.

**Derived.** Packet pass cost tracks container bytes through storage, not search scale. Effective read throughput varied by more than an order of magnitude between similar-sized fixtures (bbb2160_s30 at 0.201 s against bbb2160_s450 at 4.165 s), consistent with page-cache state deciding the cost. Whole-file demux therefore has no stable share of the search it informs: search cost scales with sample count and pixel rate while demux cost scales with file bytes, and high-bitrate content maximizes the ratio. A cold multi-gigabyte source on disk-rate storage costs minutes of pure read time before any search begins.

## Content features against outcomes

**Measured.** Packet-level statistics come from the whole file; window features come from one 20 s window inside it.

| Fixture | Bitrate bucket CV | Keyframes | Mean GOP (s) | GOP CV | I-frame size ratio | Packet p90/p50 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| bbb1080_s30 | 0.6181 | 60 | 3.067 | 0.4003 | 46.110 | 7.994 |
| bbb1080_s240 | 0.6540 | 67 | 2.722 | 0.4563 | 39.758 | 7.141 |
| bbb1080_s450 | 0.6612 | 48 | 3.791 | 0.2172 | 24.630 | 9.466 |
| bbb2160_s30 | 0.5913 | 60 | 3.067 | 0.4003 | 42.167 | 6.673 |
| bbb2160_s240 | 0.5939 | 67 | 2.722 | 0.4563 | 36.187 | 6.335 |
| bbb2160_s450 | 0.6590 | 48 | 3.791 | 0.2251 | 19.949 | 7.950 |
| bbb_recompressed | 0.6679 | 68 | 2.635 | 0.4376 | 39.616 | 9.063 |
| sintel_s60 | 0.6721 | 45 | 3.981 | 0.5999 | 10.975 | 4.519 |
| sintel_s300 | 0.5634 | 47 | 3.942 | 0.6585 | 4.648 | 2.349 |
| sintel_s540 | 0.6405 | 58 | 2.995 | 0.7533 | 6.265 | 3.249 |
| sintel_s720 | 1.0278 | 25 | 7.319 | 0.4654 | 12.331 | 29.864 |
| sintel_grain6 | 0.2418 | 53 | 3.434 | 0.7060 | 6.115 | 1.979 |
| sintel_grain14 | 0.0725 | 43 | 4.252 | 0.8467 | 1.469 | 1.057 |
| tos_s30 | 0.4760 | 47 | 3.884 | 0.3367 | 9.683 | 4.569 |
| tos_s240 | 0.4168 | 57 | 3.217 | 0.4460 | 7.717 | 3.676 |
| tos_s480 | 0.4134 | 50 | 3.631 | 0.4282 | 5.973 | 2.655 |
| tos_s630 | 0.5302 | 23 | 4.703 | 0.1632 | 12.118 | 9.490 |
| crowd_run_1080p50_x264 | 0.0481 | 2 | 5.000 | n/a | 4.373 | 3.282 |
| ducks_take_off_1080p50_x264 | 0.2068 | 2 | 5.000 | n/a | 2.296 | 2.240 |
| old_town_cross_1080p50_x264 | 0.0494 | 2 | 5.000 | n/a | 4.503 | 3.002 |

| Fixture | MAFD mean | MAFD p95 | Scene-change score p95 | Scene cuts | Entropy diff mean | Entropy diff p95 | Bit-plane noise mean | Detected crop |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| bbb1080_s30 | 0.7956 | 1.9609 | 0.3109 | 4 | 1.1859 | 1.4404 | 0.6057 | 1920x1072 |
| bbb1080_s240 | 1.2697 | 3.9536 | 0.4697 | 5 | 0.9208 | 1.9452 | 0.7380 | 1920x1072 |
| bbb1080_s450 | 3.8872 | 7.3158 | 0.2570 | 0 | 1.1570 | 1.7867 | 0.4913 | 1920x1072 |
| bbb2160_s30 | 0.8303 | 2.0912 | 0.3030 | 4 | 1.1849 | 1.4303 | 0.5272 | 3840x2160 |
| bbb2160_s240 | 1.2941 | 3.9768 | 0.4718 | 5 | 0.9265 | 1.9847 | 0.6184 | 3840x2160 |
| bbb2160_s450 | 3.8748 | 7.2278 | 0.1170 | 0 | 1.0796 | 1.7259 | 0.3724 | 3840x2160 |
| bbb_recompressed | 1.0675 | 3.6993 | 0.4578 | 5 | 0.9705 | 1.8345 | 0.6230 | 1920x1072 |
| sintel_s60 | 0.9738 | 1.7598 | 0.1559 | 1 | 1.0111 | 1.9712 | 0.4688 | 2048x864 |
| sintel_s300 | 5.0970 | 10.7619 | 0.8558 | 3 | 0.9178 | 1.4385 | 0.6608 | 2048x864 |
| sintel_s540 | 1.0122 | 2.6269 | 0.2030 | 0 | 1.3604 | 1.7435 | 0.3548 | 2048x864 |
| sintel_s720 | 5.7651 | 6.6117 | 0.0719 | 0 | 0.6018 | 0.7864 | 0.9048 | 2048x864 |
| sintel_grain6 | 5.0001 | 10.7852 | 0.8557 | 3 | 0.8217 | 1.2578 | 0.8662 | 2048x864 |
| sintel_grain14 | 5.6394 | 11.1952 | 0.8161 | 2 | 0.5134 | 0.7762 | 0.9958 | 2048x864 |
| tos_s30 | 1.2778 | 2.5728 | 0.3557 | 2 | 1.3649 | 1.6642 | 0.4055 | 1920x800 |
| tos_s240 | 1.6302 | 3.8727 | 0.6967 | 5 | 1.0606 | 1.4813 | 0.4858 | 1920x800 |
| tos_s480 | 2.6170 | 7.6433 | 0.8313 | 1 | 0.8306 | 0.9948 | 0.6352 | 1920x800 |
| tos_s630 | 12.0848 | 12.7555 | 0.1509 | 1 | 1.8406 | 1.9265 | 0.5582 | 1920x800 |
| crowd_run_1080p50_x264 | 5.1466 | 7.5234 | 0.6541 | 0 | 0.4091 | 0.4296 | 0.9786 | 1920x1072 |
| ducks_take_off_1080p50_x264 | 3.4556 | 4.1649 | 0.2730 | 0 | 0.3589 | 0.3786 | 0.9898 | 1920x1072 |
| old_town_cross_1080p50_x264 | 2.2646 | 2.8966 | 0.6668 | 0 | 0.6389 | 0.6541 | 0.9881 | 1920x1072 |

**Measured.** Crop detection reports 1920x1072 on every 1080p Big Buck Bunny cut, on the recompressed fixture, and on all three Xiph masters, 2048x864 on every Sintel cut including both grain variants, and the full frame on the 4K cuts and Tears of Steel. The letterbox correction a bits-per-pixel figure needs is per-encode rather than global, and no baseline predictor applies it.

**Measured, one ladder.** The controlled-grain variants are the first fixtures to exercise the collector justified as a direct grain signal. On identical content, bit-plane noise rises monotonically with synthetic grain strength: 0.6608 clean, 0.8662 at strength 6, 0.9958 at strength 14. The signal is grain-sensitive rather than grain-specific, because the three pristine high-detail Xiph masters measure 0.9786 to 0.9898 with no added grain.

**Derived, and still not evidence of predictive value.** The first pass's three-fixture monotonic ranking exercise is superseded by the completed corpus and is not repeated here. With six source groups collected (three films and three distinct Xiph masters), a held-out comparison under the group-by-film rule is now possible. It has not been performed, and nothing in this note scores any feature against outcomes.

### Resolution pairs

**Measured, three pairs.** The identical-content pairs at 1080p and 2160p now number three, giving a first read on which features survive a resolution change, which matters because features that move with frame size need their analysis parameters recorded alongside them.

| Feature | s30 pair | s240 pair | s450 pair |
| --- | ---: | ---: | ---: |
| Entropy difference mean | -0.1% | +0.6% | -6.7% |
| Scene-change score p95 | -2.5% | +0.4% | -54.5% |
| MAFD mean | +4.4% | +1.9% | -0.3% |
| MAFD p95 | +6.6% | +0.6% | -1.2% |
| Bitrate bucket CV | -4.3% | -9.2% | -0.3% |
| I-frame size ratio | -8.6% | -9.0% | -19.0% |
| Bit-plane noise mean | -13.0% | -16.2% | -24.2% |

**Measured, three pairs.** MAFD mean and entropy difference mean hold within about 7 percent across all three pairs. Bit-plane noise falls at 4K in every pair, by 13 to 24 percent, so it moves with frame size. The scene-change score is unstable where its absolute value is small, swinging 54.5 percent on the s450 pair.

**Measured, three pairs.** Best CRF moved from 35.25 to 45.25, from 37.75 to 44.00, and from 58.75 to 62.75 between 1080p and 2160p on identical content. A CRF learned at one resolution does not transfer to another, even for identical content. This agrees with the current estimator's resolution bucketing.

The paired source encodes differ in more than frame size, since each was encoded independently and their bitrates differ by about a factor of two. The change columns above therefore mix true resolution sensitivity with encoder differences and should be treated as a first indication only.

## Pinned-toolchain fixture results

**Measured, one environment.** These checks used ab-av1 0.11.7, FFmpeg and ffprobe `n8.1.4-18-g22b33bc196-20261212`, and libvmaf `cf677ba` on Linux x86-64 6.12.121 with four visible Ryzen 5 5600X CPUs and tmpfs scratch. The historical WSL2 cohort above used ab-av1 0.11.5 and FFmpeg `N-126175-g0056dd32fd-20260816`. Each cohort used different fixtures and pass definitions, so the measurements cannot isolate host or version effects.

The 1080p cohort uses frames 0 through 59 of the 50 fps SVT sequences `crowd_run`, `ducks_take_off`, `old_town_cross`, and `park_joy`. The 4K resolution pair uses frames 0 through 19 of the two `crowd_run` renditions. Cuts preserve the decoded luma and 4:2:0 chroma planes in lossless H.264. Filter passes explicitly set `yuv420p` with limited-range metadata. The comparison uses default filter parameters, no cropping, and the source cadence unless specified. [Xiph test media](https://media.xiph.org/video/derf/)

### Spatial detail, scaler choice, and entropy

All tested filters emitted per-frame metadata. `siti` exposes `lavfi.siti.si` and `lavfi.siti.ti` independently of the optional stderr summary. Spatial information (SI) summarizes the spread of luma gradients over a frame. Blur and block values are artifact measurements tied to the frame grid. At the same 480×270 analysis size, SI varied 16.5–20.1% between the lowest and highest of bilinear, bicubic, area, and Lanczos on the four unmodified 1080p fixtures. Nearest-neighbour scaling produced the highest SI in every fixture and left the mean absolute frame difference (MAFD) within 0.1% of native. The smoothing kernels changed both measurements. [FFmpeg filters](https://ffmpeg.org/ffmpeg-filters.html), [SI and TI implementation](https://github.com/FFmpeg/FFmpeg/blob/master/libavfilter/vf_siti.c)

For the matched `crowd_run` frames, native SI fell 41.4% from 1080p to 4K. The difference narrowed to 2.6% with area resampling at 480×270. Bicubic and Lanczos narrowed the difference to 2.1% and 2.3%, respectively, while changing the absolute measurements. This pair supports comparing SI only within a fixed scale and kernel. It cannot establish equivalence across resolutions, crops, or source encodes.

For the four unmodified 1080p clips, 480×270 area resampling reduced mean luma entropy by 0.06–0.12 bits and increased the mean `entropy=mode=diff` statistic by 36–61%. The latter sums contributions from differences between adjacent *histogram bins* within one frame. It has no temporal input and remained above zero on an exact static frame repeat. Resizing changes that statistic, so native and resized values define different features. On the strongest grain control, normal entropy rose by 0.29 bits at native resolution and 0.05 bits after resizing. [Entropy implementation](https://github.com/FFmpeg/FFmpeg/blob/master/libavfilter/vf_entropy.c)

The controlled variants apply `gblur=sigma=4:steps=2`, an area reduction to 240×135 followed by nearest-neighbour expansion to 1080p, or `noise` on luma with seed 12345 and temporal uniform strengths 14 or 35. The static control repeats the first frame. In the table, the fixed-scale path uses `scale=480:270:flags=area+accurate_rnd`. Each cell is a frame mean.

| Old Town Cross variant | SI, native / fixed | Blur, native / fixed | Block, native / fixed | Histogram difference, native / fixed | MAFD, native / fixed |
| --- | ---: | ---: | ---: | ---: | ---: |
| Plain | 61.17 / 71.39 | 4.58 / 4.40 | 1.01 / 1.07 | 0.618 / 0.837 | 2.411 / 1.008 |
| Static | 61.07 / 71.02 | 4.57 / 4.38 | 1.04 / 1.12 | 0.614 / 0.807 | 0 / 0 |
| Blurred | 13.64 / 40.95 | 9.72 / 5.26 | 1.02 / 1.08 | 0.788 / 0.891 | 0.383 / 0.364 |
| Pixelated | 36.12 / 55.59 | 4.57 / 4.78 | Nonfinite / 3.06 | 1.090 / 1.090 | 0.575 / 0.575 |
| Grain 14 | 60.14 / 71.00 | 4.52 / 4.40 | 1.01 / 1.07 | 0.556 / 0.825 | 3.085 / 1.140 |
| Grain 35 | 59.96 / 69.72 | 3.96 / 4.39 | 1.01 / 1.06 | 0.414 / 0.786 | 5.213 / 1.578 |

Blur responded to the blur control and block detection responded to the pixelation control. The native pixelated block pass emitted infinity, which makes that aggregate unavailable. These metrics report different properties from the luma gradient spread measured by SI. MAFD rose with added grain and fell with blur, so its motion reading also reflects changing texture.

### Motion agreement on real footage

For the four 1080p works, compare MAFD, temporal information (TI), and libvmaf motion over identical 480×270 area-scaled frames at 50 fps. The libvmaf pass supplies the same clip as reference and distorted input and reads the motion feature. Partition each 60-frame prefix into three consecutive 20-frame blocks and omit each block's first and last frames for the window means. The table reports descriptive Pearson correlations. The twelve windows share four source works.

| Metric compared with MAFD | Correlation across 12 window means | Correlation across four work means | Within-work frame correlation range |
| --- | ---: | ---: | ---: |
| TI | 0.982 | 0.988 | 0.678–0.959 |
| libvmaf motion sum of absolute differences | 0.960 | 0.997 | 0.109–0.994 |
| libvmaf `integer_motion2` | 0.957 | 0.997 | 0.022–0.640 |

On these windows MAFD tracks other aggregate motion signals. The frame correlations vary sharply by content. The measures also differ by construction. On this pixel format, MAFD measures mean absolute luma change, TI measures the spread of the luma differences, and libvmaf motion processes the reference with its own filter. Dropping alternate frames to 25 fps raised mean MAFD to 1.46–1.85 times its 50 fps value and TI to 1.34–1.82 times. The measured agreement is conditional on cadence and scale and supports testing MAFD as a compact window feature. It cannot establish that TI is redundant or that MAFD improves CRF, size, or runtime estimates. [MAFD implementation](https://github.com/FFmpeg/FFmpeg/blob/master/libavfilter/vf_scdet.c)

### Collector overhead

These passes read only the first twenty frames of each `crowd_run` rendition. Each sequential FFmpeg subprocess used two decode threads, one filter thread, a null output, and per-frame metadata printing for the feature under measurement. Rotate pass order each round and omit the first round. The medians cover six rounds on tmpfs. CPU time sums the process user and system time, and wall time includes startup and scheduling.

| Pass | 1080p median wall / CPU (ms) | 4K median wall / CPU (ms) |
| --- | ---: | ---: |
| Decode | 394 / 623 | 1,252 / 2,179 |
| Decode and area resize | 394 / 636 | 1,251 / 2,230 |
| Resize and MAFD | 403 / 634 | 1,450 / 2,212 |
| Resize and SI | 412 / 752 | 1,553 / 2,360 |
| Resize, MAFD, and SI | 411 / 761 | 1,613 / 2,383 |

Against resize alone, the median paired CPU difference was 117 ms at 1080p and 121 ms at 4K for SI, and 126 ms and 152 ms for SI plus MAFD. MAFD alone was within run-to-run variation. The 4K resize-only wall measurements ranged from 1,219 to 2,590 ms, making small wall-time differences inconclusive. On the 60-frame 1080p source, individual SI, blur, and block wall-time ranges also overlapped. These are collector costs on lossless short prefixes. The search-relative budget requires representative requested searches and independently timed candidate passes.

## Multi-window search and settled encode fixture

**Measured, one environment.** Six H.264 sources cross 1080p and 2160p with static, moving, and temporally grainy signals. They share one generated `testsrc2` work, including the grain and resolution variants. Each source lasts 7 s at 12 fps and supplies three 1 s requests at 1, 3, and 5 s. Fixed keyframes at one-second intervals make the fixture suitable for checking a join. All 12 decoded frames in each of the 18 directly decoded windows matched the corresponding frames in a separate ab-av1 copy check. This verifies the join for these inputs. Regular keyframes and known frame order make the fixture simpler than arbitrary media.

The fixture ran on a Linux x86-64 VM with four Ryzen 5 5600X vCPUs and tmpfs. The ab-av1 0.11.7 searches used preset 11, `lp=2`, VMAF 90 with native-resolution scoring on alternate frames, and the upstream cache disabled. The size ceiling was 1,000% to isolate quality search from a savings decision. Each successful search fed an independent full FFmpeg encode at the selected CRF. The [replay recipe](history-content-window-fixture.md) records the binary identities, exact search and encode profile, and features.

**Measured.** The independent FFmpeg passes each sought, decoded and optionally filtered all three windows using two decode threads and one filter thread. The combined pass emits SI and MAFD in one decode. Its window means matched the separate feature passes. Each mode reports median wall and child CPU time in milliseconds across five rounds after one warm-up. Each search ran once. The share divides the entire combined pass by the search wall time and includes process launch, seek, decode, filtering, and metadata output.

| Rendition | Decode wall / CPU (ms) | Resize wall / CPU (ms) | SI wall / CPU (ms) | MAFD wall / CPU (ms) | Combined wall / CPU (ms) | Search wall (s) | Combined share |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1080p static | 110 / 128 | 109 / 142 | 304 / 353 | 111 / 143 | 302 / 357 | 17.17 | 1.76% |
| 1080p motion | 128 / 177 | 132 / 193 | 311 / 418 | 131 / 194 | 307 / 419 | 12.82 | 2.40% |
| 1080p grain | 463 / 751 | 456 / 767 | 480 / 969 | 465 / 765 | 478 / 964 | 23.12 | 2.07% |
| 2160p static | 257 / 334 | 265 / 379 | 406 / 597 | 262 / 374 | 411 / 594 | 48.12 | 0.85% |
| 2160p motion | 340 / 522 | 341 / 564 | 445 / 827 | 340 / 560 | 442 / 830 | 29.25 | 1.51% |
| 2160p grain | 1,646 / 2,787 | 1,661 / 2,814 | 1,661 / 3,033 | 1,654 / 2,848 | 1,656 / 3,030 | 45.65 | 3.63% |

**Derived.** The workload share was 2.04%, from 3.597 s summed across the per-rendition collector medians divided by 176.134 s of searches. This is below the [5% aggregate budget](history-collection-budgets.md#quality-search-5-percent-aggregate) for the isolated collector on these fixtures. SI accounted for most feature CPU time above resize. The combined pass added 187–270 ms of median paired CPU time over resize. The 2160p grain pass spent about 1.65 s on decode alone. The static controls had zero MAFD at the filter's reported precision. Temporal noise on the same static picture raised MAFD to 0.710–0.712 at 1080p and 0.374–0.375 at 2160p.

Each successful encode produced a settled MP4 with one AV1 stream and one copied Advanced Audio Coding (AAC) stream. All files carried 56,488 bytes of audio payload and 4,010 other bytes outside the audio and video packet payloads. The fixture stores the source-work, content, executor and tool IDs, capture horizons, phase durations and distinct total and video measurements described in the [offline input contract](../ESTIMATION_REPLAY.md#prepare-the-manifest).

| Rendition | Search trials | Selected CRF | Search-predicted bytes | Measured video bytes | Settled file bytes | Encode wall (s) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1080p static | 6 | 61.25 | 169,120 | 35,169 | 95,667 | 1.17 |
| 1080p motion | 4 | 45 | 824,738 | 683,186 | 743,684 | 1.76 |
| 1080p grain | 5 | 49.75 | 343,966 | 71,053 | 131,551 | 2.66 |
| 2160p static | 7 | 62.75 | 359,718 | 88,575 | 149,073 | 2.60 |
| 2160p motion | 5 | 53 | 1,084,321 | 1,053,154 | 1,113,652 | 4.35 |
| 2160p grain | 6 | 61.5 | 451,148 | 109,232 | 169,730 | 4.65 |

Search projections and settled measurements serve different stages. For example, the 1080p grain search projected 343,966 bytes and its settled video stream measured 71,053 bytes. With three one-second search encodes and a seven-second full encode, repeated sample starts and full-encode frame dependencies can affect the byte comparison. A size ablation requires matched stream evidence and independent works.

The search pass overlapped a separate build and elevated VM CPU pressure. A slower denominator can reduce the measured collector share. The shorter windows, exact keyframe seeks, single generated work, and one tool and executor cohort further limit the timing comparison. These timings leave the budget for representative media and production profiles open. The fixture supplies no held-out accuracy evidence.

## Public video window checks

The [public video benchmark](public-window-cost.md) repeated the measurement on three downloads with their original keyframes. It used preset 6 and three two-second requests per file. No build ran alongside the timed passes. Across three searches per work and five retained collector rounds, the sum of median copy-and-filter times was 4.562 s against 187.539 s of median search times (2.43%). The workload includes the typed no-suitable-CRF outcome. The successful works alone gave 2.33%. These measurements cover one Linux executor and shorter windows than the default 20 s.

All nine reproduced stream copies matched the corresponding retained ab-av1 samples by decoded frame hash. None of the nine direct seeks matched its sample. The three FourPeople copies contained the same frame sequence, giving seven distinct sequences across nine requests. Keep each request for cost accounting. Require verified frame identity before pairing a feature with a sample, and count repeated frames only once when assessing distinct content.

With [default 20 s windows](public-window-cost.md#default-20-s-windows), Elephants Dream and Caminandes each yielded one 480-frame sample. Both reproduced copies matched again. Direct seeks changed SI and MAFD on both works. Copying and filtering took a median 3.618 s and 3.956 s respectively. The separate FFmpeg build and single search per work limit comparisons across window lengths.

The [hosted comparison](public-window-cost.md#hosted-default-windows) reproduced both frame sequences and feature series on Windows and Ubuntu with FFmpeg 8.1 and 9.1. The combined collector share varied from 2.46% to 4.00%. Use the [size pilot](ugc-size-pilot.md) and its [post-search comparison](ugc-search-comparison.md) for prediction error on separate source works.

## Evidence selection and qualification

History retains completed search trials and selects no content collector. In the [validation pilot](ugc-search-comparison.md), correcting ab-av1's projection with SI or MAFD raised its median error. The [held-out study](estimation.md#size-prediction) that could have reversed this result was dropped because its cost outweighed the likely gain. Reopen the question only if real use shows that the projection's misses mislead users. The table records what a future proposal would start from.

| Evidence | Owning stage and budget | Selection |
| --- | --- | --- |
| Completed search trials and typed terminal outcome | Existing quality-search adapter stream, no extra process or read | Retained as [search trials](../HISTORY.md#search-trials) beside the observation, which carries the tools and source. No estimator reads them. |
| Fixed-scale SI and MAFD | Opt-in benchmark on requested Analyze or search work. All extra collectors combined must fit the [5% aggregate search budget](history-collection-budgets.md#quality-search-5-percent-aggregate). | SI is the preferred spatial candidate. MAFD is the preferred motion candidate. Neither is qualified for automatic collection or estimator use. |
| TI, blur, block, and entropy | Opt-in comparator passes under the same search budget | TI overlaps aggregate MAFD on these fixtures. Blur and block describe specific artifacts. Entropy is sensitive to the resampling graph, and histogram-difference entropy can move independently of motion. Keep these as ablation comparators. |
| Scene cuts, grain, and crop | Opt-in comparators under the same search budget | Scene-change score shifted with rendition. Bit-plane noise responds to both synthetic grain and natural detail. Crop detection depends on the input framing and filter policy. Their independent contribution to prediction remains unknown. |
| Whole-file packet telemetry | Demux-only research pass. An admitted search collector would need a bounded read inside the same 5% aggregate budget. | Exclude the whole-file pass. Its byte-scaled cost exceeded the aggregate budget on the grain-heavy fixture. |
| Per-window ab-av1 results and internal timing | Unavailable from the current structured protocol | An upstream structured contract would be required. |

Keep trial and terminal facts typed. The benchmark feature record needs a versioned definition with named values and explicit absent or unsupported states. Carry the window identity and requested versus actual selection basis, scale and aspect policy, scaler and flags, pixel format and range, cadence, filter options, aggregation and frame counts, resolved FFmpeg version, experiment profile, and immutable source identity. A statistic computed with different parameters belongs to a different feature definition. Choose a durable schema after a feature qualifies.

The [preregistered paired ablation](estimation.md#metrics-and-acceptance) already fixes material improvement. The new collector must reduce median absolute log error on the overlap by at least 10% versus the base candidate, the 95% source-work bootstrap interval must exclude zero in the candidate's favour, and coverage must hold. The independent support, coverage, point error, bias, and calibration gates apply separately. Collector timing is a separate test.

The historical corpus has twenty records from six source works, one toolchain, and one window per file. The pinned-toolchain prefix checks compare filters across four short works and controlled derivatives. The multi-window fixture adds settled total and video stream measurements for six variants of one generated work. The public window check adds cost and frame comparisons without settled encodes. These inputs fall below forty qualified held-out source works with thirty in the candidate and comparator overlap. The prior harness and raw records were unavailable on the fixture host. Held-out error, independent tool-version performance, representative multi-window overhead, and controlled cold-storage packet costs remain unmeasured.
