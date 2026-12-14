# History consumer matrix

The [History contract](../HISTORY.md) defines the stored evidence and aggregate rules.

## Purpose and boundary

This note records the V2-to-V3 consumer matrix for History and Statistics: each user-visible result, the evidence it requires, and the stage where that evidence becomes available. It restates the decided consumer floor, records the field dispositions that fall out, and derives the enriched import scope as their delta.

It selects no storage engine, designs no estimator (`docs/design/estimation.md`), sets no budgets (`docs/design/history-collection-budgets.md`), and leaves presentation to the [design guide](../../DESIGN.md#files-and-results). V2 facts are read from source on `main`; V3 facts are read from source on the current tree.

## Evidence labels

- **decided**: recorded in `docs/PLAN.md`, or a product decision restated here as its durable home.
- **read from source**: established by reading first-party code.
- **derived**: computed from cited facts, with the derivation stated.

## The decided consumer floor

Every V2 statistic survives as a V3 consumer, with richer evidence where collection allows (decided). The floor also names required evidence beyond survival: per-run CRF-search time, distinct first-seen and last-updated timestamps, the not-worthwhile reason, preset, bitrate, and per-stream audio evidence including bitrate (decided; the audio requirement realizes verdict E5).

A native analysis records its profile including preset. The analyzing phase supplies search time. The content record carries timestamps and its standing verdict.

## Availability stages

Evidence enters durable state at four fold events, and each matrix row names the earliest stage its evidence exists (read from source).

| Stage | Fold event | V2 equivalent |
| --- | --- | --- |
| Scan | `MediaObserved` writes `VideoMeta` onto the content record | SCANNED |
| Search | `AnalysisRecorded` files an `AnalysisResult` under its profile and target | ANALYZED |
| Terminal | `ItemFinished` writes the verdict, run outcome, and phase spans | CONVERTED, NOT_WORTHWHILE |
| Import | Translated observations keyed by V2 record key | `HistoryChanged` after committed inserts |

Scanned-only content and skipped runs get no History entry, and queue eligibility and analysis reuse never read History (`docs/HISTORY.md`).

## Statistics parity

Read from source: every V2 Statistics aggregate has a wired V3 home in `StatisticsPayload`, computed in `crfty-core/src/projection.rs` and rendered by the Statistics view.

| V2 result (`src/gui/tabs/statistics_tab.py`) | Required evidence | Stage | V3 home |
| --- | --- | --- | --- |
| Total files converted | the latest decisive observation per content, counted when converted | Terminal | `converted_files` |
| Average, min, max VMAF | matched search score and its metric on a converted fact | Terminal | `quality` spread per metric |
| Average, min, max CRF | matched search CRF on a converted fact | Terminal | `crf` spread |
| Average, min, max size reduction | measured size pair on a converted fact | Terminal | `reduction_percent` spread |
| Size reduction histogram | measured size pair on a converted fact | Terminal | `reduction_bins` |
| Total output-size reduction | measured size pair on a converted fact | Terminal | `total_reduction_bytes` |
| Throughput in gigabytes per hour | measured size pair and positive qualified encode time on the same converted fact, plus independently qualified search time | Terminal | `gigabytes_per_hour` |
| Source codec distribution | source codec frozen at preparation on a converted fact | Terminal | `codecs` |
| Cumulative output-size reduction by day | measured size pair and finish instant on a converted fact | Terminal | `cumulative_reduction` |
| History range | known finish instants on converted facts | Terminal | `first_epoch_day`, `last_epoch_day` |

V3 exceeds the floor with aggregates V2 never had: remux size reduction, grew count, the not-worthwhile count, and terminal run totals including stopped, skipped, and failed (read from source).

Two semantics differ deliberately. V2 keyed its date axis on `first_seen`, which its own worker overwrote on every terminal write, so the values coincided with conversion dates by accident (read from source). V3 keys on the terminal timestamp, keeping the intentional semantic. A converted fact missing either size still counts as converted while contributing nothing to output-size reduction, because absence and zero are different claims (`docs/HISTORY.md`).

## History browsing parity

The V3 History view shows one row per observation and includes encode time and file actions in its details. The table maps V2 columns to the evidence V3 History uses today.

| V2 column (`src/gui/tabs/history_tab.py`) | Required evidence | Stage | V3 home |
| --- | --- | --- | --- |
| Name | source path from the separate path row | Terminal or import | Source column |
| Date | native finish instant or translated update instant | Terminal or import | Date column |
| Status | observation outcome | Terminal or import | Status column |
| Resolution, Codec, Duration | prepared source facts or translated source metadata | Terminal or import | Codec column and details |
| Audio, Bitrate | per-stream audio metadata, duration, and size | Scan | Prepared source and imported source facts |
| Input, Output, Reduction | observed sizes with measured sizes preferred for display, and both sizes required for a reduction | Terminal or import | Input and Output columns, Change order in the History reader |
| VMAF, CRF | native search evidence or translated quality values in their recorded metric | Terminal or import | Details |

Failed, stopped, and incomplete rows are hidden by default. Their counts appear in the operational run summary independently of Statistics file aggregates.

Audio bitrate alone cannot establish [video-stream bytes](../ESTIMATION.md). Other streams and container overhead must also be accounted for.

## Rows retained for estimation

Estimation consumers and prediction goals are owned by `docs/design/estimation.md`; this matrix records only the evidence rows History retains for them.

| Consumer | Required evidence | Stage |
| --- | --- | --- |
| Time cohorts | matched phase duration and prepared source codec, dimensions, and duration from a native rate sample. Deliberately throttled samples stay out of unthrottled cohorts | Terminal |
| E5 size basis | verified video-stream bytes and carried bytes | Terminal, Scan |
| Evaluation backtest | retained prediction and measurement pairs, never reconciled | Search, Terminal |
| E4 cold-start prior | translated observations' imported facts, tagged VMAF, in the toolchain-unversioned class | Import |

## Surfaces that are not History consumers

The V2 completion summary dialog reads a per-run in-memory session accumulator, never the store, so V3 owes History no reconstruction of it (read from source).

The V2 queue operation column and skip breakdown read current freshness-checked evidence in V3, never History rows (`docs/HISTORY.md`).

## Metric-tagged quality evidence

**Read from source.** `QualityTarget` and `QualityScore` are bare values in the metric their record names once: the analysis profile, a verdict, or a native observation. V2-origin evidence is VMAF by origin. Targets retain whole-point values and VMAF scores retain hundredths; Statistics returns normalized spreads per metric. The pinned interface exposes a `min_xpsnr` argument the adapter sets to none, telemetry classifies XPSNR sample work, and a search runs under exactly one quality flag.

**Implemented (ADR-022).** VMAF is the sole metric variant. The metric joins the analysis identity as a profile field, extending the ADR-007 precedent of pinning decode mode there, so a record cannot mix metrics. Not-worthwhile application compares metrics, and unknown metrics cannot enter the request or evidence types. Statistics groups scores by metric, and imported V2 evidence is VMAF by origin. Pre-release journals require a fresh data directory; released History upgrade policy remains as defined in the [History contract](../HISTORY.md#release-upgrades).

## The not-worthwhile row

The standing verdict keeps the smallest predicted size measurement available from the fallback attempts. The History inspector explains the rejected search using the same selection rule on the full attempt list.

## Field dispositions

A field is a free option when the stage's existing probe invocation can return it without added I/O, it is observed rather than inferred, and it is identity-free; such a field may ship with a speculative browsing or statistics consumer (decided). Inferred facts rot unread: V2 recorded `output_audio_codec` by inference from a dead setting, wrongly on most records, and no consumer existed to notice (read from source).

| V2 field | Disposition (decided) |
| --- | --- |
| `filename_hash` | superseded by the sampled content key (ADR-019) |
| `predicted_output_size` | superseded by `SearchMeasurement.predicted_size` |
| `vmaf_target_attempted`, `vmaf_target_used` | superseded by the recorded requested and successful targets |
| `skip_reason` | superseded by the typed not-worthwhile verdict above |
| `estimated_reduction_percent`, `estimated_from_similar` | not evidence; estimates are recomputed projections, never stored |
| `output_audio_codec` | observed, never inferred: the converted output's own observed metadata is the truth |
| audio `channels` | already collected |
| audio `sample_rate`, `language` | collected: free, observed, identity-safe; export coarsening decides what leaves the machine (B4) |
| audio `title` | rejected: free-text container metadata carries the work identity that scrub and pseudonymity close |

## Enriched import

The [exchange](../HISTORY_IMPORT.md) preserves the recorded V2 source fields. The V2 reader takes `bitrate_kbps` from the container format. This rate describes the whole file. It cannot substitute for video-stream bitrate. Quality is VMAF by origin under ADR-022. Tool revisions and effective preset remain unknown.
