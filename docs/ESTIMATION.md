# Estimation

Estimation predicts the time and output size of work that has yet to run. [History](HISTORY.md) supplies observations through typed accessors. Current-file evidence alone controls analysis reuse, applicability, and queue eligibility.

## What users see

An applicable search supplies its own predicted size. The foreground timing projection also requires a positive encode-time prediction from an unrestricted search. The Analysis view labels these values as predictions. They remain available on a fresh installation and while historical estimates are unavailable. Encode time covers encoding, so it cannot stand for the time to search, encode, and settle an output.

Historical estimates require the evidence and evaluation gates below. A supported estimate is a single point, rendered with the estimates treatment in the [design guide](../DESIGN.md#files-and-results). An unsupported value shows a dash. This includes cold starts and requests outside the supported cohorts. Historical points have no per-file accuracy guarantee. A folder estimate covers the named members with estimates and is absent for the full folder if any member lacks one. Queue totals also need estimates for the phases required by each job. Aggregating many files does not offset missing evidence.

Pre-run time describes a phase before execution. Live ETA supersedes the pre-run estimate for the active phase once measured progress can support it. During the live warm-up the remaining time is absent. The two numbers may differ because the live ETA incorporates current throughput. Each uses its own evidence and neither adjusts the other.

## Historical evidence

History owns admission through its [observation accessors](HISTORY.md#eligibility-is-decided-once). Estimation weights the facts those accessors yield. Missing provenance, a requested profile outside the qualified cohort, or insufficient support leaves an estimate absent. The same stage and execution context govern fitting, evaluation, and serving.

| Target | What enters the estimate |
| --- | --- |
| Search time | A positive, matched native search phase over a known source duration. An analyzed-only run can qualify. |
| Encode time | A positive, matched native encode phase over a known source duration. |
| Pre-search size | A matched, measured conversion with enough stream evidence to fit and apply a video-stream ratio. A remux supplies no encode ratio. |

Timing cohorts distinguish deliberately throttled runs and use zero weight for them in an unthrottled estimate. They require comparable execution environments, tool revisions, and phase profiles. A local or remote label, a slot number, or an OS and architecture pair cannot establish equivalent throughput. A version inferred from another executable cannot verify the tool that performed the work. Unknown or conflicting provenance has zero native timing weight. A supported phase's measured total includes any retries allowed by its intended policy. Terminal evidence can qualify historical runs. A prediction uses only information available at its own stage.

Size fitting and application both use video-stream bytes. The estimate adds back the bytes carried by the chosen stream-copy policy. A bitrate and duration-derived audio size is an estimator input and remains distinct from a byte measurement. Size stays absent wherever the stream basis is unknown, including files whose non-video streams cannot be accounted for within a validated policy. The current History and Basic Scan contracts lack that basis for a supported pre-search size estimate. Whole-file reduction ratios therefore stay out of the historical size model.

Translated V2 records remain in a separate, toolchain-unversioned quality class. A translated fact may act as a down-weighted size prior when its evidence supports the same validated stream basis. It cannot supply native support or native timing. An installation with only unqualified imports has no historical estimate.

## Candidate and evidence gate

The candidate is a kernel-weighted quantile estimator. It uses phase milliseconds per source millisecond for time and output video bytes per input video byte for size. It predicts with the weighted median. The preliminary support rules below are fixed for evaluation. They do not establish that an estimate is accurate.

- Begin with the newest 10,000 retained observations at a fixed History recording high-water mark. Request them in pages of at most 500. Read once per estimation batch on a worker. Use the same horizon in the evaluation. Source and execution data must be known and valid at the requested stage.
- Require compatible intended phase profiles. Timing also requires verified comparable execution environments and executed tool revisions. Size requires comparable quality metric, target policy, encoder behaviour, and stream-copy policy. Historical completed settings may qualify a training observation only if its intended cohort could also be identified at prediction time.
- Let the resolution distance be the absolute base-2 log ratio of positive oriented pixel counts. Resolution weight is `max(0, 1 - distance)`. Codec weight is 1 for the same codec and 0.25 for a different known codec. An unknown codec or resolution gets zero weight. Multiply the weights. Split a source key's weight proportionally among its observations if their combined weight exceeds the largest weight any one observation from the key would receive.
- Require at least five distinct native content keys that match the codec and have positive weight. Require native effective sample size `(sum(w))² / sum(w²)` of at least five, using each key's combined weight. Also require the candidate's P10 through P90 interval to span at most a factor of four. All weights and ratios must be positive and finite where used.
- A qualifying translated size prior gets at most one quarter of the corresponding native kernel weight per key. Its total weight is capped at `native_weight × 0.25 × max(0, (12 - native_effective_size) / 7)`. Imports never count toward the native support gate. Evaluate the prior against the same candidate with imports off before enabling it.

The [offline replay](ESTIMATION_REPLAY.md) accepts prepared evidence or [native History bindings](ESTIMATION_REPLAY.md#replay-native-observations). The [evaluation protocol](design/estimation.md#evaluation-protocol) is the release gate for each historical target and supported execution cohort. An untested or failing cohort stays absent. Search predictions and live ETA remain independently usable.

The [measured results](design/estimation.md#evidence-available-today) explain why pre-search size estimates remain unavailable and why the app keeps ab-av1's projection unchanged after search.

## Verdict register

| Verdict | Durable rule |
| --- | --- |
| E1 | Evidence or absence. A constant cannot stand in for History. |
| E2 | Point estimates with stage and provenance made clear in the presentation. |
| E3 | The kernel-weighted quantile candidate is the first model evaluated for release. |
| E4 | A down-weighted toolchain-unversioned V2 prior can augment native size evidence. |
| E5 | Size learns and applies a video-stream ratio with carried non-video bytes. |
