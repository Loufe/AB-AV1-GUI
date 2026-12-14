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

Run the [Rust example](../../crates/crfty-engine/examples/estimation/main.rs) from the workspace root. This synthetic size fixture exercises training, abstention and exclusion. Its single validation work cannot pass the support gate.

```bash
fixtures=crates/crfty-engine/examples/estimation/fixtures
cargo run --locked -p crfty-engine --example estimation -- validation \
  "$fixtures/manifest.json" "$fixtures/validation.json"
```

Freeze one [manifest](../../crates/crfty-engine/examples/estimation/fixtures/manifest.json) per target and intended profile. Keep the evaluator revision, configuration and the mapping from opaque IDs to verified cohorts with the benchmark. Use only pseudonyms made of ASCII letters, digits, underscores and hyphens, starting with a letter or digit. A syntactically valid ID cannot prove independence, anonymity or comparable execution.

- Give each capture a unique `id`, a source `work`, a content `key`, an `executor` cohort and a `tools` cohort. Repeated content shares one key and one work. Different segments can have different keys within one work. Order captures by first request. Record the inclusive History sequence high-water mark in `horizon` at that request.
- List all retained observations in increasing sequence order, including ineligible rows. Mark provenance as `native` or `imported`. All rows consume space in the horizon. Only matched native training outcomes in the same executor and tool cohorts contribute rates.
- For `search_ms` or `encode_ms`, declare `stage_inputs` in order as `codec`, `width`, `height`, `duration_ms`. Set `basis` to source milliseconds and `carried` to zero. For `output_bytes`, replace `duration_ms` with `video_bytes`, `carried_bytes`. Set `basis` to source video bytes and `carried` to the pre-search estimate of copied bytes. Use a known codec (`H264`, `Hevc`, `Vp9` or `Av1`) and positive dimensions. Use `input: null` when evidence is incomplete. A labeled target with no input counts against coverage.

Keep [outcomes](../../crates/crfty-engine/examples/estimation/fixtures/validation.json) separate. Supply exactly one label for each training capture and each capture in the requested partition. Use `validation` during development. Only supply `holdout` and its outcomes after freezing the candidate. Leave the other partition's outcomes out of each file.

| Label | Meaning |
| --- | --- |
| `{"phase":{"sequence":6,"ms":300}}` | Qualified search or encode duration for the declared target. |
| `{"size":{"sequence":6,"total":600,"video":500}}` | Settled file bytes for scoring and measured output video bytes for fitting. |
| `{"excluded":"missing_streams"}` | No qualifying label. Other reasons are `missing_measurement`, `unverified_context` and `ineligible_outcome`. |

Each measurement must refer to a distinct later observation of the same work. The supplier must verify the phase, stream basis, work assignment, execution context and profile against the source evidence. Prepared labels rely on the supplier for those checks.
An optional `reference` on a prepared outcome carries either `{"size_bytes":697072}` or `{"foreground_encode_ms":240000}`. Use a positive paired prediction matching the declared target. The [video size pilot](estimation-size-pilot.md) replays public clips through this interface.

The JSON report separates executor and tool cohorts. It reports row counts and work-weighted coverage by ladder tier, includes the zero-coverage size baseline and scores the native kernel and ladder with the same inputs. Each represented work has equal weight within each error or calibration comparison. Coverage includes all labeled works. The paired bootstrap uses SplitMix64 and the reported seed. The gates describe the selected partition only. Validation results never qualify a model for release.

### Replay from native observations

For a closed benchmark database use the [History manifest](../../crates/crfty-engine/examples/estimation/fixtures/history-manifest.json) and [bindings](../../crates/crfty-engine/examples/estimation/fixtures/history-bindings.json) as templates. The example files describe the [synthetic conversion](../../crates/crfty-core/tests/fixtures/observations/native/valid/converted_live_after_fallback_and_decode_retry.json) recorded first in an empty database. The [integration test](../../crates/crfty-engine/examples/estimation/history/tests.rs) creates that database in a temporary directory.

```bash
cargo test --locked -p crfty-engine --example estimation history::tests
cargo run --locked -p crfty-engine --example estimation -- validation \
  manifest.json --history bindings.json benchmark-directory
```

Freeze the claim settings, execution groups and planned tool builds before fitting. For each training and selected capture, bind its ID to the terminal run ID and recording sequence. Use the native source content key with the colon replaced by a hyphen. Keep the original output key in the stream evidence. The reader uses one SQLite read transaction on the current schema and requests only those sequences and their children, at most 500 per query within the newest 10,000 raw records. SQLite may create transient write-ahead log files. An invalid join stops the replay. No path table or operational ledger contributes data.

- Record the independently verified executor group, actual tool revisions and constraint status per run. The operator must establish these from the executing environment. Use the run’s BLAKE2b executable fingerprint for ab-av1. Claimed revisions alone cannot verify FFmpeg or the loaded encoder. A missing verification, incompatible profile or conflicting execution group excludes the label. Restricted runs cannot supply foreground timing.
- The [History accessors](../HISTORY.md#eligibility-is-decided-once) supply each phase span and the matched conversion sizes. Supply packet sums for the selected video streams, bound to the source and settled output. The input sum must agree with the captured basis when available. Missing or inconsistent stream evidence excludes the size label. The pre-search model never receives a measured output, search prediction or realized runtime as a target feature.
- The report scores a paired search prediction in `post_search` separately from both pre-search methods. Size uses the settled file total. Encode time requires a foreground prediction. The reference has no role in training, support or acceptance gates. A null reference means no usable pair in the cohort.

The reader can reconstruct translated rows. Native replay excludes them from training and rejects them as native labels. A translated size prior still requires its own verified import set and paired comparison.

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

[Content research](history-content-evidence-research.md) reports sevenfold and fourteenfold spreads in search-predicted size among segments of a single work that share codec, dimensions, and frame rate. These are differences in search predictions, with no demonstrated relationship to the held-out error bounds above. The corpus confirms the need to group by source work and to gate pre-search size estimates on measured settled encodes.

[Runtime research](history-environment-runtime-research.md) documents why tools, profiles, host capacity, and stage availability matter. The current History shape leaves execution comparability and the video-stream basis unresolved for production estimation. No accuracy data is claimed from deterministic fixtures.

## Bounded storage reads

Estimation reads a fixed recent horizon in descending recording-sequence order. The first read captures the high-water mark. Each page advances over up to 500 raw observation rows even when none qualify. An indexed range for the associated audio stream and attempt rows restores each observation before the typed accessors admit evidence. Native time, size and prediction-pair facts and translated facts can all appear in the same pass. Profile compatibility and weighting happen after admission. Path rows and operational ledgers lie outside these queries. Appends beyond the high-water mark and path scrubs leave the remaining observations unchanged.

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
