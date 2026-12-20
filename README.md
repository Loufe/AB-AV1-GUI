# CRFty

CRFty batches video analysis and AV1 conversion around a perceptual quality target. It uses ab-av1 to search for an encoding setting and FFmpeg to produce the video.

This branch contains the Rust rewrite for V3. The Python application remains on [main](https://github.com/Loufe/AB-AV1-GUI/tree/main). The [alpha scope](docs/design/alpha.md) defines the release acceptance criteria. The [rewrite plan](docs/PLAN.md) describes the remaining work.

## Run the desktop application

Download your platform's archive from the [desktop artifact workflow](https://github.com/Loufe/AB-AV1-GUI/actions/workflows/desktop-artifacts.yml) and extract it to a folder of your choice. Each archive contains the desktop application `crfty` and the command-line program `crfty-cli`.

- Windows: open `crfty.exe`. Keep the included `crfty-media-relay.exe` beside both executables so ab-av1 uses the configured FFmpeg and ffprobe.
- Linux: run `./crfty` from the extracted folder. The build targets Ubuntu 24.04 and uses a Wayland or X11 desktop with OpenGL. The Linux build uses the system D-Bus library. On Ubuntu, X11 sessions also need `libxkbcommon-x11-0`. Native file pickers use the system’s desktop portal. With Mesa, `LIBGL_ALWAYS_SOFTWARE=1 ./crfty` selects software OpenGL if the hardware path fails. The archive includes a desktop entry and icon for application menus. Install the executable on your PATH, put the entry in `~/.local/share/applications`, and put the icon in `~/.local/share/icons/hicolor/512x512/apps`.

Press **F1** for keyboard shortcuts. Use **Theme** to switch between light and dark colours or standard and compact spacing for this session.

To [run queued analysis in the background](docs/ANALYSIS.md#background-analysis), open **Settings → Files & output**, enable **Limit CPUs and run at low priority**, choose a logical CPU limit and save.

To see your installed version or open the GitHub releases page in your browser, go to **Settings → About**.

Settings, the queue, and History use the OS application data directory under `io.github.loufe.crfty`. Set `CRFTY_DATA_DIR` to an absolute directory to exercise a fresh instance with separate data. The engine locks each data directory to a single instance.

This preview stores the queue and terminal History in `history.db`. History now stores the number of skipped runs so Statistics stays available even if the queue cannot load. Upgrading from an earlier preview requires a fresh data directory. Settle pending work in the earlier preview before switching builds. Keep the earlier data directory intact and point `CRFTY_DATA_DIR` at a fresh directory.

If History opens but the queue is unavailable, you can still change privacy preferences and scrub existing History and logs in **Settings → Privacy & data**. Scrubbing leaves queue and run paths in the journal.

To keep your queue and finish recovery, open the data directory with a compatible build. To abandon the queue, stop all workers and choose **Reset queue data…** in the local desktop, then restart CRFty. Alternatively, close CRFty on the host, run `crfty-cli --reset-journal` and type `RESET` at the prompt. This permanently discards saved analyses, verdicts and recovery references along with the queue. History and media stay unchanged. Staged files may remain on disk and completed outputs may be missing from History. [Reset](docs/design/history-storage.md#versions-and-degraded-reads) requires the current History schema.

To bring over V2 records, follow the [History import guide](docs/HISTORY_IMPORT.md). Both archives include the Python converter and guide.

## Remote control

Use [remote control](docs/REMOTE.md) to scan Linux libraries, queue analysis and conversion, edit the queue, review History and Statistics, and change server settings. Controlling the queue needs no mounted share or local media tools. The Linux host runs conversions by default. To help encode, [set up a worker profile](docs/REMOTE.md#worker-sessions-and-recovery) and choose **Contribute** in the connected desktop. You can also run a worker without a window. Each device processes a different whole video from the same queue.

## Run a saved queue on Linux

Queue files in the desktop, close the window and run `./crfty-cli --headless` with the same data directory. It processes the pending queue once and exits. It uses the desktop’s saved settings and media tools without opening a window or a network listener. The system D-Bus library is still required.

An empty queue exits successfully. A failed, incomplete or stopped job returns a nonzero exit status. Ctrl+C (exit 130) or SIGTERM (exit 143) stops active work and leaves pending items for the next launch. A shutdown error returns 1. Review stopped items in Queue before retrying them.

## Process two files at once

CRFty processes one file at a time by default. Set `CRFTY_LOCAL_SLOTS=2` when starting the standalone desktop, `--headless`, or `--serve` to let the engine process two different files at once. The only accepted values are `1` and `2`. A remote controller uses the server's setting. Each run keeps the same slot through search, retries, and output settlement.

**Stop after assigned jobs** finishes assigned work and leaves unassigned files queued. In the standalone desktop, select a running file and choose **Cancel this file…** in Details to stop just that run. The [queue contract](docs/QUEUE.md) covers dispatch and stopping in more detail.

## Media tools

Install [ab-av1 0.11.7](https://github.com/alexheretic/ab-av1/releases/tag/v0.11.7), which provides the required JSON search output. Install [FFmpeg and ffprobe](https://ffmpeg.org/download.html) from a build with `libsvtav1` and `libvmaf`. BtbN publishes [Linux and Windows FFmpeg builds](https://github.com/BtbN/FFmpeg-Builds/releases) with those capabilities in the GPL variants.

Put the executables on PATH or set their absolute paths in Settings. Choose a file, press Enter after typing a path, or move focus to another field to apply the path and recheck the tools in the current session. Use **Recheck tools** in Queue after installing a previously missing executable. The `CRFTY_AB_AV1`, `CRFTY_FFMPEG`, and `CRFTY_FFPROBE` environment overrides take precedence. CRFty opens with the queue and settings available when tools are missing. Starting the queue verifies capabilities before it claims an item.

Open folders in Analysis to discover files without probing them. Scan reads media metadata. Sort by **Saved** to compare how much space each conversion saves. A negative value means the output is larger.

Scan, Analyze and Convert target selected files, including those hidden by a filter. With no selection, they target all files. Use the arrow beside an action to choose all files or just the files matching the filter for one operation. Your selection stays intact. In remote Analysis, the filter covers the current page. **Scan all**, **Analyze all** and **Convert all** include every page.

Use Queue to run, monitor, stop, edit and retry items. If pending conversions replace originals, choose **Review files** in the local Queue to check the affected files before starting. History displays recorded outcomes and imports V2 data through [the History converter](docs/HISTORY_IMPORT.md).

## Build from source

Install stable Rust. On Ubuntu, install the native build prerequisites:

```bash
sudo apt install build-essential pkg-config libdbus-1-dev libwayland-dev libxkbcommon-dev libxkbcommon-x11-0 libegl-dev libgl-dev
cargo run --locked -p crfty-desktop --bin crfty
```

On Windows, install Microsoft’s C++ build tools and use the default Windows Rust toolchain:

```powershell
cargo build --locked -p crfty-engine --bin crfty-media-relay
cargo run --locked -p crfty-desktop --bin crfty
```

To build just the command-line program on Linux, install `build-essential`, `pkg-config` and `libdbus-1-dev`, then run `cargo build --release --locked -p crfty-cli`. The executable is `target/release/crfty-cli`.

## Workspace

- `crates/crfty-core` owns domain types, the reducer, shared folds, and projections.
- `crates/crfty-engine` owns external processes, filesystem work, and persistence.
- `crates/crfty-network` handles remote control and worker communication.
- `crates/crfty-cli` starts a worker on either platform and runs a service or a saved queue on Linux.
- `crates/crfty-desktop` is the native egui application and uses the engine's Rust command and event types.

See [testing](docs/TESTING.md) for the verification commands and [LICENSE](LICENSE) for the GPL-3.0-or-later terms.
