# History storage workload

The [SQLite store](history-storage.md) uses the M1 mapping. This workload defines the scenarios, measurements and upgrade rehearsals for that store.

## Purpose and boundary

Storage selection compares two candidate engines, Turso and SQLite through rusqlite, on identical facts. This note fixes those facts: the executable scenarios with their expected results, the representative volumes, the operations to time, two logical-to-relational mappings, and two schema changes to rehearse. The logical model, including the browse and evidence query contract, is durable truth in `docs/HISTORY.md` under "Logical model". Translated observation identity and import semantics are ADR-025.

The [selected authority](history-storage.md) is one database containing an operational row log and History tables in a shared transaction, retaining operational fold and replay. Environment and content collectors, export, and the historical estimator's query strategy do not gate it.

## Executable scenarios

The scenarios are hand-maintained spec data under `crates/crfty-core/tests/fixtures/history/scenarios/`, run by `crates/crfty-engine/tests/history_storage.rs`. Each file is a sequence of steps against an empty History, and every query step carries its expected result. A storage candidate passes when it executes every step and reproduces every expected result.

| Step | Meaning |
| --- | --- |
| `Record` | Commit one native terminal observation and its optional path row |
| `AbortedRecord` | A terminal commit that never became durable; nothing about it is visible afterwards |
| `Import` | Plan and commit one translated batch, or reject it whole, with the expected report |
| `Scrub` | Delete every path row |
| `Restart` | Close and reopen the store; every later result must equal the result before |
| `SetPathRecording` | Enable or disable path recording for later steps; it is writer input owned by settings, so it survives `Restart` and changes no revision |
| `Page` | One bounded browse query, optionally continuing from the previous page's cursor, with its expected identifiers, match count, continuation, and revision |
| `Detail` | One lookup by observation identifier with its expected recording sequence and paths; a found observation must read back exactly as its `Record` or `Import` step committed it |
| `Pairs` | One bounded read of prediction-pair evidence with its expected identifiers and continuation |

The expected sequences follow the gap-free rule in `docs/HISTORY.md`, so a candidate assigns them inside the committing transaction rather than from an engine counter such as SQLite `AUTOINCREMENT`, which a failed insert can advance. The test harness evaluates the steps against an in-memory reference so the expected results are proven self-consistent before any engine exists. That evaluator is test code only. The selected storage runs the same scenarios, and the in-memory reference is removed when it does.

The native scenarios cover repeated sources, a queue retry after failure, stopped and incomplete runs, a changed source at one path, a retained prediction pair among ineligible evidence, and recording with path recording disabled across a restart. The import scenarios cover sparse and pathless records, idempotent re-import, in-file and cross-import conflicts, whole-file rejection, scrub followed by re-import, and import with path recording disabled. The browse scenarios cover every order key in both directions, null-heavy ordering with ties, `Change` arithmetic that only exact truncation reproduces, keyset continuation including across a scrub, literal search containing `%` and `_`, and restart.

## Representative volumes

The decided guardrail is first paint under 100 milliseconds at 50,000 records. Selection builds that store with a deterministic generator from a fixed seed, in these proportions.

| Dimension | Volume |
| --- | --- |
| Observations | 50,000: 35,000 native and 15,000 translated |
| Native outcomes | 55 percent converted, 15 percent analyzed, 10 percent not worthwhile, 5 percent remuxed, 8 percent failed, 4 percent stopped, 3 percent incomplete |
| Translated outcomes | 70 percent converted, 20 percent not worthwhile, 10 percent analyzed |
| Sources | 70 percent of content keys observed once; the rest observed 2 to 20 times |
| Audio | One Advanced Audio Coding (AAC) stream per native source, with bitrate absent for every third content key. Translated conversions carry two streams. |
| Attempts | 1 to 11 per not-worthwhile observation; 0 to 5 failed fallback attempts per search |
| Trials | 2 to 9 per attempt, with a mean of 4.75, for analyzed, converted, not-worthwhile and stopped observations. A reused analysis holds none |
| Paths | 95 percent of native and 80 percent of translated observations hold a path row; converted and remuxed native rows also hold an output path |
| Absent facts | 10 percent of translated rows lack an update instant; 30 percent lack sizes or quality |

Native evidence has no assessment dimension. History records search, encode, and remux evidence only for a phase whose source matched, and records any other assessment as a source-conflict failure, so an unassessed or mismatched native observation cannot occur and the generator does not produce one.

Timed operations, each reported as median and 95th percentile over repeated runs:

