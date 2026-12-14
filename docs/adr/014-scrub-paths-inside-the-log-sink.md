---
status: accepted
date: 2026-07-20
---

# Scrub paths inside the log sink

## Context and problem statement

Log lines routinely embed file paths, and paths identify people. In V3, `tracing` events fan out through layers that format independently. Every line written to disk must pass through the configured path filter when it is enabled. Settings changes must also retarget the scrubber and the log directory at runtime without restarting the subscriber. V2 hash parity lets recognized filenames and normalized folders be compared between releases.

Process diagnostics and failure text carry the same paths into the journal, analysis results and the wire. They must use the same privacy rules and the same placeholders as the log, so a rule changes in one place.

## Decision drivers

* Apply path masking to every formatted line written by the subscriber when enabled
* Use the saved masking setting when the first log file opens
* Runtime reconfiguration (toggle, folder placeholders, log directory) without tearing down the tracing subscriber
* Hash parity with V2 so `tools/hash_lookup.py`-style reverse lookup spans eras
* One module decides what is redacted and how it is written, with one placeholder vocabulary for logs and diagnostics
* A durable diagnostic never contains a path the run knows
* Workspace lint policy: no `unwrap`/`expect`/indexing in production code

## Considered options

* `tracing-subscriber` reload handles that swap filter/writer layers on change
* A scrubbing `Layer` that rewrites event fields before the fmt layers
* One process-global sink (`OnceLock<Arc<LogControl>>`) whose `MakeWriter` scrubs complete lines inside the write path, mutated in place on reconfigure

## Decision outcome

Chosen option: **one process-global sink that masks paths inside the write path**. The subscriber installs its layers once. The driver loads Settings under the data-directory lock and initializes the sink with the saved toggle. After a Settings write succeeds, the driver applies the masking toggle and folder placeholders. It opens the new file before switching directories, so a failed switch keeps the existing file sink and the next Settings write can retry. Sink failures report directly to stderr because emitting through `tracing` from the write path would re-enter the sink.

The filter handles quoted structured path fields and common path and video filename patterns in free text. Unrecognized paths can remain. The hashes are unsalted and can link entries with candidate names. Settings describes the filter as masking recognized paths.

One regex alternation finds every detection pattern in a single left-to-right pass, and a line without a match is written without a copy. V2 ran one pass per pattern, so a later pattern could hash a pseudonym that an earlier one had written. The single pass hashes the original text once. Output is unchanged wherever matches do not overlap. Where they overlap, the file pseudonym is now the V2 hash of the real file name instead of a hash of a hash.

Retroactive scrubbing (`scrub_log_files`) takes a snapshot of the filter and active directory under the state lock. A maintenance lock excludes pruning, directory switches, and other scrubs. A file lock protects the active launch and its rolled files from concurrent appends and rotation. The scrub closes the active file, atomically rewrites matching regular CRFty launch and rolled logs, and reopens the active file in append mode. Already masked tokens stay intact on subsequent scrubs. The result counts examined, rewritten, and failed files.

Stderr uses the state lock and receives each event before the file layer. File writes resume when the active file reopens. The scrub continues through earlier launches.

The log filter shares its module with known-path redaction for process output and failure text. That rule replaces the paths a run knows with placeholders rather than hashes. Captured stderr is redacted as bytes arrive, before the diagnostic tail is bounded, so the tail edge cannot cut through a path and keep a recognizable fragment. A stream that ends partway through a known path has that fragment redacted too. Complete failure text is redacted before it becomes a durable diagnostic. Its trailing text is kept even if it begins like a known path, because nothing was cut off.

### Consequences

* Good: Both file and stderr output from the subscriber use the same filter
* Good: Settings changes apply without rebuilding subscriber layers
* Good: V2 and V3 hashes are interchangeable, verified by frozen parity vectors
* Good: Logs, captured diagnostics and failure text write the same placeholders, defined once
* Bad: Every logged line pays one regex pass while anonymization is on
* Bad: Global subscriber initialization is process-wide. Tests use an isolated subscriber and sink to exercise formatted writes and scrubbing

## More information

See `docs/design/lifecycle.md` (startup order) and ADR-002 (the driver as sole settings owner). The rules, detection patterns, placeholders and hash parity vectors live in `crfty-engine/src/redaction.rs` and its submodules.

### Placeholders

Every placeholder is enclosed in angle brackets. The log detection patterns exclude `<` and `>`, so a placeholder is never read as part of a path when a log is scrubbed again.

| Placeholder | Stands for |
| --- | --- |
| `<input>` | The full path of the media a run or probe reads |
| `<media>` | That media's file name without its folder; `<media>.sample` prefixes ab-av1 sample names |
| `<staging>` | The partial file an encode or remux writes before it settles |
| `<output>` | The settled output file |
| `<temporary>` | A search run's private workspace directory |
| `<input-folder>` | The input folder configured in Settings, in log lines |
| `<output-folder>` | The output folder configured in Settings, in log lines |
| `<unknown>` | The empty folder of a log path at the filesystem root, or an empty quoted path field |

Log lines write other recognized paths as V2-compatible pseudonyms: `folder_` or `file_` followed by 12 hex characters of the BLAKE2b hash, with the file extension kept.

### Where redaction applies

| Producer | Rule | Placeholders | Destination |
| --- | --- | --- | --- |
| Log sink, live and retroactive | Pattern masking with hashes, when enabled | `<input-folder>`, `<output-folder>`, `<unknown>`, hashes | Log files and stderr |
| ab-av1 search stderr | Known paths as bytes arrive | `<input>`, `<media>`, `<temporary>` | Job failure diagnostic in the journal |
| FFmpeg encode and remux stderr | Known paths as bytes arrive | `<input>`, `<media>`, `<staging>` | Job failure diagnostic in the journal |
| ffprobe media and packet probes | Known paths as bytes arrive | `<input>`, `<media>` | Analysis scan failure, queue inspection and output verification diagnostics |
| Coordinator cleanup, remux and output failures | Known paths in complete text | `<input>`, `<staging>`, `<output>` | Job failure diagnostic in the journal |

The session-start capability probe runs tools against synthetic inputs and redacts nothing. Remote projections drop engine diagnostics before they reach the wire.

### Single-pass measurement

A throwaway test scrubbed a synthetic corpus of 2,000 formatted log lines with the old per-pattern passes and the single pass in the same process. The corpus had 1,200 lines without paths and 800 lines with structured path fields, quoted names, Windows, UNC and Unix paths, and bare video file names. Each figure is the minimum time of nine runs per round and held within 2% across three rounds, in the unoptimized development profile:

| Lines | Per-pattern passes | Single pass |
| --- | --- | --- |
| All | 34.3 µs per line | 14.9 µs per line |
| Without paths | 16.4 µs per line | 3.1 µs per line |
| With paths | 60.6 µs per line | 32.5 µs per line |

The single pass changed the output of 300 lines, all free-text Windows, UNC and Unix paths after the event target prefix, where the per-pattern passes had hashed their own pseudonyms.
