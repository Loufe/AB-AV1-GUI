---
status: accepted
date: 2026-07-20
---

# Scrub paths inside the log sink

## Context and problem statement

Log lines routinely embed file paths, and paths identify people. In V3, `tracing` events fan out through layers that format independently. Every line written to disk must pass through the configured path filter when it is enabled. Settings changes must also retarget the scrubber and the log directory at runtime without restarting the subscriber. V2 hash parity lets recognized filenames and normalized folders be compared between releases.

## Decision drivers

* Apply path masking to every formatted line written by the subscriber when enabled
* Use the saved masking setting when the first log file opens
* Runtime reconfiguration (toggle, folder placeholders, log directory) without tearing down the tracing subscriber
* Hash parity with V2 so `tools/hash_lookup.py`-style reverse lookup spans eras
* Workspace lint policy: no `unwrap`/`expect`/indexing in production code

## Considered options

* `tracing-subscriber` reload handles that swap filter/writer layers on change
* A scrubbing `Layer` that rewrites event fields before the fmt layers
* One process-global sink (`OnceLock<Arc<LogControl>>`) whose `MakeWriter` scrubs complete lines inside the write path, mutated in place on reconfigure

## Decision outcome

Chosen option: **one process-global sink that masks paths inside the write path**. The subscriber's layers are installed once. Everything a setting can alter (masking toggle, configured-folder placeholders, target directory, open file) lives behind one sink mutex. The driver loads the settings under the data-directory lock, then initializes the sink with the saved toggle. `reconfigure` runs only after a settings write durably succeeds. Directory changes open the new file before swapping, so a failure keeps the existing sink. Sink-internal failures report directly to stderr because emitting through `tracing` inside the write path would deadlock on the sink mutex.

The filter handles quoted structured path fields and common path and video filename patterns in free text. Unrecognized paths can remain. The hashes are unsalted and can link entries with candidate names. Settings describes the filter as masking recognized paths.

Retroactive scrubbing (`scrub_log_files`) reuses the same filter under the sink lock. It closes the active file, atomically rewrites matching regular CRFty launch and rolled logs in the active folder, and reopens the active file in append mode. Already masked tokens stay intact on subsequent scrubs. The result counts examined, rewritten, and failed files.

### Consequences

* Good: Both file and stderr output from the subscriber use the same filter
* Good: No reload-handle plumbing; reconfiguration is one mutex-guarded update
* Good: V2 and V3 hashes are interchangeable, verified by frozen parity vectors
* Bad: Every logged line pays a regex pass while anonymization is on
* Bad: Global subscriber initialization is process-wide. Tests use an isolated subscriber and sink to exercise formatted writes and scrubbing

## More information

See `docs/design/lifecycle.md` (startup order) and ADR-002 (the driver as sole settings owner). Detection patterns and hash parity vectors live in `crfty-engine/src/logging/privacy.rs`.
