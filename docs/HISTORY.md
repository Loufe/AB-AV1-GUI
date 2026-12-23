# History

History is the durable record of what conversion work actually happened, and the evidence that Statistics and estimates are computed from.

The engine writes native terminal observations alongside operational state in SQLite. The desktop reads these observations in bounded pages. [History storage](design/history-storage.md) describes the database and recovery behaviour.

[Source continuity](design/source-continuity.md) gates reusable search evidence and successful output settlement. Source conflicts produce failed runs. History leaves their input and output sizes absent, and Queue exposes any verified artifact retained by settlement.

## Source evidence

The first media observation sets both timestamps on the content record. A metadata change, a recorded analysis or a decisive verdict updates the last timestamp. A path-only rebind, a cache hit and an unsuccessful terminal without new evidence leave both timestamps alone. Compaction preserves both wall-clock readings in event order even if the clock moves backward. Run durations use a monotonic clock.

The existing ffprobe call reads audio streams in source order. Each stream can carry a codec, channels, sample rate, bitrate and language code. The prepared job freezes those facts for its History observation. Later scans cannot rewrite them. Titles and arbitrary tags stay out of History. The database stores audio, search attempts and search trials as ordered child rows and checks their counts on read.

A not-worthwhile verdict retains the smallest predicted output among the available last measurements of its fallback attempts. No measurement means no prediction. The run retains all attempts. Neither a prediction nor an audio bitrate establishes measured video bytes.

The [V2 exchange](HISTORY_IMPORT.md) preserves reported container bitrate, audio streams, search duration and source timestamps where available. The imported cohort includes recorded search time in converted processing totals. Throughput still requires a size pair and a positive encode duration for that same conversion. An imported first-seen timestamp cannot establish when a run began.

## History reports outcomes; it does not decide them

A History entry describes work that reached a terminal outcome: a conversion, a remux, a not-worthwhile judgment, a completed analysis, or a failed, stopped, or incomplete run. Content that was only scanned has nothing to report and gets no entry. A skipped run decided nothing and gets no entry either; its reason belongs to the queue item that was skipped.

Each History row is one recorded observation, so repeated runs of a source can appear separately. Statistics reads the recorded native measurements directly and shows translated observations separately under ADR-025. Both remain available when the engine cannot replay the queue.

Facts flow one way. The analysis level a file stands at, the analysis it may reuse, and its eligibility for the queue are all decided from current freshness-checked evidence about the file on disk, never from History:

- Analysis level is split at the type level. An Analysis row's `AnalysisRowStatus` reports `applicable`, meaning what a claim would actually reuse under the current tools and execution settings, alongside `historical`, meaning the highest tier known to have been reached. Historical achievement raises only `historical` (`docs/ANALYSIS.md`, Row contract).
- A historical analysis is not a reusable analysis. Analysis identity is profile-exact per ADR-007, pin decode mode in analysis identity, so only a native search recorded under a permitted profile can be selected for reuse. An imported Analyzed fact is display-only and never enters `FileRecord.analyses`.
- Queue eligibility reads the path binding, the live destructive identity, timestamp reliability, and the standing verdict, per ADR-013, filter queue adds at enqueue. It consults neither History rows nor Statistics.

Estimation is the one sanctioned consumer in the other direction: completed phase spans and settled sizes feed the cohorts behind size and time predictions. It reads History and never writes to it; its model, evidence seam, and open questions are in `docs/design/estimation.md`.

[V2 imports](HISTORY_IMPORT.md) remain independent of live files. Matching paths do not establish identity or change native standing.

## One immutable observation per terminal run or imported record

The unit of History is the observation, fixed by ADR-024 and implemented as `crfty_core::Observation`. A native observation describes one run that reached a terminal outcome and is identified by its run identifier, which is never reused. A translated observation describes one imported V2 record and is identified by its origin record key (ADR-025). A native observation names at most one source by content key. Once recorded, no observation changes: a retry, a changed source, or a later success on the same file is a new native observation. Core derives native observations from the run and output ledgers and captures them at reportable terminals. SQLite persists both observation variants. The desktop browses both kinds of observation.

