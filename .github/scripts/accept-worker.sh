#!/usr/bin/env bash
# A private synthetic library, one coordinator, and a separate worker process.
set -euo pipefail
trap 'echo "Worker acceptance failed on line $LINENO" >&2' ERR
set -E
umask 077
app=$1 root=$2
mkdir -p "$root"/{input,output,profiles/workers,scratch}
profiles="$root/profiles"
port=$(shuf -i 32768-60999 -n 1)
token=$(openssl rand -hex 32)
printf '{"port":%d,"token":"%s"}\n' "$port" "$token" > "$profiles/server.json"
printf '{"port":%d,"token":"%s"}\n' "$port" "$(openssl rand -hex 32)" > "$profiles/worker.json"
jq -n --arg src "$root/input" --arg dst "$root/output" \
    '{inputs:{Films:$src},outputs:{Converted:$dst}}' > "$profiles/libraries.json"
export CRFTY_PROFILE_DIR="$profiles" CRFTY_LOCAL_SLOTS=1
CRFTY_DATA_DIR="$root/data" "$app" --serve 2>"$root/server-stderr" &
server=$!
cleanup() {
    if [[ -n ${worker:-} ]]; then kill -TERM "$worker" 2>/dev/null || true; wait "$worker" || true; fi
    kill -TERM "$server" 2>/dev/null || true
    wait "$server" || true
}
trap cleanup EXIT
request() {
    printf 'Authorization: Bearer %s\n' "$token" |
        curl --disable --noproxy '*' --max-time 5 --silent --fail -H @- -H 'Content-Type: application/json' \
            --data "$1" "http://127.0.0.1:$port/controller/v1"
}
view='{"view":{"offset":0}}'
history='{"history":{"cursor":null,"filter":{"search":"","outcome":null,"order":"Recorded","direction":"Descending"}}}'
await_view() {
    for _ in {1..1500}; do
        if request "$view" | jq -e "$1" >/dev/null; then return; fi
        kill -0 "$server"
        if [[ -n ${worker:-} ]]; then kill -0 "$worker"; fi
        sleep 0.2
    done
    echo "Queue did not settle" >&2
    return 1
}
await_view '.view.health == "ready"'
if [[ ${3:-} == windows ]]; then
    touch "$root/ready"
    os=windows
else
    cp "$profiles/worker.json" "$profiles/workers/home.json"
    XDG_CACHE_HOME="$root/cache" CRFTY_WORKER_SCRATCH="$root/scratch" "$app" --worker home 2>"$root/worker-stderr" &
    worker=$!
    os=linux
fi
timeout 120 bash -c 'until grep -qs "Worker registered" "$1"; do sleep 0.2; done' _ "$root/server-stderr"
settings=$(request '"settings"' | jq -ce '.settings | .hardware_decode = false')
request "{\"save_settings\":$settings}" | jq -e '. == "accepted"' >/dev/null
destination=$(request '{"browse":{"role":"output","directory":null,"offset":0}}' | jq -er '.listing.entries[0].id')
run_batch() {
    local folder=$1 count=$2
    mkdir "$root/input/$folder"
    for ((i=1; i<=count; i++)); do
        "$CRFTY_FFMPEG" -v error -f lavfi -i "testsrc2=size=1280x720:rate=24:duration=2,hue=h=$((i*40+count))" \
            -c:v ffv1 "$root/input/$folder/$folder-$i.mkv"
    done
    local library source
    library=$(request '{"browse":{"role":"input","directory":null,"offset":0}}' | jq -er '.listing.entries[0].id')
    source=$(request "$(jq -nc --arg id "$library" '{browse:{role:"input",directory:$id,offset:0}}')" |
        jq -er --arg name "$folder" '.listing.entries[] | select(.name==$name).id')
    request "$(jq -nc --arg src "$source" --arg dst "$destination" '{add:{source:$src,destination:$dst}}')" |
        jq -e '. == "accepted"' >/dev/null
    await_view '.view.add != "running"'
    request "$view" | jq -e --argjson count "$count" '.view.add.finished.added.added == $count' >/dev/null
    local started=$EPOCHREALTIME
    request '"start"' | jq -e '. == "accepted"' >/dev/null
    if [[ $count == 2 ]]; then
        await_view '(.view.active | map(select(.slot != null))) as $active |
            ($active | length) == 2 and ($active | map(.row.id) | unique | length) == 2 and
            any($active[]; .slot == 0) and any($active[]; .slot >= 2)'
        touch "$root/both-active"
    fi
    await_view '.view.pending == 0 and .view.session == "idle"'
    awk -v batch="$folder" -v start="$started" -v end="$EPOCHREALTIME" 'BEGIN { printf "%s queue wall time %.2f seconds\n", batch, end - start }'
    request "$view" | jq -e '.view.rows | map(.status) | all(. == "converted")' >/dev/null
    for ((i=1; i<=count; i++)); do
        [[ $("$CRFTY_FFPROBE" -v error -select_streams v:0 -show_entries stream=codec_name -of csv=p=0 "$root/output/$folder-$i.mkv") == av1 ]]
    done
}
run_batch single 1
request "$history" | jq -e '.history.matched == 1 and .history.entries[0].observation.Native.remote == null' >/dev/null
run_batch pair 2
request "$history" | jq -e --arg os "$os" '
    .history.matched == 3 and
    ([.history.entries[].observation.Native] |
    (map(.run_id) | unique | length) == 3 and
    (map(select(.remote != null)) | length == 1 and .[0].remote.platform.os == $os) and
    (.[0:2] | map(.source.content_key) | unique | length) == 2)' >/dev/null
# Leave the service available until the worker observes durable settlement.
scratch=${4:-"$root/scratch"}
timeout 30 bash -c 'while compgen -G "$1/crfty-run-*" >/dev/null; do sleep 0.2; done' _ "$scratch/.crfty-worker"
if [[ $os == windows ]]; then
    timeout 90 bash -c 'until [[ -f $1 ]]; do sleep 0.2; done' _ "$root/closed"
    request "$view" | jq -e '.view.session == "idle" and .view.total == 3' >/dev/null
fi
echo "Single input stayed local. Distinct whole videos completed on Linux and the $os worker."
