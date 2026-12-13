# Media probe boundaries

CRFty directly supervises its media inspection and session-start capability probes with bounded stdout, bounded stderr, concurrent readers, and per-invocation deadlines. Cancellation stops their process group or Windows Job before the terminal report is published.

Basic Scan, queue inspection, and output verification share one media probe. It masks the probed path and filename as stderr arrives, before retaining the diagnostic tail. This keeps the tail boundary from exposing part of a path. The truncation flag reports whether the tail dropped any bytes after masking.

Official ab-av1 is an external CLI. Its internal FFprobe invocations and local input sniff remain upstream implementation details: CRFty does not impose an individual timeout or memory-capture limit on them and does not expose the former patched library's probe-error categories. Stopping the outer CLI cancels that whole operation, including a blocked internal read. See the [process boundary](design/ab-av1-process-boundary.md).

The session-start synthetic quality search has an outer deadline and verifies the required JSON contract against the selected executable. Its timeout, launch, and supervision failures remain typed capability failures. Ordinary quality searches have cooperative cancellation without a fixed deadline.

The alpha deadline applies at the process boundary CRFty controls. The CLI reports completed trials without reporting the start or end of individual reads. Silence can mean a slow sample on a healthy machine. An inactivity timer could terminate that work, so an ordinary search can remain blocked until Force Stop or shutdown.

## Executable checks

* `media_probe` exercises direct inspection and output verification with deadline expiry, cancellation and descendant cleanup.
* `tool_availability` stalls the synthetic search inside a configured ffprobe. It checks the typed capability timeout, stopped heartbeat and successful session restart.
* `ab_av1_cli` stalls the CLI fixture in a pipe read or a configured ffprobe before the first trial and after a trial. Force Stop must settle the operation and allow another search on the same runtime.
* The opt-in `ab_av1_real_media` test runs the official CLI with a blocked inspector, then uses real tools on the same runtime.

Real-process contracts cover invalid and oversized JSON, missing or conflicting terminal results, noisy concurrent output, cancellation, inherited-pipe descendants, reader failure, and reuse after cancellation or an injected telemetry panic. Real-media contracts exercise official ab-av1 0.11.7 and a real FFmpeg build, including configured tool paths with spaces and Unicode. The [containment contract](PROCESS_CONTAINMENT.md) states the platform limits.
