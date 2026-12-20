# Testing strategy

Pure Rust tests cover the reducer, shared folds, projections, and validation. Engine contracts also use real child processes and filesystem fixtures. Desktop tests exercise native widgets through the egui accessibility tree, plus the typed integration with the existing engine.

## Local checks

```bash
uvx pytest tools/test_export_history_v3.py
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo deny check bans licenses sources
cargo deny --target x86_64-unknown-linux-gnu check advisories
cargo deny --target x86_64-pc-windows-msvc check advisories
rumdl check . --deny-config-warnings
vale --glob='!{**/AGENTS.md,**/CLAUDE.md,docs/templates/*.md}' --minAlertLevel=error README.md docs
```

Rust tests use the production lint policy. Keep reusable JSON fixtures for domain decisions and process protocols. Run fixture tools against synthetic or anonymized inputs.

## Engine fixtures

Run `cargo test --locked -p crfty-engine --all-features` for the engine contracts. The `contract-test-fixture` feature enables the fixture binaries, fixed tool availability, byte-only output inspection and direct History recording with rollback control. Build distribution binaries with default features.

The [integration helpers](../crates/crfty-engine/tests/support/mod.rs) own temporary directories, tool setup and event waits. The [journal builder](../crates/crfty-engine/tests/support/journal.rs) submits commands to the reducer in coordinator order. Use it to seed recovery tests so the recorded transitions obey live validation.

The [process scenarios](../crates/crfty-engine/tests/support/scenario.rs) describe how synthetic tools respond. Set the scenario on the input before starting the child. The fixture reads a sidecar next to the synthetic input, so renaming a test case cannot change which failures it exercises. Encoded artifacts carry their identity in the bytes across promotion and transfer.

## Remote controller acceptance

The [Linux remote harness](../.github/scripts/accept-remote.sh) runs the packaged service and controller under separate data directories. A synthetic queue starts through the desktop shortcut. With an empty tool search path, contribution fails and the same window still controls the queue. A separate headless worker survives closure of the controller-only window. The test verifies credential rejection, a live process heartbeat across a window close, reconnection to the active job, drain and clean service shutdown. It also interrupts a live connection, verifies recovery and checks both processes’ synthetic logs. The controller must leave its local data directory untouched.

The [Windows controller harness](../.github/scripts/accept-remote-windows.ps1) extracts the Windows archive and connects to the packaged Linux service in an Ubuntu WSL2 guest. It rejects a wrong token, sends an incompatible request and restarts the service to exercise reconnection in the same window. It clicks through the server browser to select a Linux filename that Windows cannot create and a writable destination. The [Linux verifier](../.github/scripts/accept-remote-host.sh) checks the unchanged source, the AV1 output in the selected folder and clean shutdown. Both hosts check their synthetic diagnostics for masked paths and the absence of credentials and request bodies. The job records both archive checksums.

## Worker acceptance

With the three media tool overrides set, run the native engine contracts first to build the Windows media relay. Run `cargo test -p crfty-cli --all-features --locked --test worker -- --ignored --nocapture`. The [worker harness](../crates/crfty-cli/tests/worker.rs) launches `crfty-cli --worker home` with an unusable queue directory. It stalls a synthetic video download until the worker renews its lease, requests two searches and an encode on that single download, and checks the received digest and AV1 codec. It drops the candidate receipt and checks that the worker requests settlement without repeating the upload. It then revokes the next assignment after transfer. The expected authorization failure ends the process.

On Linux, run `bash .github/scripts/accept-worker.sh target/debug/crfty-cli "$(mktemp -d)"` with the same media tool overrides. The [whole-file test](../.github/scripts/accept-worker.sh) starts an isolated service and worker. It checks a single local conversion and two different simultaneous conversions against the published AV1 files and native History records.

The [Windows contribution harness](../.github/scripts/accept-worker-windows.ps1) uses the same synthetic library with the installed Windows controller and the Linux service under WSL2. It starts `--connect home --contribute`, requests window closure with both slots active, chooses **Finish and close** and verifies the worker exits cleanly while the service is still usable.

