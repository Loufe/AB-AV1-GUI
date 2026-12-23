# History storage

SQLite backs production operations, native terminal recording, bounded desktop browsing, and translated import. The [upgrade rehearsal](history-storage-workload.md#rehearsed-changes) uses synthetic stores. The first released schema starts at 3.0.0.

The synchronous driver is the only writer. It uses rusqlite to commit an operational delta row log and relational History tables in one database (ADR-004). Core owns fold and replay.

## Authority and rationale

The [History logical model](../HISTORY.md#logical-model) requires a reportable terminal, observation, optional path row, recording sequence, and revision to become durable together. The database transaction also persists the operational reducer batch. Only successful durable commit permits publication. Startup terminals and recovered output use the same validated transition and observation construction as live completion.

History must survive released-version upgrades from 3.0.0. Relational tables give its immutable facts a physical format that can migrate independently of operational Rust payloads. An operational row log preserves the current reducer and replay model while avoiding a full relational rewrite of queue, run, and output state. The storage workload covers relational queries, imports, and startup replay before and after compaction.

| Alternative | Consequence |
| --- | --- |
| Fully relational operational state and History | Provides one authority, but requires replacing operational replay and re-establishing its recovery invariants |
| File journal with History in memory | Can commit terminal and observation together, but couples released History upgrades to journal-format migrations and retains the full History working set in memory |
| File journal with a derived SQL index | Can remain one authority if the index is verified and rebuilt from the journal; adds catch-up, repair, and snapshot costs |
| Independent journal and History commits | Leaves a crash window between two authoritative commits and fails the atomic terminal contract |

The release requirement favours a separate relational History format; it does not prove that journal migrations are impossible or that the selected design is faster. Measurements on the journal alternatives are optional supporting evidence. Both engine candidates use the selected database topology.

## Commit and identity

A terminal transaction writes the operational batch, observation and ordered child evidence, search trials, optional path row, sequence, and revision. The writer allocates gap-free sequences within that transaction. Aborted recording consumes nothing; duplicate-only import changes neither sequence nor revision. Failed durable writes retain the driver's stop-and-recover behaviour and publish no durable event.

Runtime IDs must never be reused. Their high-water mark must survive independently of serialized operational snapshots and advance atomically with a reservation. Reservation-only runs allocate IDs without producing History observations. Each operational batch also records the next operational sequence in SQL metadata. At startup, replay must match both values. The sequence catches a missing suffix of otherwise valid operations even when that suffix contains no new runtime allocation. History recording sequence is independent of both operation sequence and runtime IDs.

Imports validate the entire input before planning. Duplicate and conflict decisions use the writer's current store view in the serialized committing operation, with any earlier plan revalidated. They compare immutable translated facts rather than optional paths. Re-import after scrub restores no path. One import batch is one transaction, and translated identity makes an uncertain commit safe to retry.

The settings batch barrier remains in force. Recording and import use the path setting that successfully took effect before their batch; a failed settings write leaves the prior setting effective.

## Exact facts and queries

Every validated observation must round-trip exactly. Storage must represent the existing full `u64` fact domain without introducing a terminal-time range failure. A narrower product domain requires a separate reason and defined handling at every input and production boundary, including facts first known after a run starts. The application passes these quantities to its desktop read model as native Rust values.

Full-`u64` order values include `Date`, `Before`, `After`, `Took`, and recording sequence, which is also every order's tie-break value. They are stored as an eight-byte big-endian Binary Large Object (BLOB). `Change` uses core's signed 128-bit arithmetic and truncation and is stored as a 16-byte big-endian BLOB with its sign bit flipped. Tests cover comparison, missing values, ties, and cursor continuation across the supported range.

A non-order `u64` may be bit-reinterpreted as signed `i64` only when decoding and SQL constraints, comparisons, and arithmetic honour that encoding. Sequence and revision metadata require exact storage and checked increment inside the writer transaction. Outcome checks and child cardinality preserve the typed shape; read-back and migration reject invalid shapes rather than coercing them.

One read transaction supplies page rows, total match count, continuation, and revision. Readers release it after each page. File-name ordering and literal search use the core normalization contract; scrub removes path-derived sort and search values. Direction and absent-value handling must preserve sequence-descending ties in both directions. Indexes require a query plan and measured benefit.

### Bounded page reads

A nonempty [detailed page](../../crates/crfty-engine/src/history_store/store.rs) takes six SQLite reads in one transaction. The first three read the revision, count matches and select ordered identifiers. The identifier query asks for one extra match to detect a continuation. The last three load observations by identity, ordered child evidence by owner and optional paths by owner. An empty page stops after the first three reads.

The reader restores the requested order from the identifier list. Missing paths are valid after a scrub. A missing observation, mismatched identity or gap in a child list fails the read. Imported Statistics, estimation and import comparisons use the [same decoder](../../crates/crfty-engine/src/history_store/records.rs) without reading paths. Native Statistics reads only the fields needed for its aggregates.

Each connection caches prepared statements by SQL text. Fixed fields use named, typed SQLite accessors. The decoder walks the names in the result metadata to associate the wide observation and child fields with their values. Column order carries no meaning. Core validates operational journal rows during replay.

### Search trial tables

[Search trials](../HISTORY.md#search-trials) use two tables keyed by the observation's recording sequence. `search_attempts` holds one row per attempt, and `search_trials` holds one row per trial. The observation row holds only the metric and the number of attempts, and each attempt row holds its number of trials. A read therefore detects a missing row.

The page, Statistics, estimation and import readers never query these tables. The [workload measurements](history-storage-workload.md#search-trial-storage) compare read times with and without trials.

The operational log also carries a run's trials in its terminal record until compaction. Replay validates them again and does not add them to live state, so a snapshot holds none.

## Versions and degraded reads

The SQL schema version and serialized operational payload version are separate. From 3.0.0 onward, retained History migrations preserve identities, immutable facts, recording sequences, revision, prepared skip count and scrubbed-path absence. SQL schema 13 stores the prepared skip count in `history_meta.skipped_runs` as an eight-byte unsigned integer in big-endian order. The database tracks the next operational sequence independently. Journal schema 37 records which other probes to retain with each search result and delivers a run's search trials with its terminal. Each queue item keeps its latest prepared run through retries and released reservations. The journal records each reservation’s pending position so a release restores queue priority. It preserves the requested job parameters and overwrite decision through reservation and preparation. Earlier pre-release schemas require a fresh data directory. The engine checks the schema before configuring write-ahead logging and initializes version zero only when the database has an empty schema.

The [journal format checks](../../crates/crfty-core/src/tests/journal/format.rs) pin the writer and reader to a [stream of synthetic transitions](../../crates/crfty-core/tests/fixtures/journal/v37-deltas.jsonl) and a [snapshot](../../crates/crfty-core/tests/fixtures/journal/v37-snapshot.json) of the same queue partway through the stream. The checks cover every durable and output delta variant. They compare JSON values, including the difference between a missing field and a null value. Replay from the snapshot must reach the same state and sequence as replay from the beginning. When a serialized shape changes, bump the journal version and replace the fixtures together.

Every batch commits `history_meta.journal_version` and `journal_settled` alongside both counters. The journal remains unsettled while any item is reserved, claimed or running, a remote hold remains, or a queue item points to a retained or conflicted output. Pending queue entries alone do not prevent settlement.

Startup identifies older and newer payloads from SQL before attempting to read any record. A mismatch, malformed record or disagreement between replay and the counters or settlement flag puts the engine in degraded mode. The driver suspends queue writes and output recovery. History and Statistics use read-only connections on worker threads while the driver holds the data-directory lock. If the database, SQL schema, or required operational metadata cannot be read, startup returns an error. A History upgrade gives no permission to discard or reinterpret the queue, saved analyses or output transactions. Only a supported operational payload with a valid replay can enter normal startup recovery. An unsupported payload stays intact for a compatible build until the user explicitly abandons it.

[Journal reset](../adr/027-discard-incompatible-operational-state.md) requires the current History schema and an unavailable journal. The local desktop uses the driver’s writer barrier and stays degraded until restart. The offline `crfty-cli --reset-journal` command takes the same directory lock and asks for confirmation without starting workers or probing media. Neither path exposes reset to a remote controller.

After confirmation, reset checks the journal again in a write transaction. It uses the compaction writer to replace the snapshot with empty operational state and remove the tail. It preserves the next sequence and keeps the runtime counter at least as high as its stored value and the largest native History run ID. If a complete replay of the current format proves either counter has regressed, reset keeps the higher value. It never reads paths to find, promote or remove files. A retained output may lose its only queue reference and an unrecorded promotion stays absent from History.

Privacy controls stay available without resetting the journal. A dedicated privacy command changes only the two masking preferences on the writer’s current settings. The engine rejects imports, tool changes and general settings edits. A local History scrub deletes path rows and advances the revision only if any rows changed. A log scrub operates on the active log folder. Neither operation rewrites journal records. Queue and run paths can remain in the journal.

The [installed desktop check](../../.github/scripts/accept-desktop.ps1) opens a [synthetic store](../../crates/crfty-engine/src/history_store/workload.rs) with an unsupported queue snapshot and two pages of History. It checks the record count before and after scrubbing paths in Settings. After shutdown it compares the snapshot bytes and each observation, including its sequence and the absence of paths. The [connected desktop check](../../crates/crfty-desktop/src/remote/tests/lifecycle.rs) follows a cursor across a queue poll and checks that a local scrub invalidates the page. It also opens Statistics and changes a server privacy preference. The connected desktop cannot scrub files or History or reset the journal.

### Repair boundary

Treat the database and its write-ahead log as one generation. Stop the app and preserve the entire data directory before investigating a damaged store. Keep staged and retained media in place. Work on a separate copy. A backup can predate a path scrub, an output promotion or a reserved ID. Restoring its rows into a newer generation can disclose paths or cause a second attempt to reuse an identity.

A journal reset abandons operational work. It cannot repair a damaged SQLite database. A repair that preserves the work must establish all of the following before the writer resumes.

- The recording sequence, revision, identities, child evidence and scrubbed paths agree with the same committed generation.
- The operational snapshot and tail replay to the stored next sequence and runtime high-water mark. The largest History run ID cannot establish this mark because a reservation may have no observation.
- The app can account for each pending output using its journaled transaction and the identities of the files on disk. A missing or incompatible transaction cannot authorize a rename or deletion.

If the evidence is insufficient, keep the original store intact. Readable History remains available under the degraded startup rules above. A fresh data directory starts a separate generation and cannot resolve pending work from the damaged one.

## Persistence and recovery

Operational compaction stores a snapshot and deletes its covered log rows in one transaction at the existing quiescent writer barrier (ADR-009). History, its revision, and operational metadata are outside the snapshot. Compaction frees pages to reuse within SQLite. The encoded-byte triggers in ADR-009 remain provisional for production data near those thresholds.

When operational replay fails, the app leaves the stored rows and pending output untouched. The write-ahead log, `history.db-wal`, can hold committed pages that have yet to reach `history.db` through a checkpoint. Both files belong to the evidence. Replay validation checks structure, sequence, runtime allocation, and fold invariants. It cannot detect every logically valid alteration to payload and metadata together. The [repair boundary](#repair-boundary) also applies to apparently valid backups. A directory from the file-journal preview requires pending work to be settled in that build before this preview can start in a separate directory.

The dedicated data-directory lock is acquired before settings or database reads and held for the engine lifetime (ADR-008). The lock covers engine work outside SQLite transactions, including settings and output recovery.

The writer verifies write-ahead logging, `synchronous=FULL`, and `foreign_keys=ON` when it opens SQLite. With these settings, SQLite synchronizes the log on every commit through the platform's storage interface. Durability under power loss relies on the OS, filesystem, and device honouring those syncs. SQLite automatically checkpoints at its default threshold and on normal close of the last connection. A concurrent reader can delay completion of a checkpoint. [SQLite synchronous settings](https://www.sqlite.org/pragma.html#pragma_synchronous), [SQLite checkpointing](https://www.sqlite.org/wal.html).

Process aborts before and after COMMIT exercise application atomicity and restart with the OS cache intact. Physical erasure remains outside the [logical scrub promise](../HISTORY.md#scrub-is-a-logical-transform-not-erasure).

## Completed runs and native Statistics

Keep the full operational ledger under journal schema 37. Compaction shortens replay but preserves the same live state. Deleting a run when its History row commits would break snapshot validation and could release a source still in use. Keep the [SQLite scan](#statistics-measurements) off the driver so other commands can proceed during a read.

### Retention decision

| Consumer | Evidence to keep |
| --- | --- |
| Recovery and write admission | Retain queue order, parameters, outcomes, reservations and active claims. Unfinished runs need their frozen job, analysis and stage. Keep output paths, identities, replacement intent and transaction state for settlement and active write checks. A retained artifact or conflict can still require operator action. |
| Remote source protection | Until settlement, keep each hold and the owning run’s slot, input, path hash, file identity and content key. A failed or incomplete run can outlive its queue row while the worker still has access. |
| Verdicts and settled outputs | Keep the current verdict, its source run and output evidence. Snapshot validation checks that the source run produces that verdict. Analysis uses promoted sizes for recovered conversions. It can also recognize an older settled artifact by identity or content and recover the source key through its run. The latest verdict alone loses that mapping. |
| Analysis reuse | Preserve path bindings and content records with metadata, observation times and every reusable result by profile and target. A later failure or a changed path cannot substitute for those results. |
| Identity and replay | Keep the queue ID and runtime ID high-water marks, next operational sequence and independent History sequence and revision. Reservation releases can consume IDs without leaving any run. Replay checks the runtime mark and operational sequence against SQLite. |
| Statistics | Count all finished prepared runs, including skips. Reservation-only outcomes have no prepared run. Use the greatest decisive run ID per content for file metrics. Failures count without replacing a decision. Preserve input and output sizes separately from the presence of live timing evidence. |

A smaller ledger could discard the full job and phase details of unreferenced terminals once their observations commit. Statistics already has the evidence it needs in SQLite. Recovery still needs independent validation of retained verdict and artifact evidence before their source runs can go. A fixed limit on recent runs meets none of these conditions.

### Probe retention

A new [probe token](../adr/007-pin-decode-mode-in-analysis-identity.md#probe-lifetime) prevents a hit on a previous probe’s search. The run already owns the measurement needed for recovery. The per-content index needs only results that another claim can reuse and a record that the content reached Analysis. Prune that index on a successful search for the same content. Otherwise leave it alone. An untouched file cannot accumulate entries.

The reporting probe, the verified local probe and at most 16 live worker registrations bound the probe identities per content at each update. Usually the reporter already belongs to that set. A late report can outlive its lease. Idle and busy workers can claim again. Workers that requested shutdown cannot. Results for matching bundled builds remain reusable across sessions. All target and decoder variants of a retained probe survive. No clock, lease or worker credential enters replay.

The [release workload](../../crates/crfty-engine/src/history_store/retention_tests/probes.rs) commits 4,096 forced searches of one synthetic video. Each conversion stops after the search, settles any remote hold and leaves the queue. The fixture varies the probe token on every local session or worker registration and assigns each new worker a distinct slot. The bundled controls repeat the same executable identities. These are durable transitions that model the claims, with no media or network time. The workload scrubs all 4,096 observations and restarts the driver in fresh processes before and after compaction.

Each pair below gives the log restart followed by the compacted restart. Payload sizes count operational records only. Memory is process RSS at the first subscriber snapshot, including the store, driver and subscriber. Elapsed time covers driver startup through that snapshot. Each cell represents a single Linux release run on a shared four-vCPU Debian 13 VM with Rust 1.100.1 and tmpfs. Scheduling affects the timings.

| Site and encoder | Retention | Profiles | Payload, bytes | RSS, KiB | Startup, ms |
| --- | --- | ---: | ---: | ---: | ---: |
| Local bundled | All | 1 | 17,731,766 / 10,481,251 | 43,964 / 42,528 | 147 / 79 |
| Local bundled | Pruned | 1 | 17,805,494 / 10,481,251 | 43,876 / 42,432 | 224 / 59 |
| Local probe | All | 4,096 | 16,863,414 / 14,985,327 | 74,920 / 72,236 | 206 / 128 |
| Local probe | Pruned | 1 | 16,937,142 / 9,612,687 | 40,980 / 39,780 | 114 / 58 |
| Worker bundled | All | 1 | 18,307,649 / 10,639,894 | 43,736 / 42,840 | 191 / 73 |
| Worker bundled | Pruned | 1 | 18,381,377 / 10,639,894 | 43,916 / 42,404 | 145 / 89 |
| Worker probe | All | 4,096 | 17,439,297 / 15,143,970 | 74,848 / 72,124 | 202 / 138 |
| Worker probe | Pruned | 1 | 17,513,025 / 9,771,330 | 41,368 / 39,980 | 271 / 137 |

The single content record with distinct tokens shrank from 5,374,363 to 1,723 serialized bytes. The bundled record stayed at 1,935 bytes. The empty list of other probes costs 18 bytes per search in the log. Compaction drops that list. The remaining snapshot still grows with completed runs and their evidence.

The two probe workloads saved about 32 MiB of resident memory after compaction. Startup times varied even for the bundled controls. These measurements justify bounding the cache but cannot establish a consistent speedup.

Run `cargo test --release --locked -p crfty-engine --lib probe_retention -- --ignored --nocapture` to measure the current rule. The regular test interrupts a remote run between search and settlement, then verifies the hold, both runs and scrubbed History across compaction and restart.

### Statistics measurements

The [release workload](../../crates/crfty-engine/src/history_store/retention_tests.rs) commits 50,000 prepared runs and removes every queue row. In each group of five the second local conversion finishes first. Another conversion of the first source recovers its sizes from the committed output. A failed retry leaves the second source’s decision intact. A prepared skip produces no observation. The workload records then scrubs paths for all 40,000 observations. Both restarts check an empty path table, absent paths in browse results, reversed recording order, allocation marks and the entire Statistics reply at a time zone offset of −300 minutes. Operational paths remain available for recovery and never repopulate History.

The [store](../../crates/crfty-engine/src/history_store/operational.rs) retains one validated replay and returns another to the [driver](../../crates/crfty-engine/src/driver.rs). The driver moves that state into the reducer and clones it for the initial subscriber. The event forwarder transfers ownership to the desktop or host read model. A new view snapshot can overlap the old one. Recovery can also request a transient copy when work is active. The workload uses the ledger as an independent check on the complete Statistics response. This comparison runs outside the timed read.

The [Statistics reader](../../crates/crfty-engine/src/history_store/statistics.rs) reads the prepared skip count, native observations and imported observations in one SQLite transaction. The writer adds prepared skips to the count when the terminal batch commits. This leaves the browse revision unchanged when the batch adds no observations. Compaction preserves the count. The report caps it at the same 32-bit maximum as the other run totals.

The native query selects 13 fields from the immutable observation columns. It omits paths, child lists and the separate keys used for browsing. SQLite orders rows by content key and descending run ID. The reader counts every native outcome and passes the first decisive row per key to the core accumulator. It resolves column names once and decodes typed values directly. The sort and accumulator samples still grow with the data. The imported query reads complete translated observations in pages of 200. This workload includes the check for imported rows but contains only native runs.

A Debian 13 release build ran on four virtual CPUs on a Ryzen 5 5600X with tmpfs and the OS file cache intact. Each restart used a fresh process. Startup covers driver open through delivery of its first snapshot. Idle resident memory includes all three copies, SQLite, the test harness and allocator overhead. It excludes fixture creation and desktop rendering. Each restart and compaction is a single sample.

| Measurement | Log restart | Compacted restart |
| --- | ---: | ---: |
| Operational payload, bytes | 193,956,459 | 133,058,792 |
| Startup, seconds | 2.94 | 1.44 |
| Resident memory before startup, KiB | 5,196 | 5,280 |
| Idle resident memory, KiB | 651,356 | 665,880 |
| Subscriber snapshot as JSON, bytes | 133,059,048 | 133,059,048 |
| Statistics read, median of five | 72.31 ms | 67.00 ms |
| Settings wait during read, median | 42 µs | 38 µs |

Compacting the loaded replay took 1.52 seconds including validation and commit. The subscriber snapshot still contained 83,038,124 bytes of runs and 13,093,525 bytes of output transactions. Those serialized sizes show where the bytes went. They do not measure heap allocations or imply all those records can be dropped.

A second thread requested committed settings about 5 ms into each operation. Its round trip includes scheduling and any wait for the writer. This probe measures engine responsiveness. The desktop shares a command slot between Statistics and control actions. Timings on the shared VM vary with load.

The original experiment rebuilt 20,000 complete observations from 160 columns plus child records. Its compacted median was 830 ms, including Rust mapping and validation. A prototype at `b78fabc` read browse keys, supplied the skip count separately and omitted the import query. It took 62 ms after compaction. The production read includes both cohorts and uses the original measurements. A covering index over the prototype’s fields added 4,210,688 bytes and would have indexed every native terminal. The production schema omits it.

The imported page query uses `WHERE fact_tag='Translated' AND seq>? ORDER BY seq LIMIT ?`. On a copy of the 40,000-row fixture without imports, SQLite selected the primary key index on `seq` and visited native rows to establish that the page was empty. With a partial index on `seq` for translated rows, the plan used `history_translated` for the same range. Median time over 13 reads fell from 18.09 ms to 0.02 ms. The index added one 4 KiB page to this store and grows with imports. This isolated query probe used SQLite 3.46.1 and an in-memory copy of the release fixture.

Run `cargo test --release --locked -p crfty-engine --lib terminal_retention -- --ignored --nocapture` to repeat. Linux also reports resident memory. The regular `native_statistics_parity` test checks the SQL result against 505 runs across restarts. The [mixed cases](../../crates/crfty-engine/src/history_store/retention_tests/cases.rs) cover retries, remuxes, missing evidence, translated rows and out-of-order finishes.

## Engine evidence and open choices

The [storage workload](history-storage-workload.md) fixes M1, executable scenarios, 50,000 observations, timed operations, and two migration rehearsals. The comparison evaluated rusqlite and Turso with the same facts and scenario harness. The selected implementation uses rusqlite and removes the second engine from the build.

The production engine uses the [SQLite store](../../crates/crfty-engine/src/history_store/mod.rs) with bundled SQLite, write-ahead logging, and `synchronous=FULL`. A static field description maps observation facts to primitive columns and fallback evidence to ordered child rows, with required and inactive fields enforced by individual row checks. JSON is an in-memory mapping step; observations are never persisted as opaque JSON payloads. Numeric facts use eight-byte big-endian BLOBs; Change uses a 16-byte sign-adjusted encoding. Path rows retain tagged platform-native units independently of the facts.

The driver commits a batch of commands in one SQLite transaction. It publishes events, replies, and effects only after commit. Each command contributes at most one operational row. Its sequence advances once per durable transition. History has its own recording sequence, and a batch with several reportable terminals advances the History revision once.

Core checks the transition before changing state. Claim preparation carries any changed media observation alongside the job. It checks the job against the incoming metadata and the existing record's analyses and verdict. A failed check leaves the reservation and media records untouched. A recorded analysis identifies its queue item, claim and run. A terminal identifies whether it ends a reservation or a prepared run.

The live fold captures each reportable observation from the run's frozen media facts before the next command can change related state. The driver hands the checked delta and its recording to the writer together. Direct store appends and replay use the same core checks on incoming deltas. The writer saves paths only when the committed privacy setting permits it. Immutable failed observations retain only a typed failure kind, so deleting path rows leaves no free-form diagnostic to scrub.

Runtime-ID reservations have separate exact metadata. The SQLite writer retains its validated replay at startup and advances that view only after commit. A storage failure invalidates the retained replay. Operational compaction replaces the snapshot and removes the covered rows in one transaction. Core checks each SQL row against its key and requires a single complete record of the expected kind. It rejects a split or combined record before applying it. A malformed row or unsupported operational payload leaves History queries available and refuses operational writes.

The [scenario runner](../../crates/crfty-engine/tests/history_storage.rs) executes every committed History scenario on SQLite. Focused tests cover physical row checks, exact numbers and continuation across signed integer limits, sequence exhaustion, sparse evidence, and platform-native paths. A deferred foreign-key violation rejects COMMIT and rolls back the terminal, History row, recording sequence, and revision. Replay tests remove a committed tail row or a compacted snapshot and verify that writes stop while the surviving SQL evidence remains readable.

The [process fixture](../../crates/crfty-engine/tests/history_storage_crash.rs) aborts before and after terminal, import, compaction and reset commits and verifies reopened state, import retry, and lock release. Two prepared skips and a stopped run commit together or leave both the count and observations unchanged. Reset tests compare every History table and counter across both process exits for older, newer and damaged journals. The compaction cuts preserve equal operational state and ordered History facts, including a runtime allocation that produced no observation. The [driver tests](../../crates/crfty-engine/src/driver.rs) also exercise publication after successful commit and settings rollback. [Recovery tests](../../crates/crfty-engine/tests/durability.rs) cover output settlement, degraded startup, and allocation of the next runtime pair after compaction. These tests run in the all-features gate. A [real-media contract](../../crates/crfty-engine/tests/ab_av1_real_media.rs) verifies the retained conversion and observation after an engine restart.

The [upgrade tests](history-storage-workload.md#rehearsed-changes) exercise two schema changes under the data lock. The application rejects both synthetic versions. A migration between released versions requires a fixture from the actual prior release.

## Claim preparation and replay

A synthetic Linux release build compared journal schemas 31 and 32. The table gives medians over three trials on the same machine. Concurrent build activity varied between trials. These measurements isolate core work in memory and exclude SQLite reads, disk latency and desktop startup.

| Workload | Schema 31 | Schema 32 |
| --- | ---: | ---: |
| Fold 5,000 claim preparations against 10,000 existing media records | 9.78 s | 3.23 ms |
| Decode and replay a snapshot and 20,000 journal lines | 33.11 s | 160.42 ms |

The first workload applied the same decoded preparation to a reserved item, then restored the reservation and removed the inserted run, path and record on each iteration. Both timings include that reset. Schema 31 staged the observation and preparation on a copy of the full state. Schema 32 checks the combined transition before updating the affected entries in place.

The second workload started with 10,000 synthetic media records. Each of 5,000 jobs added a queue item, reserved it, prepared it with a new path for an existing record and ended in a failure. The queue retained the failed items. Each trial verified that replay reproduced the live durable state. Journal generation and the equality check ran outside the timed interval.

## Production measurements

The release [storage workload](history-storage-workload.md) ran on Debian 13 with four available CPUs on a Ryzen 5 5600X and an ext4 temporary directory. The writer reported bundled SQLite 3.54.1, SQL schema 5, write-ahead logging, `synchronous=FULL`, `foreign_keys=ON`, 4,096-byte pages, and automatic checkpointing at 1,000 pages. The closed 50,000-observation store occupied 79,052,800 bytes. It had no log or shared-memory sidecars after close.

The operational workload appends 199 batches to a copy of that store. It adds and removes synthetic queue entries in groups of 500, leaving the last group queued. The 9,144,971-byte log replays to the same state and sequence as the compacted 88,752-byte snapshot. Compaction at the quiescent barrier took 33.5 ms in one trial. While open, the write-ahead log occupied 4,214,792 bytes before compaction and 115,392 bytes after it. The closed database grew from 88,461,312 to 88,547,328 bytes. SQLite retains the freed pages for reuse.

| Operation | Linux median / p95 |
| --- | ---: |
| Reopen and get first page of identifiers | 11.0 / 11.1 ms |
| Read 50 rows with details | 19.5 / 20.5 ms |
| Read page 400 from its cursor | 13.5 / 13.7 ms |
| Search about 1 percent of rows | 31.7 / 32.3 ms |
| Read all prediction-pair identifiers | 7.9 / 8.1 ms |
| Reopen and replay operational log | 86.7 / 90.4 ms |
| Reopen and replay operational snapshot | 1.7 / 2.0 ms |

Each operation used 21 trials on the same machine with the operating system file cache intact. This replay workload uses queue churn below the automatic compaction threshold. It gives no basis to tune the thresholds yet. The Desktop artifacts workflow runs the storage workload on Windows and Linux, with results for each reader order, imports, database sizes, and the active SQLite settings in the job logs.

### Detailed page timings

The [release workload](../../crates/crfty-engine/tests/history_storage_workload.rs) timed the first page with details on 35,000 native and 15,000 translated observations. The default date order and outcome filter matched 44,750 records. Each call opened a reader and returned the count, revision, continuation and decoded entries. The measurements exclude rendering.

| Entries | Reads before | Reads batched | Before, median / p95 (ms) | Batched, median / p95 (ms) |
| ---: | ---: | ---: | ---: | ---: |
| 1 | 6 | 6 | 11.26 / 11.86 | 11.75 / 12.76 |
| 50 | 153 | 6 | 22.41 / 25.81 | 13.02 / 13.28 |
| 200 | 603 | 6 | 52.35 / 53.79 | 18.58 / 19.67 |

Both builds used SQLite 3.54.1, schema 10 and 21 trials per size on Debian 13 with four available CPUs on a Ryzen 5 5600X. The temporary directory used tmpfs with the file cache intact. The baseline used revision `8a14cc5` with the same three page sizes. Its loop issued three reads per identifier after the first three queries. The [regression test](../../crates/crfty-engine/src/history_store/tests.rs) counts reads for the batched implementation, excluding transaction boundaries.

The median fell by 42% at the desktop page size and 65% at the maximum size. A single record was slightly slower. The exact count still scans matching data, and decoding work still grows with the returned evidence. These timings describe this synthetic workload.

To repeat the measurement, run `cargo test --release --locked -p crfty-engine --features contract-test-fixture --test history_storage_workload -- --ignored --nocapture`.

### Hosted release builds

The [Windows and Linux release jobs](https://github.com/Loufe/AB-AV1-GUI/actions/runs/49005171625) measured the same workload at `106e8bd`. Both used SQLite 3.54.1 with schema 5 and the writer settings above. The closed History stores occupied 79,052,800 bytes on Ubuntu 24.04 and 81,915,904 bytes on Windows. Each cell gives the median and 95th percentile over 21 trials in milliseconds.

| Operation | Ubuntu | Windows |
| --- | ---: | ---: |
| First populated History frame | 30.6 / 30.8 | 48.6 / 50.1 |
| Read 50 rows with details | 23.5 / 23.8 | 40.8 / 43.7 |
| Read page 400 from its cursor | 15.2 / 15.5 | 28.2 / 29.8 |
| Reopen and replay operational log | 116.3 / 118.6 | 148.8 / 157.0 |
| Reopen and replay operational snapshot | 2.3 / 2.3 | 4.2 / 5.0 |

On separate runners, the extracted desktop archives blocked a second writer and restored a completed conversion in both Queue and History after restart. These checks used synthetic media and software rendering.

## Desktop first paint

The [desktop workload](../../crates/crfty-desktop/src/history/tests.rs) uses the [storage corpus](history-storage-workload.md#representative-volumes) of 35,000 native and 15,000 translated observations. Each trial reopens the engine before timing starts. The timer covers a fresh 900 × 520 egui view, its worker, a read transaction and the first populated frame. The test checks the accessible first row and the count of 44,750 matching observations. It polls every 5 ms. The headless harness excludes engine startup, GPU presentation and the window compositor.

On Debian 13 with four available CPUs on a Ryzen 5 5600X and an ext4 temporary directory, 21 release trials gave a median of 24.9 ms and a 95th percentile of 30.8 ms. Both were below the 100 ms guardrail. The trials share the operating system file cache.

SQLite’s query plan for the default view scans the observations table for the exact count. The page query walks `history_dated_DESC` in order and reads up to 51 matches to detect a continuation. The [batched reader](#bounded-page-reads) uses the identity and owner indexes to load the first 50 records and their details. The count can grow in cost with the database even though the desktop receives a bounded page.

Run the measurement with a temporary directory on the filesystem under test.

```bash
cargo test -p crfty-desktop --release --locked history_first_paint -- --ignored --nocapture
```
