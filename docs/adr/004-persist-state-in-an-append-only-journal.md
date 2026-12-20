---
status: accepted
date: 2026-07-19
---

# Persist state in an append-only journal

## Context and problem statement

Queue and History mutations must survive crashes without allowing the UI to display state that was never made durable. A reportable terminal and its immutable observation must commit together. From 3.0.0 onward, History must survive released-version upgrades. The synchronous driver already owns transactions, and the storage engine must preserve that ownership.

## Decision drivers

* Make durable transitions recoverable and inspectable
* Preserve privacy scrub and redaction behaviour
* Maintain write-ahead ordering between persistence and UI deltas
* Commit operational completion and History through one authority
* Give released History data an explicit migratable physical format
* Retain the reducer, fold, and single writer

## Considered options

* One database containing an operational delta row log and relational History tables
* One database containing fully relational operational state and History
* File journal as authority with a rebuildable SQL History index
* File journal as authority with History held in memory
* Independently committed file journal and History database

## Decision outcome

Chosen option: **one database containing an append-only operational row log and relational History tables**. Each durable transition occupies one log row. The driver commits all rows from a batch and their reportable terminal facts in one database transaction. This preserves fold and replay while separating History's physical schema from serialized operational Rust types. Use SQLite through rusqlite. Both candidates met the Linux comparison contract, and rusqlite has the better measured performance and fits the synchronous writer.

The terminal transaction commits the operational batch, observation and child evidence, optional path row, recording sequence, History revision, and any runtime-ID reservation. The same driver commits translated History imports in standalone transactions at its idle writer boundary (ADR-025). Only a durable commit permits publication. Ephemeral telemetry is never persisted. Compaction retains an operational snapshot and tail and leaves immutable observations intact (ADR-009). A database transaction lock does not replace the data-directory lock (ADR-008).

Runtime-ID continuity must survive independently of an incompatible operational snapshot. Runs that stop after reservation receive identities without observations. Each batch commits the runtime high-water mark and the next operational sequence alongside its payload. Startup requires both values to agree with replay so a valid prefix cannot hide an absent final batch. The SQL schema version and operational payload version are separate. Each batch also stamps the payload version and whether work and output references have settled. Unsupported operational payloads leave History readable. Only an [explicit local reset](027-discard-incompatible-operational-state.md) can discard unavailable operations.

The driver opens the SQLite store under the engine lock and uses it for live commits and startup recovery. When operational validation fails with readable metadata, the driver preserves the rows, suspends queue edits and filesystem recovery, and serves History over read-only connections. Privacy preferences and local scrubbing stay available independently of journal replay. The driver refuses startup when it cannot read the database, schema, or required metadata. The writer uses write-ahead logging with `synchronous=FULL`. [History storage](../design/history-storage.md) describes checkpointing, hardware assumptions, and executable recovery evidence.

### Consequences

* Good: State after restart equals the fold of durable deltas
* Good: Write-ahead ordering can be enforced by types and sequence tests
* Good: Completion and its observation have one durability boundary
* Good: History has an explicit schema that can migrate across released versions
* Bad: Logical validation can detect missing operations and inconsistent metadata. Repair after database corruption needs a separate design.
* Bad: Discarding incompatible operational payloads loses pending work and cached analyses

## More information

See ADR-002 (driver ownership), ADR-008 (data-directory lock), ADR-009 (compaction), [History](../HISTORY.md), and [the storage comparison workload](../design/history-storage-workload.md).