### Validate replacement on the target storage

Run `cargo test -p crfty-engine --all-features --locked --lib media::conversion -- --ignored` with the three media tool overrides. The synthetic fixtures exercise missing streams, truncated candidates with intact duration headers, and preservation of the original during in-place replacement and separate retirement.

Keep remote replacement disabled until this rehearsal passes on the target volume. Use a private disposable folder containing only synthetic files. Record filesystem type, mount options, archive checksums, tool versions, and host slot settings. The service needs exclusive write access during publication and recovery. Verify that the mount supports same-directory atomic rename, stable file identities, file sync and directory sync. Do not infer these guarantees from a run on a different mount.

1. Include an MKV, a file requiring conversion to MKV, two inputs with the same stem, and clips containing audio, subtitles, chapters and attachments. Record source checksums. Use a separate test data directory for each run.
2. Time the full queue from start to idle with one server slot alone, then repeat with identical inputs and a contributing desktop. Record the file assignment and terminal outcome of every run. Include transfer and verification in both measurements.
3. Rehearse replacement in place and retirement after publishing a distinct output. Repeat with a changed destination, changed source, replaced staging file, insufficient space, a failed final sync and a lost upload reply. Verify original checksums after every rejected attempt. Keep any valid conflict candidate inspectable.
4. Restart at each durable output boundary. Scan during upload and again after recovery. Check the stage stays out of the queue, each committed result appears once, and interrupted work waits for explicit retry.

## Linux headless acceptance

Run `cargo tree --locked -p crfty-cli --edges normal,build --prefix none` to inspect the runtime and build dependencies. The Rust workflow checks for desktop dependencies on Linux and Windows. On Linux, inspect the built executable with `ldd target/release/crfty-cli`. A minimal host needs the system D-Bus library but can run without a display or session bus.

The [headless harness](../.github/scripts/accept-headless.sh) runs the extracted `crfty-cli` binary with an empty environment except for an isolated data directory, an empty search path and a controlled search override for the first run. It sends SIGTERM during a blocked search, verifies that its descendant stops, then reopens the queue and converts the remaining synthetic input with real media tools. A final empty run checks repeat startup. The fixture inspects the output, queue and History after shutdown.

For a live service check, launch the blocked fixture under a transient user unit with `systemd-run --user -p KillMode=mixed -p SuccessExitStatus=143`. Stop the unit with `systemctl --user stop` after the search heartbeat appears. Check that the stop succeeds, the heartbeat stops and the data lock is released. Run the remaining conversion under the same service settings. Status 143 marks an orderly SIGTERM shutdown. Leave status 1 classified as a failure.

## Continuous integration

- [Rust](../.github/workflows/rust.yml) checks format, lints, and tests on Windows and Linux. Its dependency job checks bans, licenses and sources across the full graph. It checks advisories separately for each shipped target with all features enabled. Combining the targets would incorrectly include Linux dependencies of Windows-only crates.
- [Native media contract](../.github/workflows/media-contract.yml) exercises the official ab-av1 JSON protocol and real FFmpeg execution on Windows and Linux. Its media tools are test inputs.
- [Desktop artifacts](../.github/workflows/desktop-artifacts.yml) builds the Windows and Linux archives and measures the first populated History frame against 50,000 synthetic observations. Fresh runners download and extract the shipping archives outside the checkout. They verify the distribution files and launch with software OpenGL. The Windows runner adds Mesa to the extracted folder for the test.
- [Documentation](../.github/workflows/docs.yml) checks Markdown, terminology, and readability.

## Desktop acceptance

The installed CI test starts without media tools and verifies exclusive access to the data directory. The interactive check starts from a separate empty data directory and reads the missing tool messages and installation guide link from the window. It enters the three executable paths in Settings, selects a synthetic directory through the native folder picker, runs Basic Scan, and queues Analyze for one file. It checks the verified tools and the prediction in Analysis, then selects a byte-identical copy to Convert. The fixture only creates the media and reads the persisted results in this check.

