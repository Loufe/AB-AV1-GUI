# Corpus measurement protocol

This protocol fixes how the [source roster](ugc-source-works.md) is measured and which predictions are scored. It applies before any validation outcome under this profile is read. The [evaluation protocol](estimation.md#evaluation-protocol) keeps its split, metrics and gates. The [runner](../../tools/measure-corpus.sh) implements the capture rules and exports the [evaluator inputs](../ESTIMATION_REPLAY.md#prepare-the-manifest).

## Question

A finished search supplies ab-av1's own size projection. The run asks whether search trials or window content can improve on that projection. It also asks whether window content improves the size estimate available before a search. The same records give the existing pre-search candidate its first qualified search and encode times.

## Profile

Search each untouched publisher file with the application's command and defaults: SVT-AV1 preset 6, VMAF 95, an 80% size ceiling, automatic VMAF scaling and software decoding. Encode the whole file with the application's encode command at the selected CRF. The [adapter](../../crates/crfty-engine/src/ab_av1/operation.rs) defines both commands. Two arguments differ from the application's search. `--keep` retains the sampled window for checks. `--sample-duration` is 6,667 ms instead of 20 s.

The default window cannot answer the question on these files. In ab-av1 0.11.7 requested samples covering at least 85% of the input turn the search into a full pass. A full pass returns the encoded length of the whole file as its projection. On a 20 s training file at CRF 57.5 the default setting projected 352,589 bytes and the separate full encode produced exactly 352,589 bytes. Any correction would then be scored against a projection that already equals the outcome. [Window selection](https://github.com/alexheretic/ab-av1/blob/v0.11.7/src/command/sample_encode.rs#L159-L180)

The window length controls a second artifact. A shorter window starts with a keyframe that the full encode spreads over more frames, and a correction could learn that overhead instead of content. On the same file, windows of 2 s and 4 s each encoded to about 115 kB, nearly all of it one keyframe. A 6,667 ms window holds 200 frames at 30 fps. That is one keyframe per 200 frames, the same as the three keyframes that the 240-frame interval puts in a 600-frame encode. At 24 fps, a default 20 s window on a long title is balanced too. With 200 frames the projection for that file was 352,678 bytes. Two thirds of each file stay unseen, so the projection can still miss.

Automatic sampling selects one window per file and requests it at 6 s. The stream copy starts at the preceding source keyframe. The published headers of all 194 training and validation files list one H.264 stream at 30 fps with 597 to 600 frames, so every window has 200 frames. If a file still triggers a full pass, its record remains and its labels are excluded.

These measurements cannot establish:

- the projection error on long titles, where one 20 s window stands for up to 12 minutes and unseen scenes matter more
- searches with several windows, copied audio, hardware decoding, other presets or quality targets
- behaviour on ordinary library sources, because every input is a CRF 10 rendition
- search time on long titles, because search work follows the window length and these files share one nominal duration
- the effect of frame rate, which is the same for every file
- timing or collector cost on another machine or tool build

## Order and split

Measure all training works, then all validation works. Within each split, sort by the BLAKE2b-256 digest of `crfty-corpus-order-v1:` followed by the work ID. The order depends on no media property or outcome. It mixes resolutions, so slow drift of the machine cannot line up with frame size. Training first gives every validation target the same complete training horizon.

`measure-corpus.sh plan docs/design/ugc-source-works.csv` prints the order. Its output has 194 rows and SHA-256 `ffb12ae5cb02555c17b5fce90d13e0a9eebd42452468d9d247230a266b1c8680`. A work's position is its observation sequence, and the preceding position is its horizon. Exclusions and failures leave gaps. No other work moves.

The runner recomputes each split from the work ID and refuses a roster that disagrees. Holdout works stay out of the plan without `--holdout`. With that flag they follow validation, after every earlier work has a record.

## Capture

Run one work at a time, with one command at a time.

1. Download the exact generation. Check its length and MD5, compute its SHA-256 and flush it to disk.
2. Record the stream layout, packet bytes per stream and decoded frame count. Any decoder error, missing picture stream or second video stream is a `source` failure.
3. Search with the cache disabled. Keep every trial in order. A search is finished only if one terminal event ends the stream and agrees with the exit status.
4. Copy the window again from the source at the seek and frame count ab-av1 used. Compute SI and MAFD from that copy at 480 pixels wide with the [pilot's filter](ugc-size-pilot.md#measurements). Time the copy and the filter separately from the search.
5. Outside the timings, compare the ordered SHA-256 frame hashes of the retained window and the copy. Features count only if the sequences match.
6. After a successful search, encode the whole file. Require a successful exit, `progress=end`, one 10-bit AV1 stream, the source dimensions and the source's decoded frame count. Record the packet bytes and the file length.
7. Write the record under a temporary name, flush it, then rename it. Delete the media last.

A work ends as `measured`, `no_suitable_crf` or `failed`. A failure names its stage and reason and keeps whatever earlier stages produced. A failed collector loses only the features. The runner tries no fallback target after `no_suitable_crf`.

Conditions that would spoil every later work stop the run without writing a record. These are an unreachable host, low disk space and a machine that stays busy for 30 minutes. Starting the runner again resumes at the first work without a record. A work whose measurement started three times without finishing is recorded as `repeated_interruption`.

## Timing qualification

Nothing else may run on the machine. The runner compares the machine's busy time with the CPU time of its own command for every timed phase.

- Before a timed phase, wait until all processes together use at most 2% of CPU capacity over 3 s.
- A phase is disturbed if other processes used more than 2% of capacity, if the hypervisor withheld more than 1%, or if wall time and uptime differ by over 1 s. Short phases have an allowance of 0.25 CPU seconds.
- Repeat a disturbed phase once. Keep the first result in the record. If the repeat is also disturbed, its time label is `unverified_context`.
- Repeat a search once if it ends without a terminal event. Record a second such end as a failure.
- Disturbance never excludes a size, because contention does not change the encoded bytes.

Wall time spans process launch to exit. CPU time covers the tool and the descendants it waited for. These limits detect other guest processes and reported steal time. They cannot detect frequency changes or a busy host that reports no steal.

One run directory holds one execution group. It records the tool hashes and versions, encoder library version, CPU model, processor count and affinity, visible CPU quota, memory, kernel and scratch filesystem. The runner refuses to continue if any of these differ, or if the roster or exclusions changed. The export derives the opaque group IDs from the recorded facts. Each encode also records the encoder version that the process itself reported.

## Predictions and scoring

Score each work once with equal weight. For size, the outcome is the settled file length. Error is the natural logarithm of prediction over outcome.

| Stage | Method | Role |
| --- | --- | --- |
| After search | Raw ab-av1 projection | Reference |
| After search | Trial neighbours | Candidate A |
| After search | Trial and content neighbours | Candidate B |
| Before search | Median ladder | Comparator for size, search time and encode time |
| Before search | Kernel-weighted quantiles | Existing candidate for the same three targets |
| Before search | Content neighbours | Candidate C, size only |

All three new candidates share one rule. Eligible neighbours are earlier training works in the same execution group with a size label, the same codec and an oriented pixel count strictly between half and twice the target's. Candidates B and C also need matched windows. Require 22 eligible works and a complete target, otherwise return no prediction.

Replace each coordinate with the share of eligible training values below it, counting ties as half. Sum the absolute differences over the coordinates. Take the 11 closest works, with the earlier position first among equals. The prediction multiplies a base by the median ratio of those works. The smallest and largest of the 11 ratios bound its interval. If the target's ratio follows the same distribution, it falls between them with probability 10/12, close to the nominal 80% that the calibration gate checks.

| Candidate | Coordinates | Base | Ratio |
| --- | --- | --- | --- |
| A | Selected CRF, terminal predicted percentage | Raw projection | Settled file bytes to raw projection |
| B | Candidate A's coordinates, SI mean, MAFD mean | Raw projection | Settled file bytes to raw projection |
| C | SI mean, MAFD mean | Source video bytes | Output video bytes to source video bytes |

Candidate C adds carried bytes to the product. The constants 11 and 22 are fixed here without tuning. The 29 training works at 2160p leave room for only seven missing labels before the larger frame size loses its predictions. The [earlier comparison](ugc-search-comparison.md) already rejected one common correction for all works, so it is not scored again. The [scorer](../../crates/crfty-engine/examples/estimation/neighbours.rs) was committed before the first validation work was measured.

Apply the improvement gate on validation.

- Candidate A passes if it beats the raw projection.
- Candidate B passes if it beats both the raw projection and candidate A, whether or not A passed. Content has to add something to trials, which cost nothing extra.
- Candidate C passes if it beats the median ladder.

The gate requires at least 10% lower median absolute log error on the works both methods predict. The 95% paired bootstrap interval must also exclude zero, using the evaluator's 10,000 resamples and seed. Coverage must not fall below the evaluation protocol's 75%. Content passes only through candidate B or C. SI and MAFD are tested together, so a pass does not show which one matters. A rejected candidate stays rejected for this profile.

Report 1080p and 2160p separately as descriptions, along with every excluded work and reason. Gate decisions use the combined set. The validation split includes four works whose outcomes under the pilot's shorter profile are known. Report the result with and without them. The pilot's ten training works were measured in rehearsals, with 8 s windows and with this profile, before the protocol was fixed. The change to 6,667 ms follows from the keyframe count above.

Score the existing kernel candidate and the ladder with the [offline evaluator](../ESTIMATION_REPLAY.md). Report time targets only from undisturbed phases. The collector's share is its summed wall time divided by summed search wall time over all works with both, including searches that found no suitable CRF. The [5% budget](history-collection-budgets.md#quality-search-5-percent-aggregate) is a separate test from accuracy.

## Opening the holdout

Open it once, and only if a candidate passed on validation. Before then, freeze the exclusions and the scorer and record the manifest digests. Check that enough holdout works remain. The gate needs 40 labelled works from 42, and a search that finds no suitable CRF supplies no size label. If the share of such searches in training and validation makes 40 unlikely, leave the holdout closed and report the validation result.

## Run

The tools are the [pilot's binaries](ugc-size-pilot.md#measurements). Take `ab-av1-v0.11.7-x86_64-unknown-linux-musl.tar.zst` from the [ab-av1 release](https://github.com/alexheretic/ab-av1/releases/tag/v0.11.7). Take `ffmpeg-n8.1.4-43-gfc652537fd-linux64-gpl-8.1.tar.xz` from the [FFmpeg build of 2026-12-19](https://github.com/BtbN/FFmpeg-Builds/releases/tag/autobuild-2026-12-19-13-21). Other daily builds of the same revision differ in their bytes. The archives have SHA-256 `40c035df608162fcb1c991d1474bc9bc8817e0354ac7aef5be5314d3efd64069` and `7148feebc565bc7d50d7e20323a8246de80da9c17547f70e0d7061dc081ea883`. Put `ab-av1`, `ffmpeg` and `ffprobe` in one directory. The runner checks each executable.

The exclusion file lists one work ID per line. Text after the ID is a free comment. An unknown ID stops the run. Settle the list before the first work, because a later change needs a new run directory.

```bash
tools/measure-corpus.sh run docs/design/ugc-source-works.csv "$run" \
  --tools "$tools" --exclude "$exclusions"
tools/measure-corpus.sh export "$run" "$evaluation"
cargo run --locked -p crfty-engine --example estimation -- audit \
  "$evaluation"/{output_bytes,search_ms,encode_ms}-manifest.json
cargo run --locked -p crfty-engine --example estimation -- validation \
  "$evaluation"/output_bytes-{manifest,validation}.json \
  --neighbours "$evaluation"/evidence-validation.json
```

Under `neighbours`, the report holds the four comparisons for all works, without the pilot's four and per frame size. It also lists every prediction, so large misses stay visible beside the medians. Score the two time targets with their own files and no `--neighbours`.

Killing the runner is safe at any point, and its tools stop with it. The runner needs free space for four times the next source plus 2 GB. `--only` restricts a rehearsal to listed works. `--contended` skips the quiet checks and marks every timing as disturbed. The export writes validation and holdout outcomes to separate files, so a validation replay never reads a holdout outcome.
