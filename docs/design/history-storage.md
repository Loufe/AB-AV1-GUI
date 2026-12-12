# History storage

SQLite backs production operations, native terminal recording, bounded desktop browsing, and translated import. Released-version migrations remain open.

The synchronous driver is the only writer. It uses rusqlite to commit an operational delta row log and relational History tables in one database (ADR-004). Core owns fold and replay.

## Authority and rationale

The [History logical model](../HISTORY.md#logical-model) requires a reportable terminal, observation, optional path row, recording sequence, and revision to become durable together. The database transaction also persists the operational reducer batch. Only successful durable commit permits publication. Startup terminals and recovered output use the same validated transition and observation construction as live completion.

History must survive released-version upgrades from 3.0.0. Relational tables give its immutable facts a physical format that can migrate independently of operational Rust payloads. An operational row log preserves the current reducer and replay model while avoiding a full relational rewrite of queue, run, and output state. The storage workload covers relational queries and imports. Representative operational replay and installed-package measurements remain open.

| Alternative | Consequence |
| --- | --- |
| Fully relational operational state and History | Provides one authority, but requires replacing operational replay and re-establishing its recovery invariants |
| File journal with History in memory | Can commit terminal and observation together, but couples released History upgrades to journal-format migrations and retains the full History working set in memory |
| File journal with a derived SQL index | Can remain one authority if the index is verified and rebuilt from the journal; adds catch-up, repair, and snapshot costs |
| Independent journal and History commits | Leaves a crash window between two authoritative commits and fails the atomic terminal contract |

The release requirement favours a separate relational History format; it does not prove that journal migrations are impossible or that the selected design is faster. Measurements on the journal alternatives are optional supporting evidence. Both engine candidates use the selected database topology.

## Commit and identity

A terminal transaction writes the operational batch, observation and ordered child evidence, optional path row, sequence, and revision. The writer allocates gap-free sequences within that transaction. Aborted recording consumes nothing; duplicate-only import changes neither sequence nor revision. Failed durable writes retain the driver's stop-and-recover behaviour and publish no durable event.

Runtime IDs must never be reused. Their high-water mark must survive independently of serialized operational snapshots and advance atomically with a reservation. It cannot be rebuilt from History alone: reservation-only runs have assigned IDs but no observation. Operational log sequence, History recording sequence, and runtime IDs are distinct values.

Imports validate the entire input before planning. Duplicate and conflict decisions use the writer's current store view in the serialized committing operation, with any earlier plan revalidated. They compare immutable translated facts rather than optional paths. Re-import after scrub restores no path. One import batch is one transaction, and translated identity makes an uncertain commit safe to retry.

The settings batch barrier remains in force. Recording and import use the path setting that successfully took effect before their batch; a failed settings write leaves the prior setting effective.

## Exact facts and queries

Every validated observation must round-trip exactly. Storage must represent the existing full `u64` fact domain without introducing a terminal-time range failure. A narrower product domain requires a separate reason and defined handling at every input and production boundary, including facts first known after a run starts. The application passes these quantities to its desktop read model as native Rust values.

Full-`u64` order values include `Date`, `Before`, `After`, `Took`, and recording sequence, which is also every order's tie-break value. They are stored as an eight-byte big-endian Binary Large Object (BLOB). `Change` uses core's signed 128-bit arithmetic and truncation and is stored as a 16-byte big-endian BLOB with its sign bit flipped. Tests cover comparison, missing values, ties, and cursor continuation across the supported range.

A non-order `u64` may be bit-reinterpreted as signed `i64` only when decoding and SQL constraints, comparisons, and arithmetic honour that encoding. Sequence and revision metadata require exact storage and checked increment inside the writer transaction. Outcome checks and child cardinality preserve the typed shape; read-back and migration reject invalid shapes rather than coercing them.

One read transaction supplies page rows, total match count, continuation, and revision. Readers release it after each page. File-name ordering and literal search use the core normalization contract; scrub removes path-derived sort and search values. Direction and absent-value handling must preserve sequence-descending ties in both directions. Indexes require a query plan and measured benefit.

## Versions and degraded reads

The SQL schema version and serialized operational payload version are separate. From 3.0.0 onward, retained History migrations preserve identities, immutable facts, recording sequences, revision, and scrubbed-path absence. Schema version 4 records whether the application deliberately throttled each native run. It requires a fresh data directory for earlier pre-release schemas. Migration rehearsals do not require retaining pre-release decoders.

When a row is malformed or its operational payload version is unsupported, the engine reports degraded startup and suspends operational writes. A read-only connection can still query History while the driver holds the data-directory lock. The desktop History view uses that reader on a worker thread. Full release migration of queue state, saved analyses, and pending output transactions remains open. Any future repair must preserve assigned runtime IDs and settle pending output safely before writes resume.

## Persistence and recovery

Operational compaction stores a snapshot and deletes its covered log rows in one transaction at the existing quiescent writer barrier (ADR-009). History and its revisions are outside the snapshot. The encoded-byte triggers in ADR-009 are provisional until representative SQLite replay and snapshot measurements are available.

When operational replay fails, the app preserves the database and leaves pending output untouched. If SQLite cannot open the database or read its schema, startup fails with an error. Repair and salvage from database-level damage remain open. A directory from the file-journal preview requires pending work to be settled in that build before this preview can start in a separate directory.

The dedicated data-directory lock is acquired before settings or database reads and held for the engine lifetime (ADR-008). Database locking does not replace it. Installed Windows and Linux builds must prove contention and release after process death.

Durability settings must support publication after durable commit. Process aborts before and after COMMIT prove application atomicity and restart; they do not prove survival after loss of the operating system cache. The comparison records the pinned engine's durability guarantees, configuration, and checkpoint behaviour separately. Physical erasure remains outside the [logical scrub promise](../HISTORY.md#scrub-is-a-logical-transform-not-erasure).

## Engine evidence and open choices

The [storage workload](history-storage-workload.md) fixes M1, executable scenarios, 50,000 observations, timed operations, and two migration rehearsals. The comparison evaluated rusqlite and Turso with the same facts and scenario harness. The selected implementation uses rusqlite and removes the second engine from the build.

The production engine uses the [SQLite store](../../crates/crfty-engine/src/history_store/mod.rs) with bundled SQLite, write-ahead logging, and `synchronous=FULL`. A static field description maps observation facts to primitive columns and fallback evidence to ordered child rows, with required and inactive fields enforced by individual row checks. JSON is an in-memory mapping step; observations are never persisted as opaque JSON payloads. Numeric facts use eight-byte big-endian BLOBs; Change uses a 16-byte sign-adjusted encoding. Path rows retain tagged platform-native units independently of the facts.

The SQLite transaction writes core-encoded operational batches and their terminal observations together, and returns a durability token after COMMIT. The same pure checked batch fold serves live reduction, replay, and SQLite writes. It captures observations and separate path rows at each reportable terminal in delta order, using the run's frozen prepared media facts. The writer applies path recording to those rows and allocates sequences inside the transaction. Immutable failed observations retain only a typed failure kind, so deleting path rows leaves no free-form diagnostic to scrub. Runtime-ID reservations have separate exact metadata. The SQLite writer retains its validated replay at startup and advances that view only after commit. A storage failure invalidates the retained replay. Operational compaction replaces the snapshot and removes the covered rows in one transaction. Each operational SQL row holds one complete record of the required kind, and each log key agrees with its payload sequence; concatenating rows cannot repair malformed boundaries. A malformed row or unsupported operational payload leaves History queries available and refuses operational writes.

The [scenario runner](../../crates/crfty-engine/tests/history_storage.rs) executes every committed History scenario on SQLite. Focused tests cover physical row checks, exact numbers and continuation across signed integer limits, sequence exhaustion, sparse evidence, and platform-native paths. The [process fixture](../../crates/crfty-engine/tests/history_storage_crash.rs) aborts before and after terminal, import, and compaction commits and verifies reopened state, import retry, and lock release. These tests run in the workspace's all-features gate; they establish process-crash behaviour, while power-loss guarantees and installed-package behaviour remain separate evidence.

The [driver tests](../../crates/crfty-engine/src/driver.rs) abort the production driver on either side of a terminal commit and reopen both the operational state and the History observation. [Recovery tests](../../crates/crfty-engine/tests/durability.rs) track output settlement and degraded startup with the same store. A [real-media contract](../../crates/crfty-engine/tests/ab_av1_real_media.rs) verifies the retained conversion and observation after an engine restart. Installed Windows and Linux builds still need to demonstrate the selected engine's lock, packaging, and durability behaviour.

Released History migrations remain a separate required proof. The store initializes its pre-release schema and rejects unsupported SQL schema versions. Migration rehearsals must preserve existing queries, identifiers, sequences, revisions, and scrubbed paths. An interrupted migration must leave either the complete old schema or the complete new schema.

## Desktop first paint

The [desktop workload](../../crates/crfty-desktop/src/history/tests.rs) uses the [storage corpus](history-storage-workload.md#representative-volumes) of 35,000 native and 15,000 translated observations. Each trial reopens the engine before timing starts. The timer covers a fresh 900 × 520 egui view, its worker, a read transaction and the first populated frame. The test checks the accessible first row and the count of 44,750 matching observations. It polls every 5 ms. The headless harness excludes engine startup, GPU presentation and the window compositor.

On Debian 13 with four available CPUs on a Ryzen 5 5600X and an ext4 temporary directory, 21 release trials gave a median of 24.9 ms and a 95th percentile of 30.8 ms. Both were below the 100 ms guardrail. The trials share the operating system file cache.

SQLite’s query plan for the default view scans the observations table for the exact count. The page query walks `history_dated_DESC` in order and reads up to 51 matches to detect a continuation. For up to 50 rows, SQLite looks up each observation by its unique identity and uses owner indexes for attempts and paths. The count can grow in cost with the database even though the desktop receives a bounded page.

Run the measurement with a temporary directory on the filesystem under test.

```bash
cargo test -p crfty-desktop --release --locked history_first_paint -- --ignored --nocapture
```
