# Public video collection cost

This benchmark compares the independent cost of collecting spatial information (SI) and mean absolute frame difference (MAFD) with the ab-av1 searches the features would inform. It uses three public source works at their downloaded resolutions and frame rates for short windows and the two longer works for [default 20 s windows](#default-20-s-windows). It also checks whether direct decoding at the requested seeks gives the frames that ab-av1 receives from its stream copies. The [generated multi-window fixture](history-content-window-fixture.md) uses regular keyframes.

## Three 2 s windows

The copy-and-filter collector consumed **2.43% of search wall time** across the three works. The sum of per-work medians was 4.562 s for collection and 187.539 s for search. The paired round shares ranged from 2.18% to 2.91%, and the two successful works alone yielded 2.33%. The [5% cap](history-collection-budgets.md#quality-search-5-percent-aggregate) covers the sum of all added collectors. This measurement covers one collector on this workload.

Collector columns report median wall and child CPU time in milliseconds over five retained rounds. Every copy-based mode includes three new stream copies and three new FFmpeg decode processes. The combined filter added a median paired 816 ms of CPU time over copy and resize for Elephants Dream, 847 ms for Caminandes, and 2,111 ms for FourPeople.

| Work | Copy and decode | Copy and resize | Copy and combined | Copy and combined wall range | Direct combined |
| --- | ---: | ---: | ---: | ---: | ---: |
| Elephants Dream | 134 / 174 | 162 / 207 | 934 / 1,029 | 918–966 | 896 / 1,006 |
| Caminandes | 670 / 981 | 706 / 1,042 | 1,194 / 1,901 | 1,181–1,288 | 1,239 / 2,101 |
| FourPeople | 910 / 1,150 | 952 / 1,219 | 2,435 / 3,387 | 2,382–3,133 | 3,591 / 5,100 |

Each search ran four trials in every repetition. Search medians and ranges cover all three repetitions per work, including the typed no-suitable-CRF result. The share compares the median copy-and-combined pass with the median search. Search wall times varied across repeats, while child CPU times were steadier on each work. Commands ran serially without concurrent local builds.

| Work | Search wall / CPU (s) | Search wall range (s) | Terminal outcome | Collector share |
| --- | ---: | ---: | --- | ---: |
| Elephants Dream | 31.59 / 74.13 | 28.57–44.64 | No suitable CRF | 2.96% |
| Caminandes | 62.76 / 130.21 | 53.15–68.06 | CRF 30 | 1.90% |
| FourPeople | 93.19 / 198.36 | 87.68–105.94 | CRF 28.75 | 2.61% |

VMAF auto-scaling scores the 540p and 720p sources at 1080p and affects the search denominator. Both workloads leave multiple 20 s windows per source, faster search profiles, 4K compressed media, hardware decoding, cold storage, and network storage unmeasured. Predictive value and estimator eligibility depend on a separate [held-out comparison](estimation.md#metrics-and-acceptance).

### Window identity

All nine reproduced stream copies matched the ordered decoded frame hashes from ab-av1's kept source samples and produced identical per-frame SI and MAFD values. The direct decodes matched zero of the nine frame sequences. These checks compare decoded pictures before VMAF scaling or cadence conversion. Requested seek times alone did not establish window identity on these sources.

FourPeople had one packet marked as a keyframe, at 0 s. Its three copied windows each contained the first 120 decoded frames, even though the requested seeks were 1, 4, and 7 s. The nine requests therefore yielded seven distinct frame sequences across the workload. The [measurement records](public-window-cost.json) include the cost of all nine copies and decodes, along with terminal messages, frame hashes and window means.

### Sources and search profile

Download Elephants Dream, Caminandes and FourPeople and verify the [pilot checksums](estimation-size-pilot.md#sources-and-grouping). Extract the MP4 files from their archives and use all three downloaded videos as-is. This preserves the original keyframe placement. The four-second pilot transcodes used a one-second keyframe grid.

| Work | Video stream | Source duration (s) | Requested start times (s) | Requested frames per window |
| --- | --- | ---: | --- | ---: |
| Elephants Dream teaser | `mpeg4`, 960×540, 24 fps, full-range | 75.250 | 17, 36, 55 | 48 |
| Caminandes, Gran Dillama | H.264, 1920×1080, 24 fps, limited-range | 146.042 | 35, 72, 109 | 48 |
| FourPeople | VP9, 1280×720, 60 fps, limited-range | 10.017 | 1, 4, 7 | 120 |

The host is a Linux x86-64 VM with four Ryzen 5 5600X vCPUs and tmpfs scratch. The binaries match the generated fixture and use ab-av1 0.11.7 and FFmpeg and ffprobe `n8.1.3-17-gc389840894-20261011`. [Pinned tool identities](history-content-window-fixture.json)

Searches use the adapter's SVT-AV1 preset 6, 10-bit 4:2:0, a keyframe interval of 240, VMAF 95, an encoded-size ceiling of 80%, and a disabled sample cache. This cohort uses software decode throughout. The application defaults to hardware-preferred decoding and resolves the decoder at execution. The pinned ab-av1 VMAF defaults use automatic scaling and 25 fps scoring. [Adapter arguments](../../crates/crfty-engine/src/ab_av1/operation.rs), [analysis defaults](../../crates/crfty-core/src/constants.rs), [decoder preference](../../crates/crfty-core/src/job.rs)

The explicit three two-second requests replace the automatic sample count and 20 s window length. The default profile would produce one sample for each short source. Six seconds of requested sampling stays below the 85% fallback to a full pass on every input, and 2 s exercises the whole-second seek rounding used by the default profile. [ab-av1 window selection](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/command/sample_encode.rs)

The workload counts each invocation at its fixed requested target. It keeps the Elephants Dream searches that ended with a typed no-suitable-CRF response at the joint VMAF and size limits. Application fallback targets and downstream encoding are outside these measurements.

### Replay

On Linux use tmpfs scratch. Put the pinned FFmpeg and ffprobe binaries on `PATH` and set `AB_AV1` to the pinned binary. Use an absolute media path and a fresh temporary directory for each invocation. Disable Rust logging with `RUST_LOG=off`.

```bash
profile=(
  --stdout-format json --encoder libsvtav1 --pix-format yuv420p10le
  --keyint 240 --scd false --cache false --preset 6
  --samples 3 --sample-duration 2000ms
)
time "$AB_AV1" crf-search "${profile[@]}" --input "$source" \
  --min-vmaf 95 --max-encoded-percent 80 --temp-dir "$search_scratch" \
  > search.ndjson 2> search.stderr
```

Reproduce the stream copy for each requested window, then measure the combined filter on that copy. Count all subprocess launches, reads, and writes of these two commands. Each filter process starts with fresh frame state. The graph trims before the metrics because a frame limit on the output alone can allow extra metadata. Set `range_in` to `pc` for Elephants Dream and `tv` for both other works. Use the full 16:9 frame, with no crop and no cadence conversion. SI is the mean of all emitted frame values. MAFD is the mean of adjacent frame values after dropping the first frame's initialization value.

```bash
trim="trim=end_frame=$frames"
resize="$trim,scale=480:270:flags=area+accurate_rnd:in_range=$range_in:out_range=tv,format=yuv420p"
graph="$resize,siti,scdet,metadata=mode=print:file=-"
time ffmpeg -hide_banner -nostdin -loglevel error -y \
  -ss "$start" -i "$source" -frames:v "$frames" -c:v copy -an -sn "$sample"
time ffmpeg -hide_banner -nostdin -loglevel error -filter_threads 1 -threads 2 \
  -i "$sample" -map 0:v:0 -an -sn -dn -frames:v "$frames" \
  -fps_mode passthrough -vf "$graph" -f null - > features.txt
```

For the copy-and-decode and copy-and-resize baselines, replace the graph with `$trim` and `$resize`, respectively. For the direct combined comparator, skip the copy and use `-ss "$start" -i "$source"` with the combined graph. Each mode runs all three windows in ascending seek order. Sum independent subprocess wall times for the full pass each round. Measure CPU time as child user plus system time, including the search's descendants, and use a monotonic clock from launch to reap. The measurement captured subprocess stdout and stderr in pipes. Temporary directory setup and cleanup, metadata parsing, and search validation ran outside the timing.

Run one collector warm-up and five retained collector rounds. The warm-up work order is Elephants Dream, Caminandes, FourPeople. The warm-up mode order is direct, copy and combined, copy and decode, copy and resize. Rotate each starting position by one each round. In rounds 1 through 3 run a fresh search after the four collectors for the current file. Read source media and create sample artifacts on tmpfs throughout. Divide the sum of per-work collector medians by the sum of per-work search medians for the workload share, using the full cost of the matching collector pass.

For window verification outside timing, run `sample-encode` with the same profile, `--crf 35` and `--keep` in a fresh temporary directory. Replay the three stream copies independently. Compare the decoded frames of each reproduced copy with its kept source sample and the directly decoded window using the [frame-hash procedure](history-content-window-fixture.md#search-encode-and-verify). Substitute the frame counts and seek times in the table above for the generated fixture’s values. Expect the direct comparison to differ. Keep the frame hash order and exclude timestamps, which can change during remuxing. Compare the complete per-frame SI and MAFD output from each reproduced copy with its kept source sample before aggregating those values.

## Default 20 s windows

Automatic sampling selected one 480-frame window per work at 24 fps. FourPeople runs for only 10.017 s and would trigger a full pass. Both reproduced stream copies matched their retained ab-av1 samples by ordered frame hash and by complete per-frame filter output. Direct seeks changed both feature means on each work. The [measurement records](public-default-window-cost.json) include all three frame sequence hashes per request, both sets of means, collector timings and search events.

Collector columns give median wall and child CPU time in milliseconds over five rounds after warm-up. Each copy-based mode includes a fresh stream copy and one decode.

| Work | Seek (s) | Copy and decode | Copy and resize | Copy and combined | Copy and combined wall range | Direct combined |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Elephants Dream | 27 | 267 / 455 | 293 / 621 | 3,618 / 4,080 | 3,472–3,799 | 3,563 / 4,035 |
| Caminandes | 63 | 1,862 / 3,192 | 1,899 / 3,510 | 3,956 / 7,125 | 3,746–4,055 | 3,907 / 7,066 |

The sum of the two copy-and-combined medians was 7.574 s, **3.89%** of 194.878 s across two complete searches. One search per work gives no measure of search variability. These observations alone cannot establish compliance with the 5% aggregate budget. The denominator includes the typed no-suitable-CRF outcome and excludes an interrupted Elephants Dream attempt that returned no terminal event.

| Work | Trials | Search wall / CPU (s) | Terminal outcome | Collector share |
| --- | ---: | ---: | --- | ---: |
| Elephants Dream | 6 | 107.89 / 332.28 | No suitable CRF | 3.35% |
| Caminandes | 3 | 86.98 / 245.32 | CRF 27.75 | 4.55% |

To replay, use the [commands above](#replay) with ab-av1 0.11.7 and FFmpeg and ffprobe `n8.1.4-43-gfc652537fd-20261219`. Remove `--samples 3` and set `--sample-duration 20000ms` for both search and verification. Use the seeks in the collector table and `frames=480`. Hash the ordered lowercase frame digests joined by newlines with SHA-256, omitting the final newline. Average SI across all 480 frames and MAFD across the 479 transitions.

Run the four collector modes serially on the same Linux VM and tmpfs setup, alternating the starting work and rotating the starting mode as above. After all six rounds and verification, run one uncached search per work in table order. No local builds ran during measurement. The FFmpeg build and search repetition count differ from the short-window study. Keep the two sets of timings separate.

## Hosted default windows

The [hosted experiment](https://github.com/Loufe/AB-AV1-GUI/actions/runs/50592127555) repeated the two 20 s requests on Ubuntu 24.04 and Windows. Each runner used its temporary filesystem for both inputs and scratch. On each runner the [measurement script](https://github.com/Loufe/AB-AV1-GUI/commit/003b6c9dd33a3de00b2c349e8e716775e1720281) ran FFmpeg `n8.1.4-43-gfc652537fd-20261219` followed by `n9.1-55-g7b14643730-20261219` with ab-av1 0.11.7. The [records](hosted-window-cost.json) identify every executable and source by SHA-256. The script checks the release archive digests before extraction. A future rolling release requires a new measurement group.

All eight combinations of runner, build and work reproduced the ordered 480 frames and complete filter output from the corresponding retained sample. The SI and MAFD series also matched across all four groups for each work. Both direct seeks reproduced the earlier direct frame hashes and disagreed with the retained samples. Each Elephants Dream search ended without a suitable CRF after six trials. Each Caminandes search selected CRF 27.75 after three trials. The reported VMAF scores matched across builds. Projected size percentages differed slightly.

| Runner | FFmpeg | Elephants Dream (s) | Caminandes (s) | Both searches (s) | Collector share |
| --- | --- | ---: | ---: | ---: | ---: |
| Ubuntu | 8.1 | 2.099 | 2.447 | 184.521 | 2.46% |
| Ubuntu | 9.1 | 2.105 | 2.483 | 179.084 | 2.56% |
| Windows | 8.1 | 2.265 | 2.688 | 128.036 | 3.87% |
| Windows | 9.1 | 2.306 | 2.790 | 127.330 | 4.00% |

The work columns give median collector wall time. Alternate the work order for six rounds, starting with Elephants Dream. Sum copy and filter time within a round. Exclude round zero and take the median of the remaining five sums per work. Check the filter output of every timed pass against the retained sample. Divide the sum of medians by the combined wall time of one uncached search per work. The trial arrays preserve report order. The feature hash covers the UTF-8 JSON serialization of the two numeric series in SI and MAFD order, including the initialization value. The metadata hash covers the full filter output with LF endings.

On Windows with FFmpeg 9.1, Caminandes alone used 4.86% of search time. The [5% budget](history-collection-budgets.md#quality-search-5-percent-aggregate) covers all added collectors together. These two warm sources cannot establish that budget for other profiles or storage. Fixed build order, single searches and different host hardware limit timing comparisons. The executable hashes identify the selected tools. They do not attest the loaded encoder or isolate an operating system effect.