1. Reopen after restart and read the first default page, which is `Date` descending with the default outcome filter and a limit of 100. This is the storage part of first paint only; the 100 millisecond guardrail is measured end to end, through the native command interface and rendered view, once the History view is connected.
2. The first page under each order key in both directions.
3. The 400th page under `Date` descending. Walk the preceding pages once, then time reads from the resulting cursor.
4. A search matching roughly 1 percent of rows.
5. A detail lookup by native and by translated identifier.
6. Reading every prediction pair in pages of 500.
7. One History observation insert, measured through its durability boundary. The driver crash tests cover the production transaction that also updates operations.
8. Importing 15,000 new translated records as one batch, re-importing the same batch, and importing it again with 150 conflicting records.
9. A scrub of every path row.

Run the [workload](../../crates/crfty-engine/tests/history_storage_workload.rs) on each target platform with its temporary directory on the filesystem under test.

```bash
cargo test -p crfty-engine --release --locked --features contract-test-fixture --test history_storage_workload -- --ignored --test-threads=1 --nocapture
```

The production workload reports the live writer's SQLite settings and file sizes. It also reopens and replays a store with bulk queue additions and removals, compacts at a quiescent barrier, and repeats the measurement from the equivalent snapshot. [Production measurements](history-storage.md#production-measurements) record these results separately from the engine comparison.

Correctness under crash is proven separately from timing. A terminal recording and an import batch are each interrupted before and after their durability boundary, and the reopened store holds all or none of each. A driver-level terminal test restarts the operational row log and asserts the terminal and observation together; the storage-only `AbortedRecord` step does not prove this boundary. Failure points also cover startup recovery, uncertain import retry, and operational compaction.

Candidates must round-trip full-range `u64` facts and prove every numeric order and continuation without precision loss. Additional boundary cases include `Date` and recording sequence across the signed 64-bit limit and `Change` with before 1 and after `i64::MAX`, whose negative result exceeds signed 64-bit range. A populated History store with an unsupported operational payload must remain browsable while operational writes stop. Runtime-ID continuity includes reservations that have no History observation.

## Linux release measurements

Both candidates completed the 50,000-record workload in release builds on Debian 13 and ext4 with four available CPUs on a Ryzen 5 5600X host. Both used synchronized write-ahead logging. The closed databases occupied 78,929,920 bytes with rusqlite and 78,942,208 bytes with Turso. Turso also left a 32-byte log.

| Operation | Rusqlite median / p95 | Turso median / p95 |
| --- | ---: | ---: |
| Reopen and read the first page | 10.6 / 11.6 ms | 14.9 / 15.3 ms |
| Read page 400 from its cursor | 12.8 / 13.2 ms | 28.0 / 28.5 ms |
| Search about 1 percent of rows | 31.6 / 33.3 ms | 56.9 / 58.3 ms |
| Import 15,000 new records | 8.26 / 8.30 s | 132.29 / 135.86 s |
| Re-import the same records | 2.37 / 2.41 s | 14.90 / 14.95 s |
| Import with 150 conflicts | 2.35 / 2.37 s | 14.71 / 14.86 s |
| Record one terminal observation | 15.4 / 27.6 ms | 32.0 / 32.5 ms |
| Scrub every path | 94.6 / 97.5 ms | 165.4 / 165.6 ms |

Reads used 21 trials per operation and writes used three. These runs used an earlier record shape in which search, encode, and remux evidence also carried a nullable assessment column, and 40 percent of native searches left it empty. End-to-end first paint, Windows packaging, and migration rehearsals remain acceptance checks.

## Search trial storage

