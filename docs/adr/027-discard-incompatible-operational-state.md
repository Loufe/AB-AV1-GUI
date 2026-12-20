---
status: accepted
date: 2026-12-20
---

# Discard incompatible operational state with local consent

## Context and problem statement

An incompatible queue can strand a user with readable History and no way to resume conversions. Pending output transactions may be the only record of a staged file or a replacement already on disk. A clean shutdown can leave work pending when media tools are unavailable.

## Decision drivers

* Preserve released History and the runtime identities allocated even to reservations without an observation.
* Never act on media from an operational record that the engine cannot validate.
* Let the user finish recovery with a compatible build before abandoning work.

## Considered options

* Maintain readers and migrations for every operational format.
* Discard incompatible state automatically.
* Keep incompatible stores read-only indefinitely.
* Require explicit local consent to replace an unavailable journal.

## Decision outcome

Require **explicit local consent** to replace an older, newer or damaged operational journal. The engine never migrates operational payloads. With a readable History schema it checks the journal version in SQL before decoding any operational record. A matching version must replay in full and agree with the metadata. SQLite read failures cannot authorize a reset.

Every batch commits the journal version and a settlement flag alongside the runtime and sequence counters. Settlement requires no reserved, claimed or running items, no remote holds and no queue reference to a retained or conflicted output. The flag informs the warning. It never authorizes a reset or a filesystem action.

Under the data-directory lock, reset rechecks eligibility and writes a validated empty snapshot, removes the old log and stamps the metadata in one SQLite transaction. The next operational sequence continues. The runtime counter stays at least as high as its stored value and the greatest native run ID in History. A complete replay of the current format also sets a lower bound for both counters when they disagree with SQL. Foreign and incomplete payloads contribute nothing. Queue item IDs can restart because only operational records reference them.

For upgrades between released History schemas, check operational compatibility before changing the database. If a reset is required, defer the History migration until consent and commit both changes and their version stamps in one transaction. This keeps the previous build usable if the user declines. Preview schemas have no migration path.

### Consequences

* History, Statistics, recording order, revision and scrubbed paths survive reset.
* The user loses the queue, cached analyses, verdicts and output recovery references. Staged files may remain on disk. A promoted output without a committed observation stays absent from History.
* Reset neither scans for media nor makes backups. Only normal recovery with a fully replayed journal can settle recorded output transactions.

## More information

See [journal persistence](004-persist-state-in-an-append-only-journal.md), [output transactions](020-own-output-promotion-as-a-journaled-transaction.md) and [History storage](../design/history-storage.md#versions-and-degraded-reads).
