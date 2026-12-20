# Video size validation at source dimensions

This pilot compares a pre-search median and ab-av1's post-search size projection with measured AV1 files. It uses four-second video-only renditions of 14 works from YouTube's user-generated content collection. The two predictors have different inputs and serve different stages.

## Source selection

Before searching, split the [frozen roster](ugc-source-works.md) by publisher resolution label and partition. For each of `1080P` and `2160P`, select the five smallest training objects and two smallest validation objects by download bytes. Break ties by work ID in ASCII order. Run training before validation, then order each partition by nominal height and bytes. This intentionally favours smaller downloads. No holdout object enters the pilot.

The 14 downloads totaled 883,173,222 bytes. All seven `1080P` entries measured 1920×1080. The five `2160P` training entries measured 3840×2160. Of the two validation entries, `Animation_2160P-6f3b` measured 3032×2304 with spherical mapping and `Gaming_2160P-2b92` measured 4096×2160. The evaluator assigns the animation to its 1440p pixel bucket and the game to 4K. Both remain in the frozen set.

## Measurements

Use the roster's exact generations and verify each length, MD5 and whole-file SHA-256. The [measurement records](ugc-size-measurements.json) include the download hashes and dimensions, output hashes, retained window checks and ordered search events. The [manifest](../../crates/crfty-engine/examples/estimation/fixtures/ugc-manifest.json) keys identify the prepared input files by SHA-256. Its horizons count prior completed observations in this isolated run.

Use the [public default-window binaries](public-window-cost.md#default-20-s-windows) on Linux x86-64. They include ab-av1 0.11.7 and FFmpeg `n8.1.4-43-gfc652537fd-20261219` with SVT-AV1 `4.3.0-152-g5fdf6b2f3`. In the [size pilot procedure](estimation-size-pilot.md#measurement), set `start=2` and replace the preparation filter with `fps=24,setsar=1`. This preserves the decoded dimensions and standardizes the cadence and keyframes. The video packet sum of that H.264 rendition supplies the input byte basis. Estimated carried bytes are zero.

Keep the search profile at VMAF 90, preset 11 and two one-second requests. Add `--keep --temp-dir "$scratch"` with a fresh directory per work. Two interrupted searches on `Gaming_2160P-673d` and `Gaming_2160P-2b92` left no terminal records. Both restarted from scratch with the same inputs and profile. Only complete searches enter the measurements.

Use the selected CRF for the full encode and add `-progress pipe:1 -nostats`. Check for a successful exit, `progress=end`, one 10-bit AV1 stream at the prepared dimensions and 96 decoded frames. Record the sum of the video packet sizes separately from the complete MP4 length in the [labels](../../crates/crfty-engine/examples/estimation/fixtures/ugc-validation.json). The reference uses the terminal `predicted_encode_size` unchanged.

For spatial information (SI) and mean absolute frame difference (MAFD), read the two retained source samples under the search directory, including hidden subdirectories. They have suffixes `.sample0.6666667+24f.mkv` and `.sample2.3333333+24f.mkv`. The seek values identify the requests. The [frame sequence hashes](public-window-cost.md#default-20-s-windows) identify the 24 decoded pictures in each copy. All 28 sequences were distinct.

```bash
resize="scale=480:-2:flags=area+accurate_rnd:in_range=tv:out_range=tv"
graph="trim=end_frame=24,$resize,format=yuv420p,siti,scdet,metadata=mode=print:file=-"
ffmpeg -hide_banner -nostdin -loglevel error -filter_threads 1 -threads 2 \
  -i "$sample" -map 0:v:0 -an -sn -dn -fps_mode passthrough -frames:v 24 \
  -vf "$graph" -f null - > features.txt
```

Treat the untagged prepared video as limited-range. Scale to 480 pixels wide with proportional even height, including the complete coded frame for the spherical clip. Start a new filter process for each sample. Average all 24 SI values and the 23 MAFD values after initialization, then round each mean to six decimals.

## Replay

Run the [offline evaluator](../ESTIMATION_REPLAY.md) from the workspace root. The audit gives ten training works and four validation works, each with a distinct key. The measured labels cover size only.

```bash
fixtures=crates/crfty-engine/examples/estimation/fixtures
cargo run --locked -p crfty-engine --example estimation -- audit \
  "$fixtures/ugc-manifest.json"
cargo run --locked -p crfty-engine --example estimation -- validation \
  "$fixtures/ugc-manifest.json" \
  --expect-manifest 45ca53faa59f646ed13531178333faf99f8fd0e297ef24d279a8c0e882eb7921 \
  "$fixtures/ugc-validation.json"
```

## Validation results

All 14 complete searches returned a selected CRF across 79 uncached sample trials. All 14 full encodes settled. The native estimator withheld all four validation predictions. For each validation input, five training works had positive resolution weight. Their output-to-input video byte ratios spanned a factor of 4.64 for the two 1080p targets and 6.26 for the other two. Both exceeded the fourfold interval limit.

The median comparator multiplies input video bytes by the median training video ratio for the same codec and resolution bucket. The animation used the codec median across all ten training works because its bucket was empty. The table rounds predictions to bytes. Signed errors use the natural logarithm of the unrounded prediction divided by the settled file length.

| Validation work | Comparator bytes | Search bytes | Settled video bytes | Settled file bytes | Comparator log error | Search log error |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Lecture 1969 | 87,682 | 372,510 | 95,906 | 97,239 | −0.10345 | +1.34309 |
| HowTo 03fd | 73,942 | 309,332 | 246,269 | 247,602 | −1.20855 | +0.22259 |
| Animation 6f3b | 135,256 | 714,726 | 674,855 | 676,188 | −1.60930 | +0.05543 |
| Gaming 2b92 | 454,605 | 2,118,074 | 1,787,096 | 1,788,445 | −1.36967 | +0.16916 |

The comparator underestimated all four files. Search overestimated all four, with the largest miss on the lecture at 3.83 times its settled size. The evaluator's median absolute log error was 1.20855 for the comparator and 0.16916 for search. The small validation set, deliberate selection by download size and short video-only renditions limit these comparisons.

The [post-search comparison](ugc-search-comparison.md) tests corrections to the raw projection using these same windows and settled files.
