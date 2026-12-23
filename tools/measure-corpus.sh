#!/usr/bin/env bash
# Measures public corpus works one at a time and converts the records for the
# offline estimation evaluator. docs/design/corpus-measurement.md fixes the
# profile, order and rules implemented here.
#
# Bad data becomes a failure record. A condition that would spoil every later
# work (no network, no space, a busy machine) stops the run instead, so the next
# start resumes at the same work.
set -uo pipefail
export LC_ALL=C

readonly AB_AV1_SHA256=c4b48724eb67d758c0de47123caca28750ff977a30de1567ab179c1638b6bb4c
readonly FFMPEG_SHA256=7d357f2ed72562056e8101d88b32ec6108913f393201d333a5e85a1eb01c13eb
readonly FFPROBE_SHA256=d6bfd774b0101d004d84e1c8cba7e60ae9dc22dffa555503c5f9fd54f0fc9094

readonly PROFILE=vmaf95-svt6-6667ms-video
readonly TARGET_VMAF=95 PRESET=6 MAX_PERCENT=80 SAMPLE_MS=6667

readonly BUSY_LIMIT=0.02    # share of all CPU time another process may take
readonly BUSY_ALLOWANCE=0.25 # CPU seconds, so clock ticks cannot fail a short phase
readonly STEAL_LIMIT=0.01
readonly QUIET_TIMEOUT=1800
readonly PHASE_TIMEOUT=4h
readonly RESERVE_BYTES=2000000000
readonly MAX_STARTS=3

usage() {
    cat >&2 <<'EOF'
usage: measure-corpus.sh plan ROSTER [--holdout]
       measure-corpus.sh run ROSTER RUN_DIR --tools DIR --exclude FILE
                         [--only FILE] [--holdout] [--contended] [--base-url URL]
       measure-corpus.sh export RUN_DIR OUTPUT_DIR

Exit status: 0 finished, 2 refused, 3 low space, 4 machine busy, 5 download unavailable.
EOF
    exit 2
}

refuse() { echo "refused: $*" >&2; exit 2; }
stop() { local status=$1; shift; echo "stopped: $*" >&2; exit "$status"; }
say() { printf '%(%H:%M:%S)T %s\n' -1 "$*"; }
sha() { sha256sum < "$1" | cut -d' ' -f1; }