A separate fixture sets up the interruption and partial failure cases. The extracted app runs two searches against a fixture that writes a heartbeat. The test switches views, focuses the History filter and chooses **Stop now and close** by keyboard. It interrupts the second search by terminating the app and its children. After restart, the official tools process an invalid file, analyze a valid clip and convert a byte-identical copy using the prediction.

The final restart checks stopped, interrupted, failed, analyzed and converted results in Queue and pathless History. The fixture reads bounded History pages and checks ordered run IDs, prediction reuse, measured sizes, tool revisions and AV1 output. The harness checks masked synthetic logs. Both platforms upload synthetic window captures and record the archive checksum, revision and result. Windows checks the desktop and relay subsystems. The [process containment contract](PROCESS_CONTAINMENT.md) and [source continuity checks](#inspect-retained-output-after-restart) give the companion failure scenarios.

On a clean Windows and Linux desktop, follow the install instructions and tool setup in the [README](../README.md). Use a clean data directory and a synthetic folder. Check keyboard focus after replacing a folder and apply a range selection. Reorder a pending block and use **Stop after assigned jobs** with pending work still queued. Verify the packaged app opens and converts with hardware OpenGL. Record the archive hash with the results.

### Check native accessibility

Start the screen reader before launching the installed desktop. Use a synthetic library. With Narrator on Windows or Orca on Linux, switch views with Ctrl+1 through Ctrl+5. Check that the reader identifies the current view, the focused control and each selected row. In Queue, focus a navigation button with Start unavailable. Ctrl+Enter must leave that button alone. Plain Enter must activate it.

With more than 50 scrubbed records, open History and use the reader to activate **Next page**. Check the announced range, record number and outcome against the visible page. Change the search during a refresh and check that focus stays in the search field. Record the build, platform, reader and any missing or repeated announcements separately from the [Linux accessibility check](design/ui-verdicts.md#native-accessibility).

### Check imported records

The [installed desktop check](../.github/scripts/accept-desktop.ps1) uses the native file picker to import a synthetic V2 export with a named conversion, a pathless analysis, a duplicate and a conflict. It checks the import counts and the converted file's size coverage in imported Statistics. It scrubs History in Settings, restarts the app and imports the same export again. Expect zero additions, three duplicates and one conflict. After shutdown, the [fixture](../crates/crfty-engine/tests/support/installed_desktop.rs) checks that both original observations retain their facts and recording order. Neither has a path. Only the initial import and scrub advance the History revision.

For a manual check, import into a library with synthetic native conversions. Verify that native Statistics stay unchanged and translated rows have no file actions. The [SQLite scenarios](../crates/crfty-engine/tests/history_storage.rs) check browsing and revision changes. The [crash tests](../crates/crfty-engine/tests/history_storage_crash.rs) interrupt the writer on each side of commit and retry the same batch.

### Inspect retained output after restart

Use the [source continuity fixture](../crates/crfty-engine/tests/ab_av1_process.rs) to populate a disposable directory with synthetic failures. The fixture checks the files after restart and verifies the compacted state. To inspect the same data in the Linux desktop, run these commands from the checkout with the default Cargo target directory.

```bash
cargo build --locked -p crfty-engine --features contract-test-fixture --bin crfty-contract-fixture
fixture="$PWD/target/debug/crfty-contract-fixture"
data=$(mktemp -d)
mkdir "$data/tools"
cp "$fixture" "$data/tools/ffmpeg"
cp "$fixture" "$data/tools/ffprobe"
XDG_CACHE_HOME="$data/cache" LOCALAPPDATA="$data/cache" \
  "$fixture" source-continuity "$data" "$data/tools/ffmpeg" "$data/tools/ffprobe"
CRFTY_DATA_DIR="$data" /path/to/crfty-linux/crfty
```

Select the failed encode and remux in Queue. Each should explain the source conflict and show **Open retained output** with the path of the corresponding file on disk. For the conflict after promotion, verify that Queue points to the final MKV and the changed MP4 still exists. The failed search should have no output action. While the first window is open, start another instance with the same data directory and verify that it reports the lock. Close both windows and reopen the first to verify that the files and failure details remain available.
