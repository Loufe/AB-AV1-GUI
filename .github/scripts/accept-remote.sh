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
wait_for() {
    for _ in {1..1200}; do
        if request "$1" | jq -e "$2" >/dev/null; then return; fi
        kill -0 "$server"
        sleep 0.2
    done
    echo "Server did not reach the expected state" >&2
    return 1
}
analysis='{"analysis":{"offset":0}}'
history='{"history":{"cursor":null,"filter":{"search":"","outcome":null,"order":"recorded","descending":true}}}'
settings=$(request '"settings"' | jq -ce '.settings | .hardware_decode = false')
request "{\"save_settings\":$settings}" | jq -e '. == "accepted"' >/dev/null
request '"settings"' | jq -e '.settings.hardware_decode == false' >/dev/null
request "$add" | jq -e '.added.added == 1' >/dev/null
request "$view" | jq -e --arg name "$name" '.view.rows[0].name == $name' >/dev/null
id=$(request "$view" | jq -er '.view.rows[0].id')
request "{\"edit\":{\"remove\":{\"id\":$id}}}" | jq -e '. == "accepted"' >/dev/null
request "$(jq -nc --arg src "$input_ref" '{discover:{source:$src}}')" | jq -e '. == "accepted"' >/dev/null
wait_for "$analysis" '.analysis.activity == "Discovered" and .analysis.total == 1'
generation=$(request "$analysis" | jq -er '.analysis.generation')
scan=$(jq -nc --arg g "$generation" '{basic_scan:{generation:$g,selection:"all"}}')
request "$scan" | jq -e '. == "accepted"' >/dev/null
wait_for "$analysis" '.analysis.activity == "Ready"'
request "$analysis" | jq -e --arg name "$name" '.analysis.rows[0] | .display_name.text == $name and .entry.File.scan.Scanned.metadata.width > 0' >/dev/null
enqueue=$(jq -nc --arg g "$generation" '{enqueue:{generation:$g,selection:"all",operation:"Analyze",destination:null}}')
request "$enqueue" | jq -e '.added.added == 1' >/dev/null
request '"start"' | jq -e '. == "accepted"' >/dev/null
wait_for "$view" '.view.pending == 0 and .view.session == "idle"'
request "$view" | jq -e '.view.rows[0].status == "analyzed"' >/dev/null
request "$history" | jq -e '.history.matched == 1' >/dev/null
convert=$(jq -nc --arg g "$generation" --arg dst "$output_ref" '{enqueue:{generation:$g,selection:"all",operation:"Convert",destination:$dst}}')
request "$convert" | jq -e '.added.added == 1' >/dev/null
stop_library
launch_library "$4" "$5" "$6"
request "$add" | jq -e '.file_error == "expired"' >/dev/null
request "$scan" | jq -e '. == "rejected"' >/dev/null
request '"start"' | jq -e '. == "accepted"' >/dev/null
wait_for "$view" '.view.pending == 0 and .view.session == "idle"'
request "$view" | jq -e '.view.rows[-1].status == "converted"' >/dev/null
request "$history" | jq -e '.history.matched == 2 and (.history.entries | length) == 2' >/dev/null
request '{"statistics":{"utc_offset_minutes":0}}' | jq -e '.statistics.native != null' >/dev/null
open_window
for tab in 2 3 4 5 1; do
    xdotool key --clearmodifiers "ctrl+$tab"
    sleep 0.3
    kill -0 "$window_pid"
done
close_window
stop_library
cmp "$root/server/synthetic clip.mkv" "$library/Season 1/$name"
[[ $("$6" -v error -select_streams v:0 -show_entries stream=codec_name -of csv=p=0 "$output/Season 1/$name") == av1 ]]
echo "Server Analysis, History, Statistics, settings, restart and source-relative AV1 output passed"