Each outcome carries only the evidence it can honestly hold. Everything below is typed, and a shape outside this table does not deserialize. The table describes native observations; translated observations are sparser and are described under the logical model.

| Outcome | Always present | Present when known |
| --- | --- | --- |
| Analyzed | Search evidence: the analysis with its predictions | Search duration |
| Converted | Search evidence and encode evidence; a live encode carries both sizes and its decode mode | Encode duration, recovered sizes, output content key |
| Remuxed | Remux evidence; a live remux carries both sizes | Recovered sizes, output content key |
| Not worthwhile | Requested target, floor, step and at least one fallback attempt | Search duration and each attempt's last measurement |
| Failed | Typed failure kind, including whether panic cleanup failed | |
| Stopped, Incomplete | Nothing beyond the run facts | |

Every native observation carries its operation, the toolchain revisions of its execution profile, and whether the application deliberately throttled the run. A remote assignment also records its slot number, operating system and processor architecture. These facts survive path scrubbing. The slot number identifies a registration within one server lifetime and cannot identify a machine across restarts. When the source was identified, it also carries the source's content key and media facts. Start and finish instants are optional, and an unknown instant stays unknown rather than being filled in from another clock.

`ObservedOutcome::Failed` retains a typed failure kind. Free-form messages and process diagnostics remain in the operational failure. History can scrub the separate path rows without rewriting observations.

Preparation freezes the source key and media facts together on the run. Later scans and content-record updates cannot change them. Start and finish instants preserve wall-clock readings exactly, including a finish reading earlier than the start after a clock adjustment. Elapsed durations come from monotonic phase measurements, never subtraction of those instants.

Three different things are called attempts, and the contract keeps them apart. Quality-target fallback attempts belong to one run's search. The analysis lists the targets that failed under the decode mode it kept, and a not-worthwhile outcome lists every such attempt. The [search trials](#search-trials) also hold the attempts a software restart superseded. The hardware-to-software decode retry belongs to the encode: the live measurement records the decode mode the encode actually ran with, which the search profile may not match. A queue retry mints a new run and therefore a new native observation; lineage is derived from the content key and run order and never stored.

A file's standing is the latest decisive native observation for its content, where converted, remuxed, and not-worthwhile outcomes decide and the others do not. Standing is computed on request and never written back. Aggregates that count files dedupe decisive observations by content key, because one file may honestly hold several conversions after its source changed.

### Search trials

A run that performs a quality search keeps every trial the search completed, whatever the run's outcome. `crfty_core::RunTrials` names the quality metric once and lists the search attempts in the order they ran. Each attempt holds its quality target, the decode mode it ran with, its trials in completion order and a terminal. A trial holds the CRF, score, predicted size, percentage and duration, and the cache flag that ab-av1 reported. It also holds the logical CPU cap of a throttled search. ab-av1 reports no facts about individual sample windows, so none are stored.

| Terminal | Meaning |
| --- | --- |
| `Selected` | ab-av1 chose a CRF. The terminal gives the position of the trial it repeats, and no position if it repeats none |
| `NoSuitableCrf` | The search ran to its end and no trial met the target |
| `NoTerminal` | The attempt was cancelled, its tool failed or its source changed. Its trials say nothing about whether a suitable CRF exists |

Attempts under hardware decode stay ahead of the software attempts that replaced them. A run that reuses an analysis performed no search and holds no trials. Neither does a run that ended before its first attempt settled, or one lost to a crash. If ab-av1 reports a trial whose values do not fit a measurement, an empty entry keeps its place. Recording a trial never changes the result of a search.

