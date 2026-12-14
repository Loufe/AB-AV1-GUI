# Multi-window content fixture replay

[Content evidence research](history-content-evidence-research.md#multi-window-search-and-settled-encode-fixture) interprets the [fixture records](history-content-window-fixture.json). The fixture exercises collection cost and the separation of estimator inputs, tool projections, and settled outcomes. All renditions belong to one generated source work. The fixture has no estimator split.

## Tools and generation

Use Linux with a tmpfs working directory. Put the selected FFmpeg and ffprobe on `PATH` because ab-av1 resolves them there. The recorded tool cohort identifies the binaries by SHA-256 in the fixture. It used ab-av1 0.11.7 and FFmpeg and ffprobe `n8.1.3-17-gc389840894-20261011`. Set `AB_AV1` to the absolute path of the ab-av1 executable before running the commands.

```bash
scratch=$(mktemp -d)
cd "$scratch"
export RUST_LOG=off
for size in 1920x1080 3840x2160; do
  for variant in static motion grain; do
    case "$variant" in
      static) graph="loop=loop=-1:size=1:start=0,setpts=N/(12*TB)" ;;
      motion) graph=null ;;
      grain) graph="loop=loop=-1:size=1:start=0,setpts=N/(12*TB),noise=c0_seed=12345:c0s=25:c0f=t+u" ;;
    esac
    ffmpeg -hide_banner -nostdin -loglevel error -y -filter_threads 1 \
      -f lavfi -i "testsrc2=size=${size}:rate=12" \
      -f lavfi -i "sine=frequency=997:sample_rate=48000" \
      -map 0:v:0 -map 1:a:0 -vf "$graph" -t 7 \
      -c:v libx264 -preset ultrafast -crf 17 -pix_fmt yuv420p -color_range tv \
      -g 12 -keyint_min 12 -sc_threshold 0 -bf 0 -threads:v 2 \
      -c:a aac -b:a 64k -fflags +bitexact -flags:v +bitexact -flags:a +bitexact \
      "${size}-${variant}.mp4"
  done
done
sha256sum ./*.mp4
```

`key` is the SHA-256 of the full generated source file with a `sha256-` prefix. A second generation reproduced all six input files byte for byte on the recorded tools and host. Capture duration, codec, dimensions, frame rate and source packet bytes before search. The fixture stores the pre-search time and size stage inputs described in [Estimation](../ESTIMATION_REPLAY.md#prepare-the-manifest). Source audio packet bytes are the offline carried-byte input because this fixture copies one Advanced Audio Coding (AAC) stream. This pre-search arithmetic still leaves container overhead to be scored as part of the settled file. The capture horizon counts earlier completed search and encode observations in this isolated replay.

## Search, encode, and verify

Run one search followed by its encode for each source in generation order. Measure from subprocess start through reap using a monotonic clock for wall time and child user plus system CPU time. The Bash `time` examples measure the same command boundaries. Probes and frame verification run outside the timed subprocesses.

```bash
search_profile=(
  --stdout-format json --encoder libsvtav1 --preset 11
  --pix-format yuv420p10le --keyint 240 --scd false --svt lp=2
  --samples 3 --sample-duration 1s --vmaf-scale none --vmaf-fps 0
  --vmaf n_threads=4 --vmaf n_subsample=2 --cache false
)
source="$PWD/1920x1080-static.mp4"
output="$PWD/1920x1080-static-av1.mp4"
mkdir -p sample-scratch
time "$AB_AV1" crf-search "${search_profile[@]}" --input "$source" \
  --min-vmaf 90 --max-encoded-percent 1000 \
  --temp-dir "$PWD/sample-scratch" > search.ndjson
crf=$(jq -er 'select(.type == "crf-search-done") | .crf' search.ndjson)
crf_opt=$(jq -en --argjson crf "$crf" '[$crf, 63] | min')
time ffmpeg -hide_banner -nostdin -loglevel error -y -progress pipe:1 -nostats \
  -i "$source" -map 0 -map -0:d -c copy -c:v:0 libsvtav1 \
  -pix_fmt:v:0 yuv420p10le -g:v:0 240 -preset:v:0 11 -crf:v:0 "$crf_opt" \
  -svtav1-params:v:0 "scd=0:crf=$crf:lp=2" -movflags +faststart "$output"
```

A settled result has a successful process exit and `progress=end`. The stream probe verifies AV1, a copied AAC stream, and the same picture dimensions and frame count. Sum `size` over packets by stream index and take the total from the file's byte length. Compare the hash of the copied audio payload independently. Store phase wall times in milliseconds. Retain the ordered `sample-encode-done` rows and the terminal message from structured stdout. The terminal prediction remains a post-search input even when the subsequent encode succeeds.

```bash
for media in "$source" "$output"; do
  stat -c '%s' "$media"
  ffprobe -v error -of json \
    -show_entries stream=index,codec_type,codec_name,width,height,r_frame_rate,pix_fmt,color_range,nb_frames,start_time,duration:format=duration \
    "$media"
  ffprobe -v error -of json -show_entries packet=stream_index,size,pts_time,flags \
    "$media" | jq '.packets | group_by(.stream_index) | map({index: .[0].stream_index, bytes: (map(.size | tonumber) | add)})'
  ffmpeg -hide_banner -nostdin -loglevel error -i "$media" \
    -map 0:a:0 -c copy -f hash -hash sha256 -
done
```

Run the copy check outside timings in a fresh directory. The 7 s duration and 12 fps cadence resolve to requests at 1, 3 and 5 s, with 12 frames per window. Each requested seek lands on a source keyframe. Compare all decoded frame hashes without presentation timestamps, which can change during remuxing. The kept names locate artifacts only for this pinned check. The fixture records the SHA-256 of the ordered, newline-separated frame hash strings with no trailing newline.

```bash
mkdir -p verify-scratch
"$AB_AV1" sample-encode "${search_profile[@]}" --input "$source" \
  --crf 35 --temp-dir "$PWD/verify-scratch" --keep
name=$(basename "$source" .mp4)
for start in 1 3 5; do
  sample=$(find verify-scratch -name "$name.sample$start+12f.mkv" -print)
  ffmpeg -hide_banner -nostdin -loglevel error -threads 2 -i "$sample" \
    -map 0:v:0 -c:v rawvideo -threads 1 -f framehash -hash sha256 - |
    awk -F ', *' '!/^#/ {print $NF}' > copied.sha256
  ffmpeg -hide_banner -nostdin -loglevel error -filter_threads 1 -threads 2 \
    -ss "$start" -i "$source" -map 0:v:0 -an -sn -dn -frames:v 12 \
    -fps_mode passthrough -c:v rawvideo -threads 1 -f framehash -hash sha256 - |
    awk -F ', *' '!/^#/ {print $NF}' > direct.sha256
  test "$(wc -l < direct.sha256)" -eq 12
  cmp copied.sha256 direct.sha256
done
```

## Collector modes

Run all five modes in this order for warm-up, then rotate the start mode forward by one each round for five retained rounds. Each mode runs three FFmpeg processes in seek order. Sum the three window times per mode for each round, then take the median across the retained rounds. Apply the same procedure to CPU time. Decode and resize passes establish independent baselines. The budget comparison uses the entire measured combined pass, including the separate decode and process launches. Trim inside every graph before computing metrics. The pinned FFmpeg allowed a filter to observe a thirteenth frame when the output frame limit alone was 12.

| Mode | Filter graph |
| --- | --- |
| Decode | `trim=end_frame=12` |
| Resize | `$resize` |
| SI | `$resize,siti,metadata=mode=print:key=lavfi.siti.si:file=-` |
| MAFD | `$resize,scdet,metadata=mode=print:key=lavfi.scd.mafd:file=-` |
| Combined | `$resize,siti,scdet,metadata=mode=print:file=-` |

```bash
resize=trim=end_frame=12,scale=480:270:flags=area+accurate_rnd:in_range=tv:out_range=tv,format=yuv420p
graph="$resize,siti,scdet,metadata=mode=print:file=-"
for start in 1 3 5; do
  time ffmpeg -hide_banner -nostdin -loglevel error -filter_threads 1 -threads 2 \
    -ss "$start" -i "$source" -map 0:v:0 -an -sn -dn -frames:v 12 \
    -fps_mode passthrough -vf "$graph" -f null - > "features-$start.txt"
done
```

For each window retain the mean of all 12 frame SI values and the mean of the 11 consecutive-frame MAFD values after dropping the first frame's initialization value. Use the source cadence and preserve the 16:9 frame aspect ratio. The graph explicitly interprets the `yuv420p` source as limited-range and emits limited-range pixels. The source stream probe leaves the range tag absent. Size, scaler, cadence, stream selection, pixel format, range, filter options and aggregation define the feature. The single-feature passes and combined pass must report identical means for each matching window.
