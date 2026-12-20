# Control a Linux queue from another desktop

Run the same CRFty release on the Linux host and the Windows or Linux desktop. The host needs `crfty-cli`, the system D-Bus library, the media tools and access to the library. It can run without a graphical session. The desktop needs CRFty, a connection profile and an SSH client. The server owns the library, queue, media tools, settings and History. The desktop displays results and sends commands. Closing it leaves the queue running.

## Prepare the Linux host

Use a fresh data directory for this preview if your existing queue was created with an earlier journal schema. The host preserves incompatible journals and cannot process them. Keep the original data directory for access to its History.

For remote file selection, [configure server libraries](LIBRARIES.md) and give the service a dedicated data directory. Set `CRFTY_DATA_DIR` to its absolute path. To control a preloaded queue without browsing, omit the library configuration and close the Linux desktop before starting the service under the same account with the same data directory.

Create the server profile once. This example uses port 9856 and generates a random token with OpenSSL. The subshell refuses to overwrite an existing profile.

```sh
(
  set -eC
  umask 077
  root="${XDG_CONFIG_HOME:-$HOME/.config}/io.github.loufe.crfty"
  mkdir -p "$root"
  token=$(openssl rand -hex 32)
  printf '{"port":9856,"token":"%s"}\n' "$token" > "$root/server.json"
)
```

Start the host with `./crfty-cli --serve`. It waits for commands on `127.0.0.1`. Leave it running when the desktop disconnects. Use Ctrl+C or SIGTERM to shut it down.

## Set up the desktop

Copy the server profile over SSH into the desktop's private configuration directory as `connections/home.json`. Anyone with this file and access to the port can control the queue. Keep the token out of shell arguments, logs and source control.

These examples assume the default Linux configuration directory. Replace `user@vm` with the SSH account on your VM. Use its IP address or hostname in place of `vm`. Verify its SSH host key on first use. CRFty uses an explicit tunnel. It does not search your network or open router ports.

On Windows, use PowerShell.

```powershell
$dir = Join-Path $env:APPDATA "io.github.loufe.crfty\connections"
New-Item -ItemType Directory -Force -Path $dir | Out-Null
scp user@vm:.config/io.github.loufe.crfty/server.json (Join-Path $dir "home.json")
```

On Linux, run the following commands.

```sh
dir="${XDG_CONFIG_HOME:-$HOME/.config}/io.github.loufe.crfty/connections"
mkdir -p "$dir"
scp user@vm:.config/io.github.loufe.crfty/server.json "$dir/home.json"
chmod 600 "$dir/home.json"
```