# The split comes from the work ID itself. The roster column only has to agree.
plan() {
    local roster=$1 holdout=$2 work split generation bytes md5 first expected rank order
    [[ $(head -n 1 "$roster") == work,split,generation,bytes,md5 ]] || refuse "unexpected roster header"
    tail -n +2 "$roster" | while IFS=, read -r work split generation bytes md5; do
        [[ $work =~ ^ytugc-[A-Za-z]+_(1080|2160)P-[0-9a-f]{4}$ && $generation =~ ^[0-9]+$ &&
            $bytes =~ ^[0-9]+$ && $md5 =~ ^[0-9a-f]{32}$ ]] || refuse "malformed roster row"
        first=$(printf 'crfty-estimation-v1:%s' "$work" | b2sum -l 256 | cut -c1-2)
        first=$((16#$first))
        if ((first <= 153)); then expected=train rank=1
        elif ((first <= 204)); then expected=validation rank=2
        else expected=holdout rank=3; fi
        [[ $split == "$expected" ]] || refuse "roster split disagrees with the ID hash for $work"
        order=$(printf 'crfty-corpus-order-v1:%s' "$work" | b2sum -l 256 | cut -d' ' -f1)
        echo "$rank$order $work $split $generation $bytes $md5"
    done | sort | awk -v holdout="$holdout" \
        '$3 != "holdout" || holdout { print NR, $2, $3, $4, $5, $6 }'
}

# One work ID per line. Anything after the first field is a free-text reason.
read_ids() {
    local file=$1 roster=$2 ids id
    ids=$(sed -e 's/#.*//' -e 's/^[[:space:]]*//' -e 's/[[:space:],].*//' -e '/^$/d' -e '/^work$/d' "$file") ||
        refuse "cannot read $file"
    for id in $ids; do
        grep -q "^$id," "$roster" || refuse "$file names $id, which is not in the roster"
    done
    echo "$ids"
}

# Busy, stolen and elapsed seconds for the whole machine.
machine_clock() {
    awk -v hz="$(getconf CLK_TCK)" 'FNR == NR { up = $1; next }
        $1 == "cpu" { print ($2 + $3 + $4 + $7 + $8) / hz, $9 / hz, up }' /proc/uptime /proc/stat
}

wait_until_quiet() {
    local waited=0 before after
    [[ $contended == true ]] && return
    while :; do
        before=$(machine_clock); sleep 3; after=$(machine_clock)
        if awk -v b="$before" -v a="$after" -v n="$cpus" -v limit="$BUSY_LIMIT" \
            'BEGIN { split(b, x); split(a, y); exit !((y[1] - x[1] + y[2] - x[2]) <= limit * n * (y[3] - x[3])) }'; then
            return
        fi
        if ((waited >= QUIET_TIMEOUT)); then
            # The machine is at fault, so this start must not count against the work.
            sed -i '$d' "$run/starts"
            stop 4 "other processes kept the machine busy"
        fi
        ((waited == 0)) && say "waiting for the machine to become quiet"
        sleep 27; waited=$((waited + 30))
    done
}

# Runs one command and writes its exit status, wall and child CPU seconds, and
# what the rest of the machine did meanwhile. A dead runner takes the tool along.
timed() {
    local result=$1 out=$2 err=$3 before after status=0 TIMEFORMAT='%3R %3U %3S'
    shift 3
    before=$(machine_clock)
    { time setpriv --pdeathsig KILL timeout --kill-after=30 "$PHASE_TIMEOUT" \
        setpriv --pdeathsig KILL "$@" < /dev/null > "$out" 2> "$err"; } 2> "$job/time" || status=$?
    after=$(machine_clock)
    awk -v b="$before" -v a="$after" -v status="$status" -v n="$cpus" -v contended="$contended" \
        -v limit="$BUSY_LIMIT" -v allowance="$BUSY_ALLOWANCE" -v steal_limit="$STEAL_LIMIT" '
        END {
            split(b, x); split(a, y)
            wall = $1; cpu = $2 + $3; capacity = wall * n
            foreign = y[1] - x[1] - cpu; if (foreign < 0) foreign = 0
            steal = y[2] - x[2]; drift = y[3] - x[3] - wall
            room = limit * capacity; if (room < allowance) room = allowance
            spare = steal_limit * capacity; if (spare < allowance) spare = allowance
            disturbed = contended == "true" || foreign > room || steal > spare || drift > 1 || drift < -1
            printf "{\"exit\":%d,\"wall_s\":%.3f,\"cpu_s\":%.3f,\"foreign_cpu_s\":%.2f,\"steal_s\":%.2f,\"clock_drift_s\":%.2f,\"disturbed\":%s}\n",
                status, wall, cpu, foreign, steal, drift, disturbed ? "true" : "false"
        }' "$job/time" > "$result"
    return "$status"
}

fail() { jq -n --arg stage "$1" --arg reason "$2" '{$stage, $reason}' > "$job/failure.json"; return 1; }

fetch() {
    local url=$1 bytes=$2 md5=$3 try code status start
    for try in 1 2; do
        start=$EPOCHSECONDS status=0
        code=$(curl --silent --show-error --location --fail --proto '=https,file' --retry 5 --retry-all-errors \
            --connect-timeout 30 --speed-limit 10000 --speed-time 120 --max-filesize "$bytes" \
            --write-out '%{http_code}' --output "$source" "$url" 2> "$logs/download.stderr") || status=$?
        case $status:$code in
            0:*) ;;
            22:404|22:410|37:*) fail download "object_unavailable_$code"; return ;;
            63:*) fail download length_mismatch; return ;;
            *) stop 5 "download failed with curl status $status, HTTP $code" ;;
        esac
        if [[ $(stat -c %s "$source") == "$bytes" && $(md5sum < "$source" | cut -d' ' -f1) == "$md5" ]]; then
            sync "$source"
            jq -n --argjson bytes "$bytes" --arg md5 "$md5" --arg sha256 "$(sha "$source")" \
                --argjson seconds $((EPOCHSECONDS - start)) --argjson tries "$try" \
                '{$bytes, $md5, $sha256, $seconds, $tries}' > "$job/download.json"
            return
        fi
        rm -f "$source"
    done
    fail download checksum_mismatch
}

