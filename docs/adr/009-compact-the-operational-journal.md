---
status: accepted
date: 2026-07-20
---

# Compact the operational journal

## Context and problem statement

The append-only operational row log (ADR-004) accumulates redundant deltas and increases startup replay cost. Compaction must preserve the entire folded operational state, runtime identifiers, and History.

## Decision drivers

* Preserve replay equivalence and sequence continuity
* Leave either a complete previous state or a complete compacted state after an interruption
* Run only when the queue and session are quiescent
* Keep History facts and revisions outside operational snapshots

## Considered options

* Replay the full operational log at every startup
* Store a snapshot in a separate file and trim the row log
* Replace the snapshot and clear covered rows in one database transaction

## Decision outcome

The driver compacts at its idle writer barrier after the session settles and every reservation and claim is closed. It writes one versioned snapshot with the sequence of the next durable transition and deletes the rows included in that snapshot within the same transaction. The writer keeps its previous view until commit. History, runtime-ID metadata, and operational sequence metadata survive each compaction unchanged. Startup uses the metadata to check a snapshot and its replayed tail.

The driver measures encoded bytes in the delta tail. It considers compaction at 64 MiB once the tail is four times the serialized live state, and at 256 MiB regardless of ratio. Failed attempts back off before retry. The limits are subject to measurement of representative SQLite replay and snapshot costs.

### Consequences

* Good: Restart folds a snapshot and ordered tail to the same state as the complete log
* Good: A process interruption cannot commit half of a compaction
* Bad: Sustained queue activity can delay compaction beyond the size trigger

## More information

See ADR-002, ADR-004, ADR-008, and [History storage](../design/history-storage.md).
