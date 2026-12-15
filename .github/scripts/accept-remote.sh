#!/usr/bin/env bash
set -Eeuo pipefail
trap 'echo "Remote acceptance failed on line $LINENO" >&2' ERR
umask 077
app="$1/crfty" cli="$1/crfty-cli" fixture=$2 root=$3
data="$root/server"
config="$root/profiles"
client_logs="$root/synthetic controller logs"
mkdir -p "$data" "$config/connections" "$config/workers" "$root/empty" "$root/scratch"
"$fixture" installed-desktop seed-headless "$data" "$4" "$5" "$6"

port=$(shuf -i 32768-60999 -n 1)
token=$(openssl rand -hex 32)
wrong=$(openssl rand -hex 32)
printf '{"port":%d,"token":"%s"}\n' "$port" "$token" > "$config/server.json"
cp "$config/server.json" "$config/connections/home.json"
printf '{"port":%d,"token":"%s"}\n' "$port" "$(openssl rand -hex 32)" > "$config/worker.json"
cp "$config/worker.json" "$config/workers/home.json"
printf '{"port":%d,"token":"%s"}\n' "$port" "$wrong" > "$config/connections/wrong.json"

env -i "PATH=$root/empty" "CRFTY_PROFILE_DIR=$config" "CRFTY_DATA_DIR=$data" "CRFTY_AB_AV1=$fixture" \
    "$cli" --serve 2>"$root/server.stderr" &
