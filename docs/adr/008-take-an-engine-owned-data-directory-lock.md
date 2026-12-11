---
status: accepted
date: 2026-07-20
---

# Take an engine-owned data-directory lock

## Context and problem statement

The engine has one writer across all processes (ADR-002, ADR-004). Exclusive ownership also covers settings initialization, recovery of pending output, and filesystem work. SQLite transaction locks cover database writes. The application data directory needs a lock that covers all these operations and lasts until engine work settles.

## Decision drivers

* Exclusivity must span startup, storage, output recovery, and shutdown
* A second instance must fail with a distinct, user-explainable state
* The lock must vanish with the process, with no stale-state recovery logic
* No new dependencies

## Considered options

* Rely on SQLite write locks
* ui-toolkit single-instance support in the desktop shell
* Exclusive OS lock on a dedicated lock file in the data directory, acquired by the driver before any durable state is read

## Decision outcome

Chosen option: **a dedicated lock file (`crfty.lock`) in the data directory**, locked exclusively via `std::fs::File::try_lock` and held by the engine until its writer, workers, and History readers settle. Acquisition precedes settings and database reads. `TryLockError::WouldBlock` maps to the typed `AlreadyRunning` startup error.

The held OS lock is the signal, never the file's existence: the file is left behind on exit, and a leftover file from a dead process locks cleanly on the next start. No unlock, cleanup, or staleness protocol exists.

### Consequences

* Good: Connection and worker lifetimes can differ while the lock stays held
* Good: Second-instance behaviour is a typed state, testable end to end
* Good: Advisory locks release on process death, so crashes need no recovery path
* Bad: The lock is advisory; non-cooperating processes are not blocked (they never were: this guards against a CRFty second instance, not tampering)

## More information

See `docs/design/lifecycle.md` (startup order and shutdown), `docs/design/prior-art.md` (the headless single-instance lesson), and ADR-004.