Trials belong to the run and are stored beside its observation. An observation, an analysis and a verdict cannot hold one. Pages, Statistics and estimates read observations, so a trial cannot reach a pre-search estimate. `HistoryStore::trials` is the only read. A scrub leaves trials in place, because they hold no path.

### Eligibility is decided once

History supplies typed facts to each consumer. The Statistics reader projects these facts from the stored observation columns. Estimation decides how to weight the observations History admits. Failed, stopped, and incomplete observations are browsable evidence and yield nothing from any accessor.

| Accessor | Yields when |
| --- | --- |
| Decisive fact | Converted, remuxed, or not worthwhile with an identified source |
| Reduction fact | Converted or remuxed with both sizes measured |
| Statistics fact | A decisive native fact, with measured size pairs, qualifying phase durations and the conversion search’s CRF and quality |
| Analyze rate sample | Analyzed or converted with a positive search duration and a positive source duration |
| Convert rate sample | Converted with a positive encode duration and a positive source duration |
| Prediction pair | Converted with measured sizes and encode duration |
| Imported fact | Translated converted, not worthwhile, or analyzed, carrying only the facts its record held |

A translated observation has no content key, so every accessor except the imported fact yields nothing for it, and the imported fact yields nothing for a native observation. The imported cohort is labelled separately and never deduplicated against native evidence (ADR-025).

Source assessment is settled before evidence reaches History. Under the [source-continuity contract](design/source-continuity.md), a search publishes its analysis or a not-worthwhile verdict, and an encode or remux settles its output, only when the source matched its prepared baseline across that phase. Any other assessment ends the run as a source-conflict failure whose failure kind keeps the assessment. Search, encode, and remux evidence therefore exists only for a matched phase and carries no assessment of its own. An unassessed or mismatched phase has no representation on a decisive or analyzed observation. An analyzed run can supply an analyze rate without contributing a converted file. A later encode failure can leave a search reusable in operational state. The failed observation itself supplies no aggregate evidence.

Statistics count the latest decisive native observation per content in run order. Later analyzed, failed, stopped, and incomplete observations leave that decision in place. A later decisive observation replaces the whole fact, so a recovered conversion missing its sizes does not inherit measurements from earlier work. Each fact uses source metadata frozen at preparation. Session and historical run totals use the same outcome counters. History counts every prepared run that finishes. The writer adds each prepared skip to a durable count in the same transaction as the terminal event. A skip creates no observation and leaves the History page revision unchanged. A reservation abandoned before preparation counts only in its live session. An unknown finish instant supplies no date or cumulative-series point; its qualified measurements still contribute to undated totals.

Input throughput pairs bytes and processing time from the same converted fact: both sizes and a positive qualified encode duration must be present. Its processing time includes any independently qualified search duration from that fact. Facts missing either side still contribute their known size or time totals, but never one side of the throughput ratio. Imported facts use the same pairing rule over their recorded sizes and encode duration.