On either platform, start the [SSH tunnel](https://man.openbsd.org/ssh.1#L) and keep it open.

```sh
ssh -N -o ExitOnForwardFailure=yes -L 127.0.0.1:9856:127.0.0.1:9856 user@vm
```

Run `./crfty --connect home` on Linux or `.\crfty.exe --connect home` on Windows in a second terminal.

## Queue videos

Select **Add from server…** and open an input library. Select a video or open a folder and select **Choose this folder** to include its subfolders. Open a writable output folder and select **Add to queue**. A single video goes directly into the chosen folder. A folder selection keeps its subfolder layout. Existing outputs are skipped.

The browser and add summary report [unavailable entries](LIBRARIES.md#choose-what-to-queue). Analysis counts these separately from folders it could not open. You can still work with the files that the server found.

The server accepts the selection at once and reads the folder in the background, so a large library on slow storage does not time out. The queue shows **Adding the selection on the server…** until it finishes. Then a notice reports how many videos it added and why it skipped others, or why the add failed. The server handles one add at a time. If the server restarts during an add, check the queue before adding again.

The desktop needs no mounted share. If the server restarts or a selection expires, open the library again. Check the queue before repeating an action after a lost connection.

Select **Start queue** to begin. **Stop after assigned jobs** finishes all assigned conversions and leaves the rest queued. Select an active row and choose **Cancel this file…** to stop just that run. An upload that the server has already accepted proceeds through verification and publication. Closing the window leaves the service running. Reopen the same connection to see the latest progress.

## Scan and review a server library

1. Open **Analysis** and select **Choose server folder…**. Open a library and choose a folder. The server lists its videos and subfolders. Choosing again replaces the shared list and clears the previous selection.
2. Use **Scan** to inspect media on the server. Select individual files on the current page or apply an action to all files. Filtering changes which rows you see on this page. An all-files action includes other pages and hidden rows.
3. Use **Analyze** to queue a quality search. Start the queue and return to Analysis to review predictions. Use **Convert** to choose a writable output folder and queue conversion. The server checks whether it can reuse the earlier search.
4. In **Queue**, select a row to move it, change its operation, remove it or retry it when available. Conversion needs an approved output folder. If a job only has an analysis request, return to Analysis and choose **Convert** to set the destination.
5. Open **History** to filter, page through and inspect terminal observations. The search field stops at several hundred characters, the most that one request can carry. **Statistics** summarizes the server’s records. Reconnecting reads current state from the server. Choose the folder again if the server restarted.

The connected **Settings** view changes scan extensions, hardware decoding and privacy on the server. Configure library roots and media tool locations on the host. Theme and spacing affect the desktop. The controller has no local library, file reveal, or History import.

Controller logs always mask paths. Find them in `io.github.loufe.crfty/controller/logs` under the user cache directory (`$XDG_CACHE_HOME` or `~/.cache` on Linux and `%LOCALAPPDATA%` on Windows). Set `CRFTY_CONTROLLER_LOG_DIR` to an absolute path to use a different folder. The server uses its own log settings. Both record connection diagnostics without credentials or raw request bodies.

## Worker sessions and recovery

With the default single server slot, the server takes the first file. A registered worker can take the next eligible conversion to a separate output folder. With only one file, the worker stays idle. Each device runs the searches, retries and entire encode for its own video. The server handles standalone analysis, remuxes, verification, final publication and History.

The worker downloads a copy of the input. Enable this only on trusted machines. The worker receives no library path or destination access. The server checks the upload length and digest, verifies the staged AV1 file and checks the source before publication. If the upload reply is lost, the worker checks settlement before removing its local copy.

The worker endpoint is disabled by default. To enable it, place a separate private `worker.json` beside `server.json`. Give it the same port and a different random token using the profile format above. A controller that only manages the queue needs just the server profile. Keep the worker credential separate. Both roles use the same loopback listener and SSH tunnel.

Install the [media tools](../README.md) on the contributing machine. Copy the worker credential into `workers/home.json` under the profile root and restrict it to the worker account. Use the same profile name for both roles. Keep the SSH tunnel open until the worker finishes.

### Contribute from the connected desktop

Open the connected desktop and choose **Contribute**. You can also start it with `./crfty --connect home --contribute` on Linux or `.\crfty.exe --connect home --contribute` on Windows. If local tools or the worker profile are missing, the window can still control the server. Fix the local setup and retry contribution. A controller-only session skips local tool checks.

- **Finish and stop contributing** lets the desktop complete its current video, including any retries. The server continues assigning work to other available slots.
- **Stop contributing now** stops the local worker and waits for its processes to exit. A candidate already accepted by the server can still be published.
- **Cancel this file** targets one run. The worker stays available for another file.
- When closing a contributing window, choose **Finish and close** or **Stop and close**. Leave the tunnel open until the window exits.

### Run a worker without a window

Use `./crfty-cli --worker home` on Linux or `.\crfty-cli.exe --worker home` on Windows. Closing a controller window leaves this separate process running. The worker runs without a window. It opens no queue or History database. It exits on lost authorization. On Linux, SIGINT and SIGTERM request cancellation and wait for the active attempt to stop.

Worker logs use path masking. Find them under `io.github.loufe.crfty/worker/logs` in the user cache directory (`$XDG_CACHE_HOME` or `~/.cache` on Linux and `%LOCALAPPDATA%` on Windows). The worker uses the parent of this log directory for scratch by default. To change it, set `CRFTY_WORKER_SCRATCH` to an absolute path on a trusted local disk. Limit access to your account. Each worker needs its own scratch parent.

Leave space for at least twice the input size. Searches and unusually large outputs can require more. CRFty locks a private `.crfty-worker` subdirectory, keeps a single copy of the input across retries and removes disposable runs on restart. A candidate whose receipt is uncertain stays there. Preserve that directory until you have confirmed the result on the server.

### Recover interrupted work

The server keeps a [source hold](QUEUE.md#stopping-and-containment) when a worker loses contact during an attempt. A timeout alone cannot establish that its process stopped. After verifying that the worker and its media processes have exited, stop the Linux service. With the same data directory and profile, run `./crfty-cli --confirm-worker-stopped RUN` on the server. Replace `RUN` with the earlier run ID in the failure message. Restart the service and explicitly retry the file. Never release a hold while the worker might still be encoding.

If a History read fails, choose **Refresh History** to retry from the first page with the same search, filter and sort order. An expired page cursor restarts the search automatically.

If the server cannot load its queue but can read History, choose **Browse History** to search, page through results and inspect records. Open **Statistics** to see totals for native and imported records. In **Settings** you can mask recognized paths in server logs and omit paths from future History entries. Queue actions, Analysis and other server settings stay unavailable. Scrubbing existing data and resetting the queue require local access to the host. Stop the service and preserve the entire data directory and any staged files before investigating. See the [repair guidance](design/history-storage.md#repair-boundary).

For a clean shutdown, choose **Stop after assigned jobs**, wait for the queue to become idle, and close the workers before stopping the Linux service. After a crash, restart the service with the same data directory and library roots. Check the queue and History before retrying. Keep any retained candidate until you inspect the source conflict. Never rename a temporary file into place while the coordinator owns it.

Remote workers write to separate output folders. Keep input and output roots separate and prevent other applications from renaming, writing or deleting files there during conversion and recovery. A file identity check cannot exclude an external writer racing a later rename.

## Connection settings and troubleshooting

Server settings for scan extensions, decoding and background Analysis can change while the server queue is idle. Privacy settings can also change while the queue is running or stopping.

- `CRFTY_PROFILE_DIR` overrides the profile root on either host. Give it an absolute directory containing `server.json` on the VM or `connections/home.json` on the desktop. Linux requires private profile files with mode 600 or 400. Restrict the Windows directory to your account.
- Profile names can contain up to 64 ASCII letters, digits, underscores and hyphens. Avoid Windows device names. A profile contains only a numeric `port` from 1 through 65535 and a `token` of 64 hexadecimal characters. If the local port is busy, change the first port in the tunnel command and the desktop profile together.
- The token authenticates controller requests. SSH encrypts the traffic between machines. CRFty binds and connects only on IPv4 loopback. Keep both endpoints on trusted hosts. To rotate a token, stop the service, replace both profiles with a fresh pair and restart both programs.
- The server declines a request that exceeds its size limit, and the desktop reports it as a declined action rather than a connection or version problem.
- If the link drops during an action, the host may have accepted it. The controller refreshes the view before enabling another action. It follows the [HTTP retry rules](https://www.rfc-editor.org/rfc/rfc9110.html#section-9.2.2) and never repeats an add, start or stop request automatically.