server=$!
cleanup() {
    if [[ -n ${worker:-} ]]; then kill -TERM "$worker" 2>/dev/null || true; fi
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

client=(env -u CRFTY_AB_AV1 -u CRFTY_FFMPEG -u CRFTY_FFPROBE "PATH=$root/empty" "CRFTY_PROFILE_DIR=$config"
    "CRFTY_WORKER_SCRATCH=$root/scratch" "CRFTY_DATA_DIR=$root/unused" "CRFTY_CONTROLLER_LOG_DIR=$client_logs" "$app" --connect)
if timeout 15 "${client[@]}" wrong 2>"$root/rejected"; then exit 1; fi
grep -q 'refused' "$root/rejected"
bad_status=$(printf 'Authorization: Bearer %s\n' "$token" |
    curl --disable --noproxy '*' --max-time 5 --silent --output /dev/null --write-out '%{http_code}' \
        -H @- -H 'Content-Type: application/json' --data '{"synthetic private request payload":true}' \
        "http://127.0.0.1:$port/controller/v1")
[[ $bad_status == 400 ]]
open_window() {
    "${client[@]}" home "$@" 2>>"$root/controller.stderr" &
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

open_window --contribute
timeout 15 bash -c 'until grep -Fq "The worker needs ab-av1" "$1/"*.log; do sleep 0.2; done' _ "$client_logs"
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
request "$view" | jq -e '.view.session == "stop_after_current"' >/dev/null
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
mkdir "$data"
jq --arg logs "$data/private logs" \
    '.log_folder = $logs | .tools = {ab_av1:null,ffmpeg:null,ffprobe:null}' \
    "$root/server/config.json" > "$data/config.json"
launch_library() {
    env -i "PATH=$root/empty" "CRFTY_PROFILE_DIR=$config" "CRFTY_DATA_DIR=$data" \
        "CRFTY_AB_AV1=$1" "CRFTY_FFMPEG=$2" "CRFTY_FFPROBE=$3" "$cli" --serve 2>>"$root/server.stderr" &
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
history='{"history":{"cursor":null,"filter":{"search":"","outcome":null,"order":"Recorded","direction":"Descending"}}}'
settings=$(request '"settings"' | jq -ce '.settings | .hardware_decode = false')
request "{\"save_settings\":$settings}" | jq -e '. == "accepted"' >/dev/null
request '"settings"' | jq -e '.settings.hardware_decode == false' >/dev/null
request "$add" | jq -e '. == "accepted"' >/dev/null
wait_for "$view" '.view.add != "running"'
request "$view" | jq -e --arg name "$name" '.view.add.finished.added.added == 1 and .view.rows[0].name == $name' >/dev/null
id=$(request "$view" | jq -er '.view.rows[0].id')
request "{\"edit\":{\"remove\":{\"id\":$id}}}" | jq -e '. == "accepted"' >/dev/null
request "$(jq -nc --arg src "$input_ref" '{discover:{source:$src}}')" | jq -e '. == "accepted"' >/dev/null
wait_for "$analysis" '.analysis.activity == "Discovered" and .analysis.total == 1'
generation=$(request "$analysis" | jq -er '.analysis.generation')
scan=$(jq -nc --arg g "$generation" '{basic_scan:{generation:$g,selection:"all_files"}}')
request "$scan" | jq -e '. == "accepted"' >/dev/null
wait_for "$analysis" '.analysis.activity == "Ready"'
request "$analysis" | jq -e --arg name "$name" '.analysis.rows[0] | .display_name.text == $name and .metadata.width > 0 and .standing.Ok.applicable.Scanned != null' >/dev/null
enqueue=$(jq -nc --arg g "$generation" '{enqueue:{generation:$g,selection:"all_files",operation:"Analyze",destination:null}}')
request "$enqueue" | jq -e '.added.added == 1' >/dev/null
request '"start"' | jq -e '. == "accepted"' >/dev/null
wait_for "$view" '.view.pending == 0 and .view.session == "idle"'
request "$view" | jq -e '.view.rows[0].status == "analyzed"' >/dev/null
request "$history" | jq -e '.history.matched == 1' >/dev/null
convert=$(jq -nc --arg g "$generation" --arg dst "$output_ref" '{enqueue:{generation:$g,selection:"all_files",operation:"Convert",destination:$dst}}')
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
stop_library
wait_for_controller_log() {
    for _ in {1..100}; do
        if grep -Fq "$1" "$client_logs/"*.log; then return; fi
        kill -0 "$window_pid"
        sleep 0.2
    done
    echo "Controller did not record $1" >&2
    return 1
}
wait_for_controller_log "Controller connection interrupted"
launch_library "$4" "$5" "$6"
wait_for_controller_log "Controller reconnected"
CRFTY_PROFILE_DIR="$config" CRFTY_WORKER_SCRATCH="$root/scratch" XDG_CACHE_HOME="$root/cache" \
    CRFTY_AB_AV1="$4" CRFTY_FFMPEG="$5" CRFTY_FFPROBE="$6" "$cli" --worker home 2>"$root/worker.stderr" &
worker=$!
timeout 60 bash -c 'until grep -qs "Worker registered" "$1"; do kill -0 "$2" || exit 1; sleep 0.2; done' _ "$root/worker.stderr" "$worker"
close_window
kill -0 "$worker"
kill -TERM "$worker"
timeout 20 tail --pid="$worker" --sleep-interval=0.1 -f /dev/null
wait "$worker"
worker=
stop_library
cmp "$root/server/synthetic clip.mkv" "$library/Season 1/$name"
[[ $("$6" -v error -select_streams v:0 -show_entries stream=codec_name -of csv=p=0 "$output/Season 1/$name") == av1 ]]
echo "Server Analysis, History, Statistics, settings, restart and source-relative AV1 output passed"

server_logs=("$root/server/private logs/"*.log "$data/private logs/"*.log)
grep -Eq 'logging started.*directory="folder_[0-9a-f]{12}"' "${server_logs[@]}"
grep -Eq 'rejected exchange.*code=401' "${server_logs[@]}"
grep -Eq 'rejected exchange.*code=400' "${server_logs[@]}"
grep -Eq 'logging started.*directory="folder_[0-9a-f]{12}"' "$client_logs/"*.log
if grep -Fqi -f <(printf '%s\n' "$token" "$wrong" 'Authorization:' 'Bearer ' \
    'synthetic controller logs' 'synthetic private request payload' 'cancel-search-stop' 'Episode: 01?' "$root") \
    "${server_logs[@]}" "$client_logs/"*.log "$root/server.stderr" "$root/controller.stderr" "$root/rejected"; then
    echo "Remote diagnostics exposed a synthetic path, credential or request payload" >&2
    exit 1
fi
echo "Remote logs recorded masked paths, request rejection and controller reconnection"