# Stream layout, packet bytes per stream and the number of decoded pictures.
inspect() {
    local file=$1 result=$2 errors=$3
    ffprobe -v error -count_frames -of json -show_entries \
        stream=index,codec_type,codec_name,profile,width,height,pix_fmt,color_range,color_space,color_transfer,r_frame_rate,avg_frame_rate,start_time,duration,nb_frames,nb_read_frames:format=format_name,duration \
        "$file" > "$job/probe.json" 2> "$errors" &&
        ffprobe -v error -show_entries packet=stream_index,size -of csv=p=0 "$file" 2>> "$errors" |
            awk -F, '{ sum[$1] += $2 } END { printf "{"; for (i in sum) printf "%s\"%s\":%.0f", (n++ ? "," : ""), i, sum[i]; print "}" }' > "$job/packets.json" &&
        [[ ! -s $errors ]] &&
        jq -e --slurpfile packets "$job/packets.json" --argjson bytes "$(stat -c %s "$file")" --arg sha256 "$(sha "$file")" '
            (.streams | map(select(.codec_type == "video"))) as $video
            | if ($video | length) != 1 then error("expected one video stream") else . end
            | $video[0] as $v
            | {bytes: $bytes, sha256: $sha256, format, streams, packet_bytes: $packets[0],
               video_bytes: $packets[0][$v.index | tostring],
               other_bytes: ([.streams[] | select(.codec_type == "audio" or .codec_type == "subtitle") | $packets[0][.index | tostring] // 0] | add // 0),
               codec: $v.codec_name, width: $v.width, height: $v.height, pix_fmt: $v.pix_fmt,
               color_range: $v.color_range, frames: ($v.nb_read_frames | tonumber),
               duration_ms: ((.format.duration | tonumber) * 1000 | round)}
            | if .frames > 0 and .video_bytes > 0 and .duration_ms > 0 then . else error("empty video") end' \
            "$job/probe.json" > "$result" 2>> "$errors"
}

search() {
    local temporary=$job/search status=0
    rm -rf "$temporary"; mkdir "$temporary" || return
    timed "$job/search-time.json" "$logs/search.ndjson" "$logs/search.stderr" \
        ab-av1 crf-search --stdout-format json --encoder libsvtav1 --pix-format yuv420p10le \
        --keyint 240 --scd false --cache false --input "$source" --min-vmaf "$TARGET_VMAF" \
        --max-encoded-percent "$MAX_PERCENT" --preset "$PRESET" --sample-duration "${SAMPLE_MS}ms" \
        --temp-dir "$temporary" --keep || status=$?
    # A search ends with exactly one terminal event that agrees with its exit
    # status. Anything else is an interruption and says nothing about the work.
    jq -se --slurpfile timing "$job/search-time.json" --argjson status "$status" '
        .[-1].type as $last | .[:-1] as $trials
        | if ($trials | length) > 0 and ($trials | all(.type == "sample-encode-done" and .from_cache == false))
             and (($last == "crf-search-done" and $status == 0) or ($last == "crf-search-error" and $status != 0))
          then {outcome: (if $status == 0 then "completed" else "no_suitable_crf" end),
                trials: $trials, terminal: .[-1], timing: $timing[0]}
          else error("no terminal event") end' "$logs/search.ndjson" > "$job/search.json" 2>> "$logs/search.stderr" && return
    rm -f "$job/search.json"
    fail search no_terminal_event
}

unpaired() { jq -n --arg reason "$1" '{selection: "sampled", paired: false, failure: $reason}' > "$job/window.json"; }

frame_hashes() {
    ffmpeg -hide_banner -nostdin -loglevel error -threads 2 -i "$1" -map 0:v:0 -c:v rawvideo \
        -threads 1 -f framehash -hash sha256 - 2>> "$logs/window.stderr" |
        awk -F ', *' '!/^#/ { printf "%s%s", (n++ ? "\n" : ""), $NF }'
}

# Collects from a fresh stream copy, as an application collector would, then
# proves outside the timing that the copy holds the pictures ab-av1 scored. A
# failure here costs the features only, so the encode still runs.
window() {
    local kept copy seek frames range=tv graph status=0
    mapfile -t kept < <(find "$job/search" -regextype posix-extended -type f -regex '.*\.sample[0-9.]+\+[0-9]+f\.mkv')
    if ((${#kept[@]} == 0)); then
        jq -n '{selection: "full_pass"}' > "$job/window.json"
        return
    fi
    ((${#kept[@]} == 1)) || { unpaired unexpected_sample_count; return; }
    [[ ${kept[0]} =~ \.sample([0-9.]+)\+([0-9]+)f\.mkv$ ]]
    seek=${BASH_REMATCH[1]} frames=${BASH_REMATCH[2]} copy=$job/window.mkv
    [[ $(jq -r .color_range "$job/source.json") == pc ]] && range=pc
    graph="trim=end_frame=$frames,scale=480:-2:flags=area+accurate_rnd:in_range=$range:out_range=tv,format=yuv420p,siti,scdet,metadata=mode=print:file=-"
    timed "$job/copy-time.json" /dev/null "$logs/window.stderr" \
        ffmpeg -hide_banner -nostdin -loglevel error -y -ss "$seek" -i "$source" \
        -frames:v "$frames" -c:v copy -an -sn "$copy" || status=$?
    timed "$job/filter-time.json" "$logs/features.txt" "$logs/filter.stderr" \
        ffmpeg -hide_banner -nostdin -loglevel error -filter_threads 1 -threads 2 -i "$copy" \
        -map 0:v:0 -an -sn -dn -frames:v "$frames" -fps_mode passthrough -vf "$graph" -f null - || status=$?
    ((status == 0)) || { unpaired collector_failed; return; }
    frame_hashes "${kept[0]}" > "$job/kept.hashes"
    frame_hashes "$copy" > "$job/copy.hashes"
    awk -F= -v frames="$frames" '
        $1 == "lavfi.siti.si" { si += $2; s++ }
        $1 == "lavfi.scd.mafd" && m++ { mafd += $2 }
        END { if (s != frames || m != frames || frames < 2) exit 1
              printf "{\"si_mean\":%.6f,\"mafd_mean\":%.6f}\n", si / s, mafd / (m - 1) }' \
        "$logs/features.txt" > "$job/features.json" || { unpaired incomplete_features; return; }
    jq -n --argjson seek "$seek" --argjson frames "$frames" --arg kept "$(sha "$job/kept.hashes")" \
        --arg copy "$(sha "$job/copy.hashes")" --argjson hashed "$(awk 'END { print NR }' "$job/kept.hashes")" \
        --slurpfile f "$job/features.json" --slurpfile c "$job/copy-time.json" --slurpfile t "$job/filter-time.json" '
        {selection: "sampled", seek_s: $seek, $frames, hashed_frames: $hashed,
         kept_frames_sha256: $kept, copy_frames_sha256: $copy,
         paired: ($kept == $copy and $hashed == $frames)} + $f[0] + {copy: $c[0], filter: $t[0]}' > "$job/window.json"
}

encode() {
    local output=$job/output.mp4 crf
    crf=$(jq -r .terminal.crf "$job/search.json")
    timed "$job/encode-time.json" "$logs/encode.progress" "$logs/encode.stderr" \
        ffmpeg -hide_banner -nostdin -y -loglevel error -progress pipe:1 -nostats -i "$source" \
        -map 0 -map -0:d -c copy -c:v:0 libsvtav1 -pix_fmt:v:0 yuv420p10le -g:v:0 240 -preset:v:0 "$PRESET" \
        -crf:v:0 "$(awk -v c="$crf" 'BEGIN { print (c > 63 ? 63 : c) }')" -svtav1-params:v:0 "scd=0:crf=$crf" \
        -movflags +faststart "$output" || { fail encode tool_failed; return; }
    [[ $(tail -n 1 "$logs/encode.progress") == progress=end ]] || { fail encode incomplete_progress; return; }
    inspect "$output" "$job/output.json" "$logs/output.stderr" || { fail encode unreadable_output; return; }
    jq -n --argjson crf "$crf" --slurpfile o "$job/output.json" --slurpfile t "$job/encode-time.json" \
        --arg encoder "$(sed -n 's/.*SVT-AV1 Encoder Lib //p' "$logs/encode.stderr" | head -n 1)" \
        '{$crf, executed_encoder: $encoder, timing: $t[0]} + $o[0]' > "$job/encode.json"
    jq -e --slurpfile source "$job/source.json" '.codec == "av1" and .pix_fmt == "yuv420p10le"
        and .width == $source[0].width and .height == $source[0].height and .frames == $source[0].frames' \
        "$job/encode.json" > /dev/null || fail encode output_mismatch
}

disturbed() { jq -se 'any(.[]; .. | .disturbed? == true)' "$@" > /dev/null 2>&1; }

# Repeats a disturbed or interrupted phase once. The first result stays in the
# record, and the second stands even if it was disturbed too.
phase() {
    local name=$1 result=$job/$1.json
    wait_until_quiet
    if "$name"; then
        { [[ $contended == false ]] && disturbed "$result"; } || return 0
        jq '{phase: $name, reason: "disturbed", result: .}' --arg name "$name" "$result" >> "$job/repeats.ndjson"
    elif [[ $name == search ]]; then
        jq -s '{phase: "search", reason: "interrupted", result: {timing: .[0]}}' "$job/search-time.json" >> "$job/repeats.ndjson"
    else
        return 1
    fi
    say "  repeating $name"
    rm -f "$result" "$job/failure.json"
    wait_until_quiet
    "$name"
}

measure() {
    local url=$1 bytes=$2 md5=$3
    fetch "$url" "$bytes" "$md5" || return
    echo "$work" >> "$run/starts"
    inspect "$source" "$job/source.json" "$logs/source.stderr" || { rm -f "$job/source.json"; fail source undecodable; return; }
    phase search || return
    phase window
    [[ $(jq -r .outcome "$job/search.json") == no_suitable_crf ]] && return
    phase encode
}

# Collects whatever the stages left behind. The rename publishes the record.
publish() {
    local fragment fragments=()
    for fragment in failure download source search window encode; do
        [[ -s $job/$fragment.json ]] || echo null > "$job/$fragment.json"
        fragments+=(--slurpfile "$fragment" "$job/$fragment.json")
    done
    touch "$job/repeats.ndjson"
    jq -n "${fragments[@]}" --slurpfile repeats "$job/repeats.ndjson" --arg work "$work" --arg split "$split" \
        --argjson position "$position" --arg generation "$generation" --arg runner "$runner_sha256" \
        --argjson starts "$(grep -cx "$work" "$run/starts" || true)" \
        --argjson elapsed $((EPOCHSECONDS - began)) --argjson scratch "$(du -sb "$job" | cut -f1)" '
        {schema: 1, $position, $work, $split, $generation, runner_sha256: $runner,
         status: (if $failure[0] then "failed" elif $search[0].outcome == "no_suitable_crf" then "no_suitable_crf" else "measured" end),
         failure: $failure[0], download: $download[0], source: $source[0], search: $search[0], window: $window[0],
         encode: $encode[0], repeats: $repeats, starts: $starts, elapsed_s: $elapsed, scratch_bytes: $scratch}' \
        > "$record.partial" && sync "$record.partial" && mv "$record.partial" "$record" && sync "$run/records" ||
        stop 3 "cannot write the record for $work"
}

# One run directory holds one execution group. Any change needs a new directory.
describe_run() {
    local tool name expected svt
    for tool in "ab-av1 $AB_AV1_SHA256" "ffmpeg $FFMPEG_SHA256" "ffprobe $FFPROBE_SHA256"; do
        read -r name expected <<< "$tool"
        [[ $(command -v "$name") == "$tools/$name" && $(sha "$tools/$name") == "$expected" ]] ||
            refuse "$tools/$name is missing or is not the pinned build"
    done
    svt=$(ffmpeg -hide_banner -nostdin -f lavfi -i testsrc=size=128x128:duration=0.04 -c:v libsvtav1 -f null - 2>&1 |
        sed -n 's/.*SVT-AV1 Encoder Lib //p' | head -n 1)
    [[ -n $svt ]] || refuse "the pinned FFmpeg did not run its AV1 encoder"
    jq -n --arg profile "$PROFILE" --argjson vmaf "$TARGET_VMAF" --argjson preset "$PRESET" \
        --argjson percent "$MAX_PERCENT" --argjson sample "$SAMPLE_MS" --argjson contended "$contended" \
        --arg roster "$(sha "$roster")" --arg excluded "$excluded" --arg url "$base_url" \
        --arg ab "$AB_AV1_SHA256" --arg ffmpeg "$FFMPEG_SHA256" --arg ffprobe "$FFPROBE_SHA256" \
        --arg abv "$(ab-av1 --version)" --arg ffv "$(ffmpeg -version | head -n 1 | cut -d' ' -f3)" --arg svt "$svt" \
        --arg cpu "$(sed -n 's/^model name[[:space:]]*: //p' /proc/cpuinfo | sort -u | paste -sd,)" \
        --argjson cpus "$cpus" --arg affinity "$(sed -n 's/^Cpus_allowed_list:[[:space:]]*//p' /proc/self/status)" \
        --arg quota "$(cat "/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)/cpu.max" 2> /dev/null || echo unknown)" \
        --argjson virtual "$(grep -qw hypervisor /proc/cpuinfo && echo true || echo false)" \
        --argjson memory "$(awk '/^MemTotal/ { printf "%.0f", $2 / 1048576 }' /proc/meminfo)" \
        --arg kernel "$(uname -srm)" --arg filesystem "$(stat -f -c %T "$run")" '
        {profile: {id: $profile, min_vmaf: $vmaf, $preset, max_encoded_percent: $percent, sample_duration_ms: $sample},
         roster_sha256: $roster, excluded: ($excluded | split("\n") | map(select(. != "")) | sort), base_url: $url, $contended,
         tools: {ab_av1: {version: $abv, sha256: $ab}, ffmpeg: {version: $ffv, sha256: $ffmpeg},
                 ffprobe: {sha256: $ffprobe}, svt_av1: $svt},
         executor: {cpu_model: $cpu, logical_cpus: $cpus, allowed_cpus: $affinity, cgroup_cpu_max: $quota,
                    $virtual, memory_gib: $memory, $kernel, scratch_filesystem: $filesystem}}'
}

run_corpus() {
    local roster=${1-} run=${2-} tools='' exclude='' only='' holdout='' contended=false
    local base_url=https://storage.googleapis.com/ugc-dataset/original_videos_h264
    local cpus excluded selected='' runner_sha256 plan position work split generation bytes md5
    local job logs source record began free
    [[ -f $roster && -n $run ]] || usage
    shift 2
    while (($#)); do
        case $1 in
            --tools) tools=$(realpath "${2-}") || usage; shift ;;
            --exclude) exclude=${2-}; shift ;;
            --only) only=${2-}; shift ;;
            --base-url) base_url=${2-}; shift ;;
            --holdout) holdout=1 ;;
            --contended) contended=true ;;
            *) usage ;;
        esac
        shift
    done
    [[ -n $tools && -n $exclude ]] || usage
    mkdir -p "$run/records" "$run/logs" && run=$(realpath "$run") && roster=$(realpath "$roster") || exit 2
    # Tools inherit the descriptor, so leftovers of a killed run hold the lock
    # until they are gone.
    exec 9> "$run/lock"
    flock --timeout 60 9 || refuse "another run, or a tool it left behind, still uses $run"
    trap 'exit 143' TERM
    trap 'exit 130' INT

    export PATH="$tools:$PATH" RUST_LOG=off
    unset AB_AV1_CACHE SVT_LOG
    cpus=$(nproc) runner_sha256=$(sha "${BASH_SOURCE[0]}")
    excluded=$(read_ids "$exclude" "$roster") || exit 2
    plan=$(plan "$roster" "$holdout") || exit 2
    if [[ -n $only ]]; then
        selected=$(read_ids "$only" "$roster") || exit 2
        for work in $selected; do
            grep -q " $work " <<< "$plan" || refuse "$work belongs to the holdout"
        done
    fi
    touch "$run/starts" || exit 2
    describe_run > "$run/run.json.new" || exit 2
    if [[ -f $run/run.json ]]; then
        cmp -s "$run/run.json" "$run/run.json.new" || refuse "tools, machine, roster or exclusions differ from this run directory"
        rm "$run/run.json.new"
    else
        mv "$run/run.json.new" "$run/run.json"
    fi

    while read -r position work split generation bytes md5; do
        record=$run/records/$(printf '%03d' "$position")-$work.json
        [[ -s $record ]] && continue
        [[ -n $selected ]] && ! grep -qx "$work" <<< "$selected" && continue
        grep -qx "$work" <<< "$excluded" && continue
        rm -rf "$run/scratch"
        free=$(($(stat -f -c '%a * %S' "$run")))
        # Kept samples and trial encodes stay below three times the source.
        ((free > 4 * bytes + RESERVE_BYTES)) || stop 3 "only $free bytes free before $work"
        job=$run/scratch logs=$run/logs/$(basename "$record" .json) source=$job/source.mp4 began=$EPOCHSECONDS
        mkdir -p "$job" "$logs" || stop 3 "cannot create scratch"
        say "$position $work $split"
        if (($(grep -cx "$work" "$run/starts" || true) >= MAX_STARTS)); then
            fail run repeated_interruption
        else
            measure "$base_url/${work#ytugc-}_crf_10_ss_00_t_20.0.mp4?generation=$generation" "$bytes" "$md5"
        fi
        publish
        rm -rf "$job"
        say "  $(jq -r '[.status, .failure.stage, .failure.reason, "\(.elapsed_s) s"] | map(select(.)) | join(" ")' "$record")"
    done <<< "$plan"
    say "finished with $(find "$run/records" -name '*.json' | wc -l) records"
}

# Writes one manifest per target, with the outcomes of each partition apart.
export_records() {
    local run=${1-} destination=${2-} executor tools target partition
    [[ -f $run/run.json && -n $destination ]] || usage
    mkdir -p "$destination" || exit 2
    executor=exec-$(jq -cS .executor "$run/run.json" | sha256sum | cut -c1-12)
    tools=tools-$(jq -cS .tools "$run/run.json" | sha256sum | cut -c1-12)
    local -r library='
        def codec: {h264: "H264", hevc: "Hevc", vp9: "Vp9", av1: "Av1"}[.];
        def input: if .source and (.source.codec | codec) then .source |
            {codec: (.codec | codec), width, height} + (if $target == "output_bytes"
                then {basis: .video_bytes, carried: .other_bytes} else {basis: .duration_ms, carried: 0} end) else null end;
        def phase($t): if $t.disturbed then {label: {excluded: "unverified_context"}}
            else {label: {phase: {sequence: .position, ms: ($t.wall_s * 1000 | round)}}} end;
        def outcome:
            if .search.outcome == "no_suitable_crf" then {label: {excluded: "ineligible_outcome"}}
            elif .search == null or ($target != "search_ms" and (.encode == null or .status == "failed")) then {label: {excluded: "missing_measurement"}}
            elif .window.selection == "full_pass" then {label: {excluded: "unverified_context"}}
            elif $target == "search_ms" then phase(.search.timing)
            elif $target == "encode_ms" then phase(.encode.timing) +
                (if (.encode.timing.disturbed | not) and .search.terminal.predicted_encode_seconds > 0
                 then {reference: {foreground_encode_ms: (.search.terminal.predicted_encode_seconds * 1000 | round)}} else {} end)
            else {label: {size: {sequence: .position, total: .encode.bytes, video: .encode.video_bytes}},
                  reference: {size_bytes: .search.terminal.predicted_encode_size}} end;'
    for target in output_bytes search_ms encode_ms; do
        jq -s --arg target "$target" --arg executor "$executor" --arg tools "$tools" --slurpfile run "$run/run.json" "$library"'
            sort_by(.position) | {target: $target, profile: $run[0].profile.id, manifest: {
                revision: "corpus-measurement-v1",
                stage_inputs: (["codec", "width", "height"] + if $target == "output_bytes" then ["video_bytes", "carried_bytes"] else ["duration_ms"] end),
                captures: map({id: "c\(.position)", work, key: (if .source then "sha256-\(.source.sha256)" else "unread-\(.work)" end),
                    $executor, $tools, horizon: (.position - 1), input: input}),
                observations: map({sequence: .position, work, provenance: "native"})}}' \
            "$run"/records/*.json > "$destination/$target-manifest.json" || exit 1
        for partition in validation holdout; do
            jq -s --arg target "$target" --arg partition "$partition" "$library"'
                sort_by(.position) | if any(.[]; .split == $partition) then map(select(.split == "train" or .split == $partition)
                | {id: "c\(.position)"} + outcome) else empty end' \
                "$run"/records/*.json > "$destination/$target-$partition.json" || exit 1
            [[ -s $destination/$target-$partition.json ]] || rm "$destination/$target-$partition.json"
        done
    done
    # Search trials and window content, kept apart from the pre-search manifests.
    for partition in validation holdout; do
        [[ -f $destination/output_bytes-$partition.json ]] || continue
        jq -s --arg partition "$partition" 'sort_by(.position)
            | map(select(.split == "train" or .split == $partition) | {id: "c\(.position)",
                trial: (if .search.outcome == "completed" then .search.terminal
                    | {crf, predicted_percent: .predicted_encode_percent} else null end),
                window: (if .window.paired then .window | {si_mean, mafd_mean} else null end)})' \
            "$run"/records/*.json > "$destination/evidence-$partition.json" || exit 1
    done
    jq -s 'group_by(.split) | map({(.[0].split): (group_by(.status) | map({(.[0].status): length}) | add)}) | add' "$run"/records/*.json
}

# Bash reads a script as it runs. Parsing everything first keeps an edit during a
# long run from changing that run.
main() {
    local mode=${1-}
    shift || usage
    case $mode in
        plan)
            [[ -f ${1-} && ${2-} =~ ^(--holdout)?$ ]] || usage
            plan "$1" "${2-}"
            ;;
        run) run_corpus "$@" ;;
        export) export_records "$@" ;;
        *) usage ;;
    esac
}

main "$@"; exit
