#!/usr/bin/env bash
set -euo pipefail
umask 077

app=$1 fixture=$2 root=$3 tools=$4
data="$root/server synthetic data"
config="$root/profiles"
library="$root/synthetic input library"
output="$root/synthetic output library"
name='Controller clip: 01?.mkv'
input="$library/Season 1/$name"
mkdir "$root"
mkdir -p "$data" "$config/connections" "$library/Season 1" "$output/Selected" "$root/empty"
"$fixture" installed-desktop seed-remote "$data" "$input" "$tools/encode/ffmpeg"
digest=$(sha256sum < "$input")
jq -n --arg input "$library" --arg output "$output" \
    '{inputs:{Films:$input},outputs:{Converted:$output}}' > "$config/libraries.json"

port=$(shuf -i 32768-60999 -n 1)
token=$(openssl rand -hex 32)
wrong=$(openssl rand -hex 32)
printf '{"port":%d,"token":"%s"}\n' "$port" "$token" > "$config/server.json"
printf '{"port":%d,"token":"%s"}\n' "$port" "$wrong" > "$config/connections/wrong.json"

cleanup() {
    if [[ -n ${server:-} ]]; then
        kill -TERM "$server" 2>/dev/null || true
        timeout 20 tail --pid="$server" --sleep-interval=0.1 -f /dev/null || true
    fi
}
trap cleanup EXIT

request() {
    printf 'Authorization: Bearer %s\n' "$token" |
        curl --disable --noproxy '*' --max-time 5 --silent --fail -H @- -H 'Content-Type: application/json' \
            --data '{"view":{"offset":0}}' "http://127.0.0.1:$port/controller/v1"
}

start() {
    env -i "PATH=$root/empty" "CRFTY_PROFILE_DIR=$config" "CRFTY_DATA_DIR=$data" \
        "CRFTY_AB_AV1=$tools/search/ab-av1" "CRFTY_FFMPEG=$tools/encode/ffmpeg" \
        "CRFTY_FFPROBE=$tools/encode/ffprobe" "$app" --serve >>"$root/server.stderr" 2>&1 &
    server=$!
    for _ in {1..150}; do
        if request | jq -e '.view.health == "ready" and (.view.tools | . == "pending" or . == "verified")' >/dev/null; then return; fi
        kill -0 "$server"
        sleep 0.2
    done
    echo "Linux coordinator did not become ready with the media tools located" >&2
    return 1
}

stop() {
    kill -TERM "$server"
    timeout 20 tail --pid="$server" --sleep-interval=0.1 -f /dev/null
    wait "$server"
    server=
    [[ ! -e $data/crfty.sentinel ]]
}

wait_for_marker() {
    if ! timeout "$2" bash -c 'until [[ -f $1 ]]; do sleep 0.2; done' _ "$root/$1"; then
        echo "Windows controller did not signal $1" >&2
        return 1
    fi
}

start
touch "$root/ready"
wait_for_marker interrupt 90
stop
wait_for_marker resume 30
start
wait_for_marker done 300
request | jq -e --arg name "$name" \
    '.view | .pending == 0 and .session == "idle" and .total == 1 and
        .rows[0].name == $name and .rows[0].status == "converted"' >/dev/null
stop

[[ $(sha256sum < "$input") == "$digest" ]]
[[ $(find "$output" -type f -printf '%P\n') == "Selected/$name" ]]
[[ $("$tools/encode/ffprobe" -v error -select_streams v:0 -show_entries stream=codec_name \
    -of csv=p=0 "$output/Selected/$name") == av1 ]]
logs=("$data/private logs/"*.log)
grep -Eq 'logging started.*directory="folder_[0-9a-f]{12}"' "${logs[@]}"
grep -Eq 'rejected exchange.*code=401' "${logs[@]}"
grep -Eq 'rejected exchange.*code=400' "${logs[@]}"
if grep -Fqi -f <(printf '%s\n' "$token" "$wrong" 'Authorization:' 'Bearer ' \
    'synthetic data' 'synthetic input library' 'synthetic output library' 'Controller clip' \
    'synthetic private request payload' "$root") "${logs[@]}" "$root/server.stderr"; then
    echo "Linux coordinator diagnostics exposed a synthetic path, credential or request payload" >&2
    exit 1
fi
echo "Linux service verified the source, AV1 output, queue, and sanitized logs"
