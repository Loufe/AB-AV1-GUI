#!/usr/bin/env bash
set -euo pipefail

app=$1 fixture=$2 data=$3
mkdir "$data"
"$fixture" installed-desktop seed-headless "$data" "$4" "$5" "$6"

# No display, portal, session bus or tool overrides inherited from the graphical harness.
launch=(env -i "CRFTY_DATA_DIR=$data" "PATH=$data/empty")
heartbeat="$data/cancel-search-stop.heartbeat"
sentinel="$data/crfty.sentinel"
"${launch[@]}" "CRFTY_AB_AV1=$fixture" "$app" --headless &
pid=$!
trap 'kill -KILL "$pid" 2>/dev/null || true' EXIT
timeout 60 bash -c 'until [[ -s $1 ]]; do kill -0 "$2" || exit 1; sleep 0.1; done' _ "$heartbeat" "$pid"
"$fixture" installed-desktop locked "$data"
kill -TERM "$pid"
timeout 20 tail --pid="$pid" --sleep-interval=0.1 -f /dev/null
status=0
wait "$pid" || status=$?
trap - EXIT
if [[ $status != 143 || -e $sentinel ]]; then
    echo "Unexpected headless shutdown after SIGTERM (exit $status)" >&2
    exit 1
fi
beat=$(<"$heartbeat")
sleep 0.3
if [[ $(<"$heartbeat") != "$beat" ]]; then
    echo "Search outlived headless shutdown" >&2
    exit 1
fi

# Resume the pending conversion using the saved real media tools, then reopen the empty queue.
timeout -k 10 240 "${launch[@]}" "$app" --headless
[[ ! -e $sentinel ]]
timeout -k 10 30 "${launch[@]}" "$app" --headless
[[ ! -e $sentinel ]]
"$fixture" installed-desktop verify-headless "$data"
echo "Headless stop, restart and AV1 conversion passed"
