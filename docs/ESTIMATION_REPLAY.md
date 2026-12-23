# Replay historical estimates offline

Use the [Rust example](../crates/crfty-engine/examples/estimation/main.rs) to check a benchmark before fitting and to compare estimates against measured outcomes. The app does not run this evaluator.

## Try the public size pilot

Run these commands from the workspace root. The fixtures include all required measurements.

```bash
fixtures=crates/crfty-engine/examples/estimation/fixtures
cargo run --locked -p crfty-engine --example estimation -- audit \
  "$fixtures/pilot-manifest.json"
cargo run --locked -p crfty-engine --example estimation -- validation \
  "$fixtures/pilot-manifest.json" "$fixtures/pilot-validation.json"
```

The audit counts six training keys from just two works, one validation work and no holdout works. Validation reports one `wide_interval` abstention. The measured file has a valid label, but the training rates vary too much to predict its size.

For the [14-work size pilot](design/ugc-size-pilot.md), replace `pilot-manifest.json` and `pilot-validation.json` with `ugc-manifest.json` and `ugc-validation.json`. The [post-search comparison](design/ugc-search-comparison.md) also uses the measured window features, which are unavailable before search. The [source roster](design/ugc-source-works.md) records the unmeasured candidates separately.

## Prepare the manifest

Freeze one [manifest](../crates/crfty-engine/examples/estimation/fixtures/manifest.json) per target and intended profile. Keep the evaluator revision, configuration and the mapping from opaque IDs to verified cohorts with the benchmark. Use only pseudonyms made of ASCII letters, digits, underscores and hyphens, starting with a letter or digit. A syntactically valid ID cannot prove independence, anonymity or comparable execution.

- Give each capture a unique `id`, a source `work`, a content `key`, an `executor` cohort and a `tools` cohort. Repeated content shares one key and one work. Different segments can have different keys within one work. Order captures by first request. Record the inclusive History sequence high-water mark in `horizon` at that request.
- List all retained observations in increasing sequence order, including ineligible rows. Mark provenance as `native` or `imported`. All rows consume space in the horizon. Only matched native training outcomes in the same executor and tool cohorts contribute rates.
- For `search_ms` or `encode_ms`, declare `stage_inputs` in order as `codec`, `width`, `height`, `duration_ms`. Set `basis` to source milliseconds and `carried` to zero. For `output_bytes`, replace `duration_ms` with `video_bytes`, `carried_bytes`. Set `basis` to source video bytes and `carried` to the pre-search estimate of copied bytes. Use a known codec (`H264`, `Hevc`, `Vp9` or `Av1`) and positive dimensions. Use `input: null` when evidence is incomplete. A labeled target with no input counts against coverage.

## Check the split before opening outcomes

Pass one or more manifests to `audit`. It reads only those files. Across all supplied manifests a content key must refer to the same source work. Check that related segments share a work ID even when their keys differ. The evaluator cannot infer that relationship.

Each executor and tool group needs at least 40 distinct holdout works, including 30 with inputs. The two counts in `holdout_shortfall` give independent lower bounds. `labeled_works` assumes every captured work gets a qualifying label. `overlap_works` assumes both methods predict every work with inputs. A single new work can reduce both gaps. The public pilot lacks all 40, including the 30 needed for overlap.

