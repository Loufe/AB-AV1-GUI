#!/usr/bin/env bash
set -euo pipefail
umask 077
app=$1 fixture=$2 root=$3
data="$root/server"
config="$root/profiles"
mkdir -p "$data" "$config/connections" "$root/empty"
"$fixture" installed-desktop seed-headless "$data" "$4" "$5" "$6"

port=$(shuf -i 32768-60999 -n 1)
token=$(openssl rand -hex 32)
printf '{"port":%d,"token":"%s"}\n' "$port" "$token" > "$config/server.json"
cp "$config/server.json" "$config/connections/home.json"
printf '{"port":%d,"token":"%s"}\n' "$port" "$(openssl rand -hex 32)" > "$config/connections/wrong.json"

env -i "PATH=$root/empty" "CRFTY_PROFILE_DIR=$config" "CRFTY_DATA_DIR=$data" "CRFTY_AB_AV1=$fixture" "$app" --serve &
server=$!
cleanup() {
    if [[ -n ${window_pid:-} ]]; then kill "$window_pid" 2>/dev/null || true; fi
    if [[ -n ${server:-} ]]; then kill -TERM "$server" 2>/dev/null || true; fi
}
trap cleanup EXIT

request() {
    printf 'Authorization: Bearer %s\n' "$token" |
        curl --disable --noproxy '*' --max-time 5 --silent --fail -H @- -H 'Content-Type: application/json' \
            --data "$1" "http://127.0.0.1:$port/controller/v1"
}
view='{"view":{"offset":0}}'
for _ in {1..150}; do
    if request "$view" | jq -e '.view.pending == 2 and .view.tools == "pending"' >/dev/null; then break; fi
    kill -0 "$server"
    sleep 0.2
done
request "$view" | jq -e '.view.pending == 2 and .view.health == "ready"' >/dev/null

client=(env -u CRFTY_AB_AV1 -u CRFTY_FFMPEG -u CRFTY_FFPROBE "PATH=$root/empty" "CRFTY_PROFILE_DIR=$config" "CRFTY_DATA_DIR=$root/unused" "$app" --connect)
if timeout 15 "${client[@]}" wrong 2>"$root/rejected"; then exit 1; fi
grep -q 'refused' "$root/rejected"
open_window() {
    "${client[@]}" home &
    window_pid=$!
    window=$(timeout 20 xdotool search --sync --onlyvisible --limit 1 --pid "$window_pid" --name '^CRFty$')
    xdotool windowfocus "$window"
    sleep 0.5
}
close_window() {
    xdotool key --clearmodifiers ctrl+q
    timeout 15 tail --pid="$window_pid" --sleep-interval=0.1 -f /dev/null
    wait "$window_pid"
    window_pid=
    [[ ! -e $root/unused ]]
}

open_window
xdotool key --clearmodifiers ctrl+Return
heartbeat="$data/cancel-search-stop.heartbeat"
timeout 60 bash -c 'until [[ -s $1 ]]; do kill -0 "$2" || exit 1; sleep 0.1; done' _ "$heartbeat" "$server"
close_window
beat=$(<"$heartbeat")
sleep 0.4
[[ $(<"$heartbeat") != "$beat" ]]
open_window
request "$view" | jq -e '.view.session == "running" and (.view.active | length) == 1' >/dev/null
request '"drain"' | jq -e '. == "accepted"' >/dev/null
request "$view" | jq -e '.view.session == "draining"' >/dev/null
close_window
kill -TERM "$server"
timeout 20 tail --pid="$server" --sleep-interval=0.1 -f /dev/null
wait "$server"
server=
[[ ! -e $data/crfty.sentinel ]]
echo "Remote start, disconnect, reconnect, drain and shutdown passed"

# The desktop cannot address this file on Windows. Use only references
# supplied by the service, including across a real media tool reopen.
library="$root/films"
output="$root/converted"
name="Episode: 01?.mkv"
mkdir -p "$library/Season 1" "$output"
cp "$data/synthetic clip.mkv" "$library/Season 1/$name"
jq -n --arg input "$library" --arg output "$output" \
    '{inputs:{Films:$input},outputs:{Converted:$output}}' > "$config/libraries.json"
data="$root/restricted"
launch_library() {
    env -i "PATH=$root/empty" "CRFTY_PROFILE_DIR=$config" "CRFTY_DATA_DIR=$data" \
        "CRFTY_AB_AV1=$1" "CRFTY_FFMPEG=$2" "CRFTY_FFPROBE=$3" "$app" --serve &
    server=$!
    for _ in {1..150}; do
        if request "$view" | jq -e '.view.health == "ready"' >/dev/null; then return; fi
        kill -0 "$server"
        sleep 0.2
    done
    return 1
}
stop_library() {
    kill -TERM "$server"
    timeout 20 tail --pid="$server" --sleep-interval=0.1 -f /dev/null
    wait "$server"
    server=
}
launch_library "$4" "$5" "$6"
input_ref=$(request '{"browse":{"role":"input","directory":null,"offset":0}}' | jq -er '.listing.entries[0].id')
output_ref=$(request '{"browse":{"role":"output","directory":null,"offset":0}}' | jq -er '.listing.entries[0].id')
add=$(jq -nc --arg src "$input_ref" --arg dst "$output_ref" '{add:{source:$src,destination:$dst}}')
request "$add" | jq -e '.added.added == 1' >/dev/null
request "$view" | jq -e --arg name "$name" '.view.rows[0].name == $name' >/dev/null
stop_library
launch_library "$4" "$5" "$6"
request "$add" | jq -e '.file_error == "expired"' >/dev/null
request '"start"' | jq -e '. == "accepted"' >/dev/null
for _ in {1..1200}; do
    if request "$view" | jq -e '.view.pending == 0 and .view.session == "idle"' >/dev/null; then break; fi
    kill -0 "$server"
    sleep 0.2
done
request "$view" | jq -e '.view.rows[0].status == "converted"' >/dev/null
stop_library
cmp "$root/server/synthetic clip.mkv" "$library/Season 1/$name"
[[ $("$6" -v error -select_streams v:0 -show_entries stream=codec_name -of csv=p=0 "$output/Season 1/$name") == av1 ]]
echo "Server selection, restart, reference expiry and source-relative AV1 output passed"
