# Historical estimator evaluation

[Estimation](../ESTIMATION.md) owns the evidence gates and user-facing contract. [ADR-026](../adr/026-evaluate-historical-estimators-before-serving.md) records the model decision. This document fixes the evaluation before looking at errors on a held-out corpus. Synthetic storage fixtures and process telemetry checks can establish correctness and collection cost. Predictive accuracy requires qualified measurements over independent source works.

## Recording and stages

- Record Basic Scan inputs and intended profile at the instant a pre-search estimate would be requested. For a post-search comparison, also capture the applicable search prediction at the time it becomes available. Persist the outcome separately. The [prediction and measurement pair](../HISTORY.md#predictions-and-measurements-are-separate-facts) survives independently of any model.
- Score analyze and encode time separately, using positive qualifying phase durations as labels. Queue planning determines whether a search is required independently of the encode duration. Score size against positive measured output bytes and report byte error for any folder rollup. The audio correction is part of the candidate and gets checked on a production-equivalent stream basis.
- Read target labels through the History accessors. For time, include analyzed-only successes, reused searches only when they have their own measured qualifying span, and encode-only eligibility where appropriate. For size, report excluded outcomes and missing stream evidence. A successful conversion corpus can evaluate error conditional on conversion. It cannot establish the conversion rate for all scanned files or a savings promise about them.
- Capture pseudonymous source-work group IDs in the benchmark manifest before looking at outcomes. Assign the same group to every segment, rendition, resolution, repeat, and re-encode of one source work, across execution contexts. Content keys can link identical content but cannot determine whether different clips come from one title. Exclude or conservatively group ambiguous works. Never infer a group from a History path.
- Keep deliberately throttled and known constrained timings out of the unthrottled population. Declare verified execution and tool cohorts before splitting. Missing comparability is an explicit absence. Report any separately qualified constrained cohorts independently.

## Evaluation protocol

### Split and reproducibility

Freeze the corpus, allowed stage inputs, source-work mapping, executor and tool scope, import provenance, and evaluator revision in a manifest. Assign each source-work ID by the first byte of BLAKE2b-256 over the ASCII prefix `crfty-estimation-v1:` and the manifest's UTF-8 ID. Bytes 0 through 153 train, 154 through 204 validate, and 205 through 255 are held out. Freeze that assignment for all targets and execution conditions. Fit each model from at most the 10,000 most recent retained observations available when the target input was captured, excluding every validation or held-out work. The first capture of a target fixes its training horizon, including for later replays. Capture order comes from the manifest rather than a wall-clock sort of completion records. Exclude imports until there is a benchmark import set with independently established source-work groups disjoint from the held-out groups.

Tune implementation choices on training or validation only. Commit the estimator, configuration, and scoring rules before opening the held-out result. Repeatedly evaluating against an opened holdout turns it into validation. Use a fresh holdout to evaluate a changed candidate or threshold. Publish the held-out results even on failure, along with corpus counts, exclusions, coverage and storage/configuration details needed to replay them without readable paths.

### Offline replay

The [replay guide](../ESTIMATION_REPLAY.md) covers manifest preparation, split checks, evidence and report interpretation. Audit all related manifests together before opening any outcomes. A content key assigned to different works could leak evidence across partitions. Count distinct works with usable inputs per execution cohort to identify impossible overlap requirements early.

### Replay from native observations

[Native replay](../ESTIMATION_REPLAY.md#replay-native-observations) joins the captured inputs to qualified terminal observations. Separate the current run’s measured spans from a prior search result reused for conversion. A missing search span rules out search timing but can preserve other labels. Keep post-search predictions out of the pre-search fit.

### Comparators

Use identical stage inputs, training horizons and eligible labels. Compare analyze and encode time separately against the existing median ladder, using its three-sample cutoffs and codec-resolution, codec, and global tiers. Train the comparator from the same retrieved evidence and report each ladder tier's coverage. Compare pre-search size to the median video-stream ratio on the ladder's same tiers with the same carried-byte policy. Also report an absence-only size baseline because the current app has no pre-search size estimator. V2's constant or mixed whole-file and video-stream formula does not represent a supported baseline. Report the applicable search’s own predicted size and foreground encode time on retained pairs as a separately scored post-search reference. A background search prediction carries its throttle provenance and stays out of the foreground time comparison. Pre-search candidates cannot use any part of the target file’s search result.

### Metrics and acceptance

Pre-register supported scopes by target and execution cohort. Give every source work equal total weight within a scope and distribute that weight equally among its rows. Derive weighted percentiles from the smallest value at which cumulative weight reaches the requested fraction. Define point error `e = ln(predicted / measured)` and use positive measured and predicted values. Report coverage over every held-out work with a qualifying target label, including input-stage or support abstentions. Also report how many labeled works and rows both methods cover, and give error and bias on both the candidate's returned predictions and the overlap. Evaluate predictive intervals offline even though users see a point.

| Check | Gate for each supported scope |
| --- | --- |
| Independent support | At least 40 held-out source works with qualifying labels and at least 30 represented in the overlap. |
| Coverage | At least 75% of source-work-weighted rows with qualifying labels receive a candidate prediction. |
| Point error | Candidate median absolute log error at most `ln(1.25)` and P90 absolute log error at most `ln(2)` on its returned predictions. |
| Directional bias | Absolute median signed log error at most `ln(1.10)` on its returned predictions. |
| Calibration | P10–P90 contains 70–90% of observed values among returned predictions, with a nominal target of 80%. Report median interval width as an upper/lower ratio. |
| Improvement | On the overlap, candidate median absolute log error is at most 90% of the comparator's. The 95% bootstrap interval for the paired difference in median absolute log error must exclude zero in the candidate's favour. If both medians are zero, the improvement gate is unmet. |

For the paired interval, resample source-work groups with replacement 10,000 times using a recorded seed and recompute the difference from each resample with equal group weight. Use the 2.5th and 97.5th percentiles of that distribution. For a size prior or new collector, lock a separate paired ablation with the same scopes, masks, error and calibration gates. Include every labeled work in the coverage denominator. Require the improvement gate against the base candidate, and require that coverage does not fall. The [collection budgets](history-collection-budgets.md) remain independent.

Per-file windows describe aggregate calibration across the evaluated population. They make no per-file accuracy guarantee. A folder total is an arithmetic sum of supported estimates. A file evaluation cannot establish calibration for the sum. To measure folder error, define folders in the manifest before fitting, preserve source-work grouping across all splits, score complete rollups, and report full-folder coverage separately.

## Evidence available today

The offline evaluator and core tests share the median-rate ladder. The shipped values are ab-av1 predictions after an applicable search, and live ETA derived from an active phase's progress. Their availability is independent of the historical evaluation. The applicable encode-time projection uses the search's foreground duration accessor. A raw prediction from a background search remains in History alongside its provenance.

V2 estimated time from duration-scaled rates grouped by codec and resolution. Its size formula learned whole-file reduction and multiplied it by video-only bytes. The historical audio share then reduced the forecast again. V2 also inferred output audio metadata from an unused conversion setting while the encode copied audio. Its output audio codec is unavailable as a measured import fact.

### Size prediction

Keep the unmodified ab-av1 projection after search. The [14-work pilot](ugc-size-pilot.md) used ten training works and four validation works selected by download size. Each rendition lasted four seconds and contained video only. The [replay](../ESTIMATION_REPLAY.md#try-the-public-size-pilot) and [post-search comparison](ugc-search-comparison.md) scored settled file bytes. Lower median absolute log error is better.

| Stage | Method | Predictions returned | Median absolute log error |
| --- | --- | ---: | ---: |
| Before search | Historical candidate | 0 of 4 | Unavailable |
| Before search | Median comparator | 4 of 4 | 1.2085 |
| After search | Raw ab-av1 projection | 4 of 4 | 0.1692 |
| After search | Correction using all eligible works | 4 of 4 | 0.4616 |
| After search | Correction using motion alone | 4 of 4 | 0.4449 |

The pre-search candidate withheld all four predictions because the training intervals spanned factors of 4.64 and 6.26, above the fourfold limit. Its accuracy remains unknown. After search, every correction reduced the largest miss and increased the other three errors. These results give no reason to relax the interval limit or enable automatic window collection.

[Segment comparisons](history-content-evidence-research.md) found sevenfold and fourteenfold spreads in predicted sizes within individual works at the same codec, dimensions and frame rate. These spreads describe predictions. Measuring error requires settled outputs, and all segments from one work belong in the same partition.

At the application's own profile, the raw projection had a [median error of about 6%](ugc-search-comparison.md#projection-at-the-application-profile) on ten training works, with three misses of 31–49%.

A held-out study on the [public roster](ugc-source-works.md) was planned and then dropped. It needed searches and full encodes of about 200 works to test corrections that the pilot already found worse than the raw projection. The app keeps ab-av1's projection unchanged, collects no content features and shows no historical estimate before a search. No holdout outcomes were opened. A historical estimate can still qualify from native History recorded in real use, replayed through the [offline evaluator](../ESTIMATION_REPLAY.md#replay-native-observations) under the same gates.

### Collection costs

| Measurement | Finding | Limit |
| --- | --- | --- |
| [Default 20 s windows](public-window-cost.md#hosted-default-windows) | All eight copies matched the retained frames. Collection used 2.46–4.00% of search time across two works per platform and build. | The 5% allowance covers all collectors together. One Windows search reached 4.86% for this collector alone. |
| [36 integrated Analyze runs](history-environment-runtime-research.md#terminal-writes-during-analysis) | Median collection took 43.7 µs on Ubuntu and 38.2 µs on Windows. | The Linux counters required an isolated search. Two Ubuntu commits exceeded 50 ms even though the extra SQL statement took under 46 µs in each. |
| [Windows capability check](history-environment-runtime-research.md#windows-launch-reads-after-a-remount) | Median launch time was 207 ms after remount and 65 ms on repeat. | Read counters establish activity at the guest volume. Host cache residency remains unknown. |

The [additional preset probe](history-environment-runtime-research.md#compatibility-oracle-and-storage) stays out of History collection. It alone consumed 6.95% of three synthetic searches on Windows and could not verify which encoder ran the actual search. Timing comparisons still require [independent execution evidence](../ESTIMATION_REPLAY.md#replay-native-observations).

## Bounded storage reads

The range probe reads a fixed recent horizon in descending recording-sequence order. The first read captures the high-water mark. Each page advances over up to 500 raw observation rows even when none qualify. An indexed range for the associated audio stream and attempt rows restores each observation before the typed accessors admit evidence. Native time, size and prediction-pair facts and translated facts can all appear in the same pass. Profile compatibility and weighting happen after admission. Path rows and operational ledgers lie outside these queries. Appends beyond the high-water mark and path scrubs leave the remaining observations unchanged.

Native replay instead selects the bound sequences within the newest 10,000 raw records in a single read transaction. The timings below apply only to the range scan.

The [range probe](../../crates/crfty-engine/src/history_store/estimation_tests.rs) ran against the shipped SQLite schema and writer. SQLite's query plan showed bounded indexed searches for observations and their ordered child rows. The correctness tests checked an empty page with a continuation, analyzed-only and translated evidence, throttle provenance, retention of search and encode facts, and a fixed horizon across an interleaved append and scrub.

The release workload used 50,000 interleaved synthetic rows with the [History storage corpus](history-storage-workload.md), SQLite 3.54.1, schema 8, and 21 warm trials on Linux x86-64, Ryzen 5 5600X, and tmpfs. It included connection setup, both evidence queries, and typed decoding and filtering. These timings cover database reading and reconstruction on one host. Each native source had one audio stream and each translated conversion had two. The probe measures neither model accuracy nor desktop latency.

| Read | Median | P95 |
| --- | --- | --- |
| First page of up to 500 records | 35.6 ms | 38.0 ms |
| Full horizon of 10,000 records across 20 pages | 720.8 ms | 743.1 ms |

The full read belongs off the interaction path. The probe runs as a library test.

```bash
cargo test --release --locked -p crfty-engine --lib --features contract-test-fixture measure_estimation_horizon -- --ignored --test-threads=1 --nocapture
```