If `meets_holdout_capture_minimum` is false, fill the gaps before opening the holdout. A true result still requires qualifying labels, training support, overlapping predictions and the [accuracy and coverage checks](design/estimation.md#metrics-and-acceptance).

Save each `benchmarks[].manifest_blake2b_256` with the frozen configuration. For either replay mode, insert `--expect-manifest DIGEST` immediately after the manifest filename. The evaluator compares the lowercase BLAKE2b-256 digest of the exact file bytes. Before opening outcomes or History bindings, both replay modes validate the manifest and require at least one capture in the requested partition. A small partition can still serve as a pilot. Even a line ending change matters. Preserve the evaluator revision, outcomes, bindings and tool builds separately. The digest covers only the manifest.

## Collect matched inputs across environments

Use the [paired synthetic manifest](../crates/crfty-engine/examples/estimation/fixtures/paired-manifest.json) to check a second execution group against the first. Keep each database's own observation sequences and capture horizons.

```bash
fixtures=crates/crfty-engine/examples/estimation/fixtures
cargo run --locked -p crfty-engine --example estimation -- audit \
  "$fixtures/manifest.json" "$fixtures/paired-manifest.json"
```

`matched_inputs` compares distinct executor and tool combinations for the same target and profile. Manifest numbers start at one in command order. For each split, the audit compares keys present in both groups. They must refer to the same work.

- `missing_input_keys` counts shared keys with no complete input in at least one group.
- `conflicting_input_keys` counts shared keys with complete inputs in both groups that disagree across groups or among repeats. Check the source and measurement procedure before using these keys.
- `content_keys` counts the remaining shared keys. Every complete input for such a key agrees. A missing repeat supplies no evidence. `works` counts distinct works among the matches.

The fixtures share one training work and two validation keys from a single work. The second group lacks the holdout input, so the audit reports one missing key and no holdout matches. These pairs describe input coverage across environments. The scoring overlap compares methods within one group.

For a measured corpus, use the following procedure. The [corpus protocol](design/corpus-measurement.md) applies it to the public roster.

1. Freeze the work mapping before measuring outcomes. Include static, moving and grainy footage at 1080p and 4K. Keep related renditions together. Verify whole-file checksums independently on each executor before assigning the same key. The [History content key](adr/019-key-durable-facts-by-sampled-content-identity.md) samples large files. Preserve missing inputs as `null`.
2. Record the intended profile and [independently verified execution groups](design/history-environment-runtime-research.md) for each target. To isolate a tool change, repeat the same material on one executor. To isolate an executor change, hold the tool group fixed. Changing both tests only the combined effect.
3. Audit the manifests together. Compare paired counts with the intended inputs for each split. Retain enough earlier training evidence for the [candidate](ESTIMATION.md#candidate-and-evidence-gate) in each group. Never pool groups to clear a shortfall.
4. Freeze the audited files and evaluator revision. Keep [window measurements](design/history-content-evidence-research.md#public-video-window-checks) separate from pre-search inputs. For each paired window compare the ordered decoded frame hashes against the retained sample on each executor and across executors. Record missing or differing sequences as unpaired. Include repeated requests in [collection cost](design/history-collection-budgets.md) even when they produce identical pictures.

## Supply prepared measurements

Choose one evidence source per replay. The pilot uses prepared measurements. To replay from a benchmark database instead, skip to [native observations](#replay-native-observations).

Keep [outcomes](../crates/crfty-engine/examples/estimation/fixtures/validation.json) separate. Supply exactly one label for each training capture and each capture in the requested partition. Use `validation` during development. Only supply `holdout` and its outcomes after freezing the candidate. Leave the other partition's outcomes out of each file.

| Label | Meaning |
| --- | --- |
| `{"phase":{"sequence":6,"ms":300}}` | Qualified search or encode duration for the declared target. |
| `{"size":{"sequence":6,"total":600,"video":500}}` | Settled file bytes for scoring and measured output video bytes for fitting. |
| `{"excluded":"missing_streams"}` | No qualifying label. Other reasons are `missing_measurement`, `unverified_context` and `ineligible_outcome`. |

Each measurement must refer to a distinct later observation of the same work. The supplier must verify the phase, stream basis, work assignment, execution context and profile against the source evidence. Prepared labels rely on the supplier for those checks.

An optional `reference` on a prepared outcome carries either `{"size_bytes":697072}` or `{"foreground_encode_ms":240000}`. Use a positive paired prediction matching the declared target. The [video size pilot](design/estimation-size-pilot.md) replays public clips through this interface.

For prepared `output_bytes`, append `--neighbours EVIDENCE` to score candidates that use finished search trials or window content. The evidence file holds one row for every training capture and every capture in the requested partition, such as `{"id":"c1","trial":{"crf":30.5,"predicted_percent":21.4},"window":{"si_mean":61.2,"mafd_mean":0.8}}`. Use `null` for a missing trial or an unmatched window. Each work needs exactly one capture per group. The [corpus protocol](design/corpus-measurement.md#predictions-and-scoring) defines the candidates.

## Replay native observations

For a closed benchmark database, use the [History manifest](../crates/crfty-engine/examples/estimation/fixtures/history-manifest.json) and [bindings](../crates/crfty-engine/examples/estimation/fixtures/history-bindings.json) as templates. The example files describe the [synthetic conversion](../crates/crfty-core/tests/fixtures/observations/native/valid/converted_live_after_fallback_and_decode_retry.json) recorded first in an empty database. Revision strings in the fixtures stand in for verified builds. The [integration test](../crates/crfty-engine/examples/estimation/history/tests.rs) creates that database in a temporary directory.

Run `cargo test --locked -p crfty-engine --example estimation history::tests` to check the synthetic example. The test removes its temporary database. For a separate benchmark, substitute your own manifest, bindings and database directory.

```bash
cargo run --locked -p crfty-engine --example estimation -- validation \
  manifest.json --history bindings.json benchmark-directory
```

Freeze the claim settings, execution groups and planned tool builds before fitting. For each training and selected capture, bind its ID to the terminal run ID and recording sequence. Use the native source content key with the colon replaced by a hyphen. Keep the original output key in the stream evidence. The reader uses one SQLite read transaction on the current schema and requests only those sequences and their children, at most 500 per query within the newest 10,000 raw records. SQLite may create transient write-ahead log files. An invalid join stops the replay. No path table or operational ledger contributes data.

- Record the independently verified executor group, actual tool revisions and constraint status per run. The operator must establish these from the executing environment. Use the run’s BLAKE2b executable fingerprint for ab-av1. Claimed revisions alone cannot verify FFmpeg or the loaded encoder. A [probe token](adr/007-pin-decode-mode-in-analysis-identity.md#tool-evidence) can appear in a claim. Supplying it as the executed encoder excludes the label and its post-search reference, even if the tool group repeats the same token. A missing verification, incompatible profile or conflicting execution group excludes the label. Restricted runs cannot supply foreground timing.
- A measured search must match the job claim and agree with the run’s throttle status. When the search span is absent, a recovered or reused analysis can still support size or encode time. A reused result must match the profile and either meet the requested target or repeat the same fallback request. A foreground encode can reuse a restricted search. Its restricted prediction cannot serve as a foreground reference.
- Hardware decoding must be allowed for the codec and preference. A live encode must use the successful search decoder or retry in software.
- The [History accessors](HISTORY.md#eligibility-is-decided-once) supply each phase span and the matched conversion sizes. Supply packet sums for the selected video streams, bound to the source and settled output. The input sum must agree with the captured basis when available. Missing or inconsistent stream evidence excludes the size label. The pre-search model never receives a measured output, search prediction or realized runtime as a target feature.
- The report scores a paired search prediction in `post_search` separately from both pre-search methods. Size uses the settled file total. Encode time requires a foreground prediction. The reference has no role in training, support or acceptance gates. A null reference means no usable pair in the cohort.

The reader can reconstruct translated rows. Native replay excludes them from training and rejects them as native labels. A translated size prior still requires its own verified import set and paired comparison.

## Interpret the report

The JSON report separates executor and tool cohorts. It reports row counts and work-weighted coverage for each ladder tier in use, includes the zero-coverage size baseline and scores the native kernel and ladder with the same inputs. Each represented work has equal weight within each error or calibration comparison. Coverage includes all labeled works. The paired bootstrap uses SplitMix64 and the reported seed. The gates describe the selected partition only. Validation results never qualify a model for release.

The `excluded` counts describe unusable labels in the selected partition. Training exclusions contribute no rates and stay outside these counts. The `abstentions` counts explain why the kernel withheld a prediction for a labeled target. Those targets stay in the coverage denominator.

| Abstention | Cause |
| --- | --- |
| `missing_input` | The capture lacks complete pre-search inputs. |
| `insufficient_matching_keys` | Fewer than five distinct keys with positive weight match the codec. |
| `low_effective_support` | The weights concentrate support on fewer than five effective keys. |
| `unavailable_quantile` | The weighted distribution could not supply all three quantiles. |
| `wide_interval` | The 90th percentile rate exceeds four times the 10th percentile rate. |
