---
status: accepted
date: 2026-07-19
---

# Centralize mutation in a driver reducer

## Context and problem statement

The application coordinates UI commands, scans, long-running conversions, durable history, and high-rate telemetry. Sharing mutable containers would require lock ordering and notification rules to remain correct by convention.

## Decision drivers

* Make state ownership structural rather than documentary
* Preserve command ordering and read-your-writes behaviour
* Keep durable transitions lossless without letting telemetry block child pipes
* Make state transitions deterministic and replayable

## Considered options

* Lock-based shared state
* An actor framework and multiple state owners
* One synchronous driver owning state and applying a pure reducer
* Make the core and the driver async throughout (rejected: only Windows process supervision needs Tokio for the Job wrapper. State ownership stays synchronous)
* Accept one command per settings field (rejected: sprawl observed in the field, where a comparable application grew a command per knob; one settings object means one command, applied and emitted only after the write durably succeeds)

## Decision outcome

Chosen option: **One synchronous driver plus a pure reducer**, because it eliminates lock ordering and makes mutation, persistence, and notification a single ordered flow.

Commands enter through a bounded lossless channel. High-rate telemetry uses a separate coalescing path. The reducer performs no I/O or clock access and returns either applied deltas, effects, and a success reply or a reason-only rejection. A rejection has no place to retain changes or work, and an applied command cannot carry a rejection reply. Each command succeeds with one fixed reply shape, and most succeed with no payload. A submitter receives the payload of the command it sent, or a failure: rejected, durability unknown, or never delivered. It never matches a success that another command produces. The driver emits the caller's rejection and one stream notice from that single reason. The driver performs two effects itself, the settings write and its own stop. It hands the rest to the job supervisor after the batch commits, so neither side receives work that belongs to the other. Settings writes form separate batches so a failed write can discard all provisional changes and restore both committed settings and Analysis rows before publication.

Claim and run IDs are allocated together by the reducer when it reserves a queue item. The reservation advances a durable high-water mark; finishing, retrying, removing, or compacting work never lowers it. Journal replay preserves the established upper bound of 2^53 − 1. Exhaustion rejects another reservation without preventing startup or inspection. Replay requires the next pair, and snapshot loading checks the mark against retained identities. This guarantee covers the continuing store; restoring an older backup also restores its allocation history.

### Consequences

* Good: No shared mutable application state or deadlock analysis
* Good: Reducer sequence tests can cover queue and session edge cases
* Bad: Long I/O must be expressed as effects and return results as commands

## More information

See `docs/ARCHITECTURE.md` (the driver loop, command lanes, and effect discipline) and ADR-001.
