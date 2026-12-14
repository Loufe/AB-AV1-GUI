---
status: accepted
date: 2026-09-30
---

# Import history as keyed translated observations

## Context and problem statement

ADR-024 makes one immutable observation the unit of History. Translated observations require an identity that survives path scrubbing and repeated exports. V2 keeps a record per path hash but lacks a content identity, a trusted execution profile, and sometimes a readable path or recorded instant.

V2 History import needs deterministic duplicate, conflict, and rejection outcomes. It must preserve the source facts the records actually hold and leave current queue decisions to V3 evidence.

## Decision drivers

* Re-importing the same file must change nothing, so an uncertain commit can be retried safely
* A re-export whose record under a key has changed must surface as a conflict rather than as a second record of the same work
* Identity must survive scrub and must never be a readable path
* A translated observation must claim only what its V2 record holds: no content key, toolchain, operation, or instant that the record never had
* Imported evidence must never gain native standing or reusable analysis, because its toolchain, preset, and decode mode cannot be established after the fact (estimation E4)
* Imported evidence must never suppress required work, because a V2 verdict was reached by an unestablished toolchain about a file V3 has not observed
* Anonymized V2 histories hold real evidence and should not be discarded for lacking a readable path

## Considered options

* Keyed translated observations without adoption, keyed by the V2 record's own primary key, its path hash, under a V2 origin
* Keyed translated observations that still adopt onto content records when a queued file matches their path
* Translated observations keyed by the normalized readable path
* Translated observations keyed by a digest over the record's facts
* Translated observations keyed by the path hash combined with the recorded instant

## Decision outcome

Chosen option: **keyed translated observations without adoption, keyed by the V2 path hash under a V2 origin**. V2 stores exactly one record per path hash, so the key is stable across re-exports of one history, carries no readable path, and exists even for records V2 had already anonymized.

Adoption would let a verdict from an unestablished toolchain decide what V3 does with a file. A readable-path key would disappear during a scrub. A digest over the facts would make every change a new observation and double count re-exports. Including the last update in the key would have the same effect because V2 rewrote that instant on rescans. V2 also wrote the instant as naive local time, so exporting from a different timezone could shift those keys.

Mechanics, fixed by this record:

* A translated observation is identified by the pair of `ImportOrigin::V2History` and a `RecordKey` of exactly 16 lowercase hexadecimal characters, the V2 `path_hash`. Any other key shape does not deserialize, so a path cannot become an identity.
* The exchange file uses `import_version` 2 and requires `record_key` for each record. The readable path is optional. The format describes decided work through converted, not-worthwhile, and analyzed outcomes.
* The converter emits the path hash as the key, omits scan-only records, preserves anonymized decisions as pathless records, and orders the output by key. For a converted record, an AV1 codec or equal known source and output sizes can indicate that a V2 rescan replaced source metadata with output metadata. When either holds, the converter omits source size, codec, dimensions, and duration together. These signals can also match an untouched source. Retained source metadata is V2-reported. The converter derives `updated_at_ms` only from the last update.
* A translated observation holds a sparse source (codec, dimensions, duration, size), an outcome of converted, not worthwhile, or analyzed with the quality and sizes the record held, and an optional update instant. The update instant is the V2 record's last update and may postdate the decision, because V2 rewrote it on rescans. The observation has no content key, tool revisions, operation, or start instant. An absent instant stays absent and is never replaced by the import instant or the first-seen instant.
* Import is strict. The file is parsed and every record validated before anything is planned, and one invalid record rejects the whole file with nothing written. A valid file is planned in record order. A new identity inserts, and an identity already present with identical facts is a duplicate. An identity present with different facts is a conflict: the existing observation stands, and the incoming record is reported as changed since its first import and dropped. Records earlier in the same file count as present. Paths never take part in the comparison.
* The driver commits each import in one standalone SQLite transaction at its idle writer boundary. Inserts advance the History revision and publish a change event after commit. Duplicate-only imports leave the revision unchanged and preserve scrubbed paths. Inserts include path rows only when path recording is enabled.
* Translated observations contribute only through the imported-fact accessor. Statistics reads them through a SQLite worker and labels their cohort separately because imported keys and native content identities cannot be joined. The estimation design uses imported evidence as a cold-start prior without a known toolchain. Operational standing, Analysis levels, and reusable analysis use native evidence.

Import assumes the one-time move this format exists for: a V2 history that is no longer in use, exported on the machine that produced it. Continuing to use V2 after an import, exporting elsewhere, or merging histories from two installations that share absolute paths all surface as conflicts, and the first import's facts stand.

### Consequences

* Good: Re-import is idempotent by construction, so an uncertain import commit can be retried without harm
* Good: Anonymized V2 records import as pathless evidence instead of being dropped by the converter
* Good: A record with a missing update retains that absence through export and import
* Bad: A file V2 judged not worthwhile is queueable again, and converting it repeats the full fallback search that V2 already ran
* Bad: Analysis rows no longer show an imported historical level, and a V2-converted file shows no standing until V3 observes it
* Bad: A V2-converted source outside replace mode is protected from reconversion only by the existing-output check
* Bad: A conflict keeps the first import's facts, and no correction path exists for an imported observation short of a store reset
* Bad: Imported and native evidence about the same file cannot be joined, so file-counting aggregates may count that file once in each cohort
* Bad: A record key is an unsalted 64-bit digest of the V2 path and survives scrub, so anyone holding candidate paths can recompute and match it; a scrubbed store with translated observations is pseudonymous, not anonymous

## More information

See the [History model](../HISTORY.md), [exchange file](../HISTORY_IMPORT.md), [estimation design](../design/estimation.md), and [storage workload](../design/history-storage-workload.md). ADR-024 defines the observation unit and ADR-022 defines the metric that imported quality values inherit from their origin. `crfty_core::Observation::imported_fact` supplies cohort facts, and `crfty_core::plan_import` classifies each candidate before commit.