This measurement builds two 50,000-record stores from the same corpus. Only one stores its [search trials](../HISTORY.md#search-trials). The mean of 4.75 trials per attempt follows the [measured searches](history-content-evidence-research.md#attempt-ladders), which completed 95 trials over 20 attempts.

| Store | Closed database |
| --- | ---: |
| Without trials | 89,997,312 bytes |
| With 420,805 trials in 89,594 attempts | 128,028,672 bytes |

Trials add 38,031,360 bytes, or 424 bytes per attempt and 90 bytes per trial. These figures include the attempt rows and page overhead. A library of 1,000 files searched once at one target would add about 0.4 MB.

| Read | Without trials, median / p95 | With trials, median / p95 |
| --- | ---: | ---: |
| First page of 1 record with details | 10.7 / 11.2 ms | 10.7 / 11.1 ms |
| First page of 50 records with details | 12.1 / 12.3 ms | 12.1 / 12.2 ms |
| First page of 200 records with details | 15.9 / 16.3 ms | 15.9 / 16.1 ms |
| Statistics | 402.6 / 410.7 ms | 403.8 / 409.5 ms |
| Trials of one run | | 0.16 / 0.18 ms |

Page and Statistics reads never query the trial tables, and the results show no added cost. The release build ran on Debian 13 with four available CPUs on a Ryzen 5 5600X, a tmpfs temporary directory and the file cache intact. Each read used 21 trials that alternated between the stores. Terminal write time with trials and cold reads remain unmeasured.

```bash
cargo test -p crfty-engine --release --locked --features contract-test-fixture --test history_storage_workload search_trials_cost -- --ignored --nocapture
```

## Candidate mappings

Both mappings hold identical facts and pass the same scenarios. Neither uses an opaque payload column. Enumerations map to text discriminants, fallback attempts are ordered child rows, and path rows are a child table in both.

**M1, one observation table.** One row per observation carries the identity, recording sequence, outcome discriminant, source facts, instants, and every outcome's evidence as nullable columns. Row-level check constraints state which columns each outcome requires and forbids. The recording transaction also enforces cardinality across child rows, including the required nonempty not-worthwhile attempt list.

**M2, evidence tables.** One narrow observation row carries identity, sequence, outcome, source facts, and instants. Search, encode, remux, not-worthwhile, failure, and translated evidence live in one-to-at-most-one tables keyed by sequence.

| Concern | M1 | M2 |
| --- | --- | --- |
| Outcome shape integrity | Row checks enforce required and forbidden columns; child-row cardinality needs transaction-level enforcement | Evidence-row cardinality needs triggers or transaction-level validation; child-row cardinality needs transaction-level enforcement |
| Browse page | The observation row plus the path row | Also joins encode, remux, search, and translated evidence |
| Order-key indexes | `Date`, `Recorded`, `Before`, `After`, `Change`, `Quality`, and `Took` index one table; `File` indexes the path table | `After`, `Change`, `Quality`, and `Took` live in evidence tables, so no single index serves those ordered pages |
| Width | Wide rows, most columns null for any one outcome | Narrow rows |
| Additive field | One nullable or defaulted column | One column on the owning evidence table |

M1 is selected by this analysis and M2 is rejected without measurement. M1 enforces outcome-specific columns with row checks, while M2 needs cross-table enforcement for its evidence rows; both need cross-row enforcement for nonempty fallback attempts. Four of the eight orders also lose single-table index support under M2. M1's null density costs little in SQLite's record format. Selection runs both engines on M1.

## Rehearsed changes

The [test fixture](../../crates/crfty-engine/src/history_store/workload/upgrade.rs) creates two synthetic predecessor schemas by omitting columns from populated observations. Each rehearsal rebuilds the table with the production constraints and indexes. One transaction copies the facts, checks child and path references and sets the schema version. Before commit, the [production decoder](../../crates/crfty-engine/src/history_store/records.rs) reads the rebuilt observations in bounded batches. A mismatched identity, a gap in a child list or recording sequence, or an incorrect recording high-water mark rolls back the rebuild. The application accepts neither synthetic version.

- The throttling rehearsal starts with runs that predate deliberate throttling. It sets the flag to false for native observations and leaves it absent for imports.
- The metric rehearsal restores VMAF on native analysis profiles, conversion searches, unsuccessful fallback ranges and search trials. Imported observations retain their V2 origin and units. The enclosing record names the metric once, as required by ADR-022.

The [scenario runner](../../crates/crfty-engine/tests/history_storage.rs) repeats every scenario for each change. It carries cursors across upgrades and compares decoded observations, pages and prediction pairs with the fixture expectations. A separate test checks the trials of a throttled search interrupted by a source conflict.

The [crash test](../../crates/crfty-engine/tests/history_storage_crash.rs) aborts a child before the transaction, after dropping the old table, just before commit and just after commit. The first three cases require a complete predecessor that can retry. The last case must open directly. Both paths retry the original imports and continue a file-name cursor from a named observation into scrubbed records. The test checks their order, facts and remaining paths and the next recording sequence. It then reserves another job, commits it and reopens the store. The new claim and run IDs must follow those of a released reservation that left no observation.

The [volume test](../../crates/crfty-engine/tests/history_storage_workload.rs) compares all rows in both directions for observations, child facts, search attempts and trials, paths and metadata. It reuses a cursor from the original 50,000-record store. Run the smaller checks and the volume test separately.

```bash
cargo test --locked -p crfty-engine --features contract-test-fixture --test history_storage --test history_storage_crash
cargo test --locked -p crfty-engine --features contract-test-fixture --test history_storage_workload populated_upgrade_workload -- --ignored
```