Statistics and estimation consume observation facts. A verdict alone contributes no native Statistics fact. Not-worthwhile attempts supply no rate sample. Rate samples carry the throttling flag. Statistics includes qualified measured time for throttled runs, and estimation gives that time zero weight in unthrottled cohorts. The host can throttle [background analysis](ANALYSIS.md#background-analysis). One read transaction covers the skip count, native measurements and translated observations. A worker aggregates translated observations separately in pages of 200, once per imported key. Imported durations never enter native estimation.

## Logical model

The logical model fixes what History stores and how it is read, independently of any storage engine. Hand-maintained scenarios with expected results specify it in `crates/crfty-core/tests/fixtures/history/scenarios/`. The [storage workload](design/history-storage-workload.md) exercises the SQLite implementation.

### Release upgrades

From 3.0.0 onward, History survives upgrades between released versions and remains browsable in the newer application. Pre-release builds may require a fresh data directory. The one-time V2 import remains governed by ADR-025.

History migrations preserve observation identities and facts, recording sequences, the prepared skip count, revision and the absence of scrubbed paths. An unsupported operational payload must leave History reads available while operational writes stop. The user can keep the journal for a compatible build or [discard it with local confirmation](adr/027-discard-incompatible-operational-state.md). Reset preserves History and runtime identity continuity. It abandons the queue, saved analyses, verdicts and pending output transactions. The selected authority and the remaining storage proof obligations are specified in [History storage](design/history-storage.md).

### Identity, ownership, and cardinality

An observation identifier names exactly one observation for the life of the store. Native identifiers are run identifiers. Translated identifiers pair the V2 origin with the V2 record key, 16 lowercase hexadecimal characters, so no readable path can become an identity (ADR-025). The two kinds share one identity space, one recording sequence, and one browse contract.

History owns observations, and the single writer is their only writer. Operational state owns queue items, runs, and output transactions. History never writes operational state, and queue eligibility, analysis reuse, and current levels never read History.

A native observation names at most one source by content key, and any number of observations may name the same content. Quality-target fallback attempts are ordered facts inside one observation's evidence. A translated observation has no content key and never gains one. Each observation has at most one path row.

### Immutable observations and a deletable path row

Readable paths never live on an observation. A path row, separate from the observation it describes, holds the source path the run claimed and, when an output settled, its final path. A translated path row holds the path its V2 record carried. Scrub deletes every path row and changes nothing else, so an observation's recorded facts never change and a scrubbed store is a valid store. While path recording is disabled, recording and import write no path row.

### Recording sequence and revision

The writer assigns each observation a recording sequence when it commits. Sequences start at 1. Each newly committed observation receives one more than the preceding committed observation. An aborted commit and an import that inserts nothing consume no sequence. No committed sequence is reused. The writer therefore assigns it inside the committing transaction, never from an engine counter that a failed insert can advance. The sequence is not an identity, because a translated identity must be derivable from its record for import to stay idempotent. It gives every observation a position independent of any clock, which is what makes ordering total when instants are absent.

The History revision increases once for each commit that changes what a query can return: a terminal recording, an import that inserts at least one observation, and a scrub that deletes at least one path row. A duplicate-only import and an aborted commit leave it unchanged. Views compare revisions to decide whether to refetch.

### Atomic terminal recording

A run's terminal transition and its observation, search trials, path row, sequence, and revision form one durable commit. Every reportable terminal transition has exactly one native observation committed with it, and no native observation exists without one, across any restart. Core validates and folds each durable batch in delta order, capturing each observation and its separate path row immediately after its terminal transition. Later deltas cannot change the captured facts. The driver persists the operational batch and those History facts together in SQLite (ADR-004). A process-abort test exercises the production driver before and after commit. Recovery records reportable terminals through the same driver. Scans, skips, and reservation-only failures produce no observation.

### Translated observations

A translated observation carries a sparse source of codec, dimensions, duration, and size, an outcome of converted, not worthwhile, or analyzed with whatever quality and output facts its record held, and an optional update instant. The update instant is the V2 record's last update, which may postdate its decision. A translated observation carries no operation, tool revisions, start instant, or content key, because a V2 record cannot establish them, and an absent instant stays absent.

Import is strict and idempotent. Every record is validated before anything is planned, and one invalid record rejects the whole file. In record order, a new identity inserts, an identical record already present is a duplicate, and a different record already present is a conflict in which the existing observation stands. One import commits as one transaction, and a duplicate writes nothing, so re-importing after a scrub restores no path. ADR-025 records the reasoning.

### Quality facts

Each record that holds quality values names its ADR-022 metric once, native and translated alike. `QualityTarget` is a whole-point value and `QualityScore` a fixed-point value in the enclosing record's metric, with VMAF scores stored in hundredths of a point. An analysis takes its metric from its profile; verdicts and native not-worthwhile observations carry their own. V2-origin evidence is VMAF by origin. VMAF is the sole supported metric, and unknown metrics are rejected when decoding requests or stored evidence. Not-worthwhile verdicts apply only to a request in the same metric. Statistics groups scores by metric and returns a spread for each group.

### Browsing

The desktop requests up to 50 observations per page on a read-only SQLite worker. The reader returns the page and its details in one read transaction, so the count, cursor, observations, and path rows come from the same revision. A page request names an order key, ascending or descending direction, an optional outcome filter, an optional search string, an optional cursor, and a limit.

| Order key | Value |
| --- | --- |
| Date | Native finish instant or translated update instant |
| File | Final component of the source path, splitting on `/` and `\`, converted lossily to UTF-8 and ASCII-lowercased; an empty final component is absent |
| Before | Measured input size when available, otherwise the source’s inspected size. Absent for source conflicts |
| After | Measured output size, or a translated record's output size |
| Change | `(before - after) * 10000 / before` over a measured pair or a translated record's source and output sizes, in exact 128-bit arithmetic truncating toward zero; absent unless both are known and `before` is positive |
| Quality | CRF of the search the outcome carries, or a translated record's CRF |
| Took | Encode duration, native or translated |
| Recorded | Recording sequence |

Text values compare by UTF-8 bytes after the stated normalization, numeric values compare numerically, absent values sort last in both directions, and every tie breaks by recording sequence descending, so every order is total. The outcome filter selects among converted, remuxed, not worthwhile, analyzed, failed, stopped, and incomplete, and translated records belong to their matching class. An omitted filter is the default, which excludes failed, stopped, and incomplete; an explicitly empty filter matches nothing. Search is a literal ASCII-case-insensitive substring match on the same file-name value, so a row without a path never matches, and an empty search string means no search. The cursor is the order-key value and recording sequence of the previous page's last row, so continuation stays deterministic even when that row later changes or stops matching. A caller continues a cursor only with the same order key, direction, outcome filter, and search string; changing any of them starts at the first page. Continuation across a revision change may repeat or skip rows, so a view that sees a newer revision refetches from its first page. The limit is between 1 and 200.

A page returns the identifiers in order, the number of observations matching the filter and search, the cursor for the next page when more rows follow, and the revision it was read at. A detail lookup returns the observation, its recording sequence, and its path row, or reports that no observation holds the identifier.

The desktop uses the recording sequence for stable table selection. It preserves spaces and treats `%` and `_` literally in file searches. Changing search, status or sort clears the selection and discards any pending result for the previous query. The active History view refetches from the first page after a committed run, a successful insertion from an import, or a new desktop snapshot. A continuation with a different revision also restarts paging. Translated rows and rows without a source path offer no path actions, and missing facts display as unavailable. The [first-paint measurement](design/history-storage.md#desktop-first-paint) covers the default page and its details.

Estimation and evaluation read evidence through one bounded query: observations yielding a prediction pair, in recording-sequence order, paged by sequence with a limit between 1 and 500.

## Interrupted runs and preparation failures

Stopped means a user requested Force Stop and cleanup allowed that outcome to be recorded. Incomplete means a prepared run had no recorded terminal when startup recovery examined it. This can follow a crash, a persistence failure, or ordinary shutdown during active work. The recovery timestamp records when the outcome was decided, not when processing ended; recovery adds no measured phase durations.

Output evidence takes precedence: a successfully settled output reports recovered conversion or remux, and a conflict reports failure. Other prepared work reports Incomplete only once output is absent or safely abandoned. Missing tools leave unsettled output deferred. Saved analysis survives an incomplete run, but an analysis attached from an earlier run cannot prove that this run completed. An incomplete run has its own History row. Earlier decisive observations continue to determine the content's standing.

A reservation has no prepared run. Startup returns it to its original queue position without creating an outcome. A known preparation rejection instead records a failed queue item with its reason. That failure remains visible until explicit queue removal or retry, but it has no independent History observation or run-based Statistics entry. A durable identity high-water mark prevents ID reuse; it does not retain the failure as a separate observation.

## Predictions and measurements are separate facts

A quality search produces predictions. `SearchMeasurement` carries `predicted_size`, `predicted_percent_basis_points`, and `predicted_duration_ms` next to the CRF and VMAF score it settled on, and the observation holds it as search evidence.

A background search stores its requested logical CPU cap with each measurement. History keeps the raw duration prediction for audit. Foreground estimates exclude that prediction even when a later conversion reuses the search. The run-level `throttled` flag describes the current job, so a normal encode that reuses a background search can still supply normal encode timing.

A live encode records the input and output sizes verified against the settled output transaction in `EncodeCompletion::LiveEncode`. History carries both sizes as encode evidence.

Both persist, and neither replaces the other. A prediction is never overwritten, nulled out, or reconciled when its outcome arrives, because holding the pair is the only way to learn what the prediction was worth.

No consumer may present a prediction as a measurement. The distinction lives in the field names and the types rather than in a convention readers are asked to remember.

## Sizes are measured or absent

Native byte sizes reach History from verified identities only. An observation takes its sizes from live completion evidence, or for a crash-recovered success from the promoted artifact identity in the output transaction, and otherwise holds none. Translated observations retain only the sizes available in the export.

Human-readable FFmpeg output is not a size source. The stream summaries FFmpeg prints when an encode ends are display text rounded to a unit FFmpeg chose, and the engine does not treat human-oriented process output as an application contract. Such a figure must never be stored as a size, and a value derived from one must never be presented as a measurement.

An unknown size is absent, not zero. Absence and zero are different claims, and a size that was never established must not be allowed to become the second one. Absence is carried through the projections intact: a converted fact whose sizes are not both known still counts as converted, and contributes nothing to output-size reduction totals, reduction bins, or the cumulative series.

## Pathless is pseudonymous, not anonymous

A History record stripped of readable paths remains linkable. The identities that survive are pseudonyms rather than erasures: a content key is a BLAKE2b digest over sampled file bytes plus the media header. Two different path hashes exist. V3's operational path hash is a BLAKE2b digest over the canonicalized path. A translated observation's record key is V2's path hash, an unsalted 64-bit BLAKE2b digest over V2's normalized path. That record key is the observation's identity, so it survives scrub. Anyone holding the same file recomputes its content key exactly, and anyone holding a list of candidate paths can recompute either path hash and match it.

Exports and disclosures must say so plainly. A bundle without readable paths is described as pseudonymous, never as anonymous and never as de-identified. Its technical facts, reported tool revisions and resolutions and durations and sizes and timings, are ordinary one at a time and can be distinctive in combination, so the linkability a bundle admits belongs in its own disclosure rather than in a footnote elsewhere.

## Scrub is a logical transform, not erasure

Scrubbing removes readable path data from the current records and leaves everything else standing. Pseudonymous identity and every technical and statistical fact survive it, because the goal is to drop the readable path without weakening the evidence.

Scrubbing is idempotent. Scrubbing an already-scrubbed store changes nothing, and a scrubbed store is a valid store rather than a degraded one.

To scrub existing entries, open **Settings → Privacy & data → Scrub existing History** and confirm. The writer deletes path rows in one transaction and reports how many records had paths removed. The desktop reloads History after the scrub. A pathless row has no source file actions. This also works when the queue cannot load. Scrubbing leaves the operational journal intact, including paths in the queue and past runs. Filesystem blocks, backups, and snapshots may retain bytes already written.

Log scrubbing is a different mechanism under a different contract (ADR-014, scrub paths inside the log sink) and is not governed by this rule.

To omit paths on future History entries and imports, turn on **Omit file paths from new History entries and imports** in Settings and save. The writer uses the last successfully saved setting. Importing a duplicate leaves its existing record as it stands, including after a scrub.
