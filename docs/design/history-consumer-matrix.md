# History consumer matrix

Status: working design note; the proposals below are recorded as decided in `docs/PLAN.md` (the metric tag as ADR-022), and parity rows await distillation into `docs/HISTORY.md`

## Purpose and boundary

This note records the V2-to-V3 consumer matrix for History and Statistics: each user-visible result, the evidence it requires, and the stage where that evidence becomes available. It restates the decided consumer floor, records the field dispositions that fall out, and derives the enriched import scope as their delta.

It selects no storage engine, designs no estimator (`docs/design/estimation.md`), sets no budgets (`docs/design/history-collection-budgets.md`), and leaves presentation to the [design guide](../../DESIGN.md#files-and-results). V2 facts are read from source on `main`; V3 facts are read from source on the current tree.

## Evidence labels

- **decided**: recorded in `docs/PLAN.md`, or a product decision restated here as its durable home.
- **read from source**: established by reading first-party code.
- **derived**: computed from cited facts, with the derivation stated.

## The decided consumer floor

Every V2 statistic survives as a V3 consumer, with richer evidence where collection allows (decided). The floor also names required evidence beyond survival: per-run CRF-search time, distinct first-seen and last-updated timestamps, the not-worthwhile reason, preset, bitrate, and per-stream audio evidence including bitrate (decided; the audio requirement realizes verdict E5).

Three floor items already stand (read from source): search time persists as the analyzing span in each run's `phase_spans`, preset is part of the `AnalysisProfile` keying every recorded analysis, and the not-worthwhile reason survives as the typed verdict below. The remaining items are the gaps in their own section.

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
| Audio, Bitrate | per-stream audio metadata, duration, and size | Scan | `VideoMeta` in operational state |
| Input, Output, Reduction | observed sizes with measured sizes preferred for display, and both sizes required for a reduction | Terminal or import | Input and Output columns, Change order in the History reader |
| VMAF, CRF | native search evidence or translated quality values in their recorded metric | Terminal or import | Details |

Failed, stopped, and incomplete rows are hidden by default. Their counts appear in the operational run summary independently of Statistics file aggregates.

With per-stream audio bitrates available, the video-stream rate is the remainder of container bytes over duration. This is the E5 size basis (derived).

## Rows retained for estimation

Estimation consumers and prediction goals are owned by `docs/design/estimation.md`; this matrix records only the evidence rows History retains for them.

| Consumer | Required evidence | Stage |
| --- | --- | --- |
| Time cohorts | matched phase duration and prepared source codec, dimensions, and duration from a native rate sample. Deliberately throttled samples stay out of unthrottled cohorts | Terminal |
| E5 size basis | settled sizes; per-stream audio bitrate and duration | Terminal, Scan |
| Evaluation backtest | retained prediction and measurement pairs, never reconciled | Search, Terminal |
| E4 cold-start prior | translated observations' imported facts, tagged VMAF, in the toolchain-unversioned class | Import |

## Surfaces that are not History consumers

The V2 completion summary dialog reads a per-run in-memory session accumulator, never the store, so V3 owes History no reconstruction of it (read from source).

The V2 queue operation column and skip breakdown read current freshness-checked evidence in V3, never History rows (`docs/HISTORY.md`).

## Fields the durable model does not yet hold

**Per-stream audio bitrate (decided).** `AudioStreamMeta` holds codec and channels today (read from source). The floor and E5 require bitrate per stream. It arrives by extending the field list of the single ffprobe call Basic Scan already makes, adding no process and no file read, and stays absent where the container omits it. The scan's `-show_entries` allowlist excludes bitrate today, so the fetch list grows while the invocation count does not (read from source).

**First-observed and last-updated (decided).** No durable type carries either; `Verdict.decided_at` and run timestamps exist (read from source). The content record gains a first-observed stamp folded once at its first `MediaObserved` and never overwritten, and a last-updated stamp refreshed by any fold that changes the record. The stamps must live on the record: compaction folds the journal into one snapshot line, so replay-derived stamps do not survive it (read from source). V2's writers disagreed with each other here, so there is no intentional V2 semantic to preserve (read from source).

## Metric-tagged quality evidence

**Read from source.** `QualityTarget` and `QualityScore` are bare values in the metric their record names once: the analysis profile, a verdict, or a native observation. V2-origin evidence is VMAF by origin. Targets retain whole-point values and VMAF scores retain hundredths; Statistics returns normalized spreads per metric. The pinned interface exposes a `min_xpsnr` argument the adapter sets to none, telemetry classifies XPSNR sample work, and a search runs under exactly one quality flag.

**Implemented (ADR-022).** VMAF is the sole metric variant. The metric joins the analysis identity as a profile field, extending the ADR-007 precedent of pinning decode mode there, so a record cannot mix metrics. Not-worthwhile application compares metrics, and unknown metrics cannot enter the request or evidence types. Statistics groups scores by metric, and imported V2 evidence is VMAF by origin. Pre-release journals require a fresh data directory; released History upgrade policy remains as defined in the [History contract](../HISTORY.md#release-upgrades).

## The not-worthwhile row

**Read from source.** V2 persisted a free-text `skip_reason`; the typed verdict carrying the requested target and fallback floor supersedes it. The user-facing explanation composes from the highest-saving attempt's measurement and reads the live run today.

**Decided.** The verdict embeds that highest-saving measurement, metric-tagged, so any future run pruning keeps its explanation. The embedded value is a prediction and stays typed as one, per the prediction and measurement rule in `docs/HISTORY.md`.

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

Import v1 carries the V2 record key, status, sizes, codec, dimensions, duration, encode time, CRF, VMAF, targets, and the record's last update (read from source). V2 records hold more than the importer keeps (read from source on `main`).

The enriched scope is the delta between the floor above and import v1 (derived, decided). It adds per-run CRF-search time, first-seen, per-stream audio evidence including bitrate, and the recorded video bitrate, an observation the view derivation cannot reconstruct where audio evidence is missing. Imported quality takes its VMAF units from the import origin. Preset is deliberately not carried: E4 records that the effective preset cannot be established after the fact, which is why imported evidence sits in a toolchain-unversioned class.

## Open decisions

- Which folds refresh the last-updated stamp.
- How statistics spreads render when a second metric first appears.

## Distillation

Parity rows recording settled behaviour move into `docs/HISTORY.md`, frozen proposals land in `docs/PLAN.md` with an ADR for the metric-tagged schema, and this note is deleted when the freeze lands.
