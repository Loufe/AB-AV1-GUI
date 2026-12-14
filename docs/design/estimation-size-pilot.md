# Video size validation pilot

The [offline evaluator](estimation.md#offline-replay) can replay this small, video-only experiment without downloading media. It exercises the video packet basis, model support and settled file scoring. One validation work cannot establish accuracy or calibration. No held-out work enters this experiment.

## Sources and grouping

Use the following order. The five conference clips from the [Xiph test collection](https://media.xiph.org/video/derf/) form one conservative source group, `vidyo`. The [Blender films](https://studio.blender.org/films/) have distinct work IDs. The fixed hash split assigns `vidyo` and `elephantsdream` to training and `caminandes` to validation. All inputs share one Linux executor and tool profile for this size check. The pilot excludes timing labels.

| Input | SHA-256 of download |
| --- | --- |
| [FourPeople](https://media.xiph.org/video/derf/webm/FourPeople_1280x720_60.webm) | `1e4a5df7e67ae985370321cc2c91b8595f7e3433ad8ee1e84da7a26ff5254deb` |
| [Johnny](https://media.xiph.org/video/derf/webm/Johnny_1280x720_60.webm) | `58e58fb9d7f980b241123b04146058b12f386f59a6a56db6f293199824772ace` |
| [vidyo1](https://media.xiph.org/video/derf/webm/vidyo1_720p_60fps.webm) | `a090e17dd2c781f16604b2a56989482db05249dd1ac92d36ec0050ea516e36c3` |
| [vidyo3](https://media.xiph.org/video/derf/webm/vidyo3_720p_60fps.webm) | `3257e93c21e91abc7b6a5b58e59d89d9fccfa14d98dd15dfb4a1dd07b7e3c70e` |
| [vidyo4](https://media.xiph.org/video/derf/webm/vidyo4_720p_60fps.webm) | `f27f1b8f5b817a98669b812376b9c08d987f5e7404fc4bab7b0ae27d60db8393` |
| [Elephants Dream teaser](https://download.blender.org/demo/movies/elephantsdream_teaser.mp4.zip) | `09fab6518f8fe8afd67e3129559ff13b9f38f31ab83925b81ae7058ac7091872` |
| [Caminandes, Gran Dillama](https://download.blender.org/demo/movies/caminandes_gran_dillama.mp4.zip) | `2e54abfb18dcb0a25d41e7b5d97fd51b226cec58d2fbcad101cf6deecea8c48b` |

## Measurement

For the conference clips seek to second 2 and for the extracted films seek to second 20. Prepare each input using the following FFmpeg invocation. Record its SHA-256 and the sum of the video packet sizes before searching. No streams are copied, so the carried-byte estimate is zero. Packet reads are offline measurements outside Basic Scan.

```bash
ffmpeg -ss "$start" -i "$src" -map 0:v:0 -an \
  -vf "fps=24,scale=1280:720:flags=bicubic,setsar=1" -frames:v 96 \
  -c:v libx264 -preset ultrafast -crf 17 -pix_fmt yuv420p \
  -g 24 -keyint_min 24 -sc_threshold 0 -threads:v 2 \
  -fflags +bitexact -flags:v +bitexact input.mp4
ffprobe -v error -select_streams v:0 -show_entries packet=size -of csv=p=0 input.mp4
```

Use the same [tool binaries](history-content-window-fixture.md#tools-and-generation) as the multi-window fixture, with the selected FFmpeg and ffprobe on the search path. Use ab-av1 0.11.7 and SVT-AV1 4.2.0-151-g5ed9ffbcb. Extract the terminal CRF from the structured search response. The FFmpeg wrapper caps its CRF option at 63, while the SVT parameter carries the selected value. This matters for the teaser at CRF 70. The selected values in order were 44.5, 48.75, 39.75, 42.75, 48.25, 70 and 48.

```bash
ab-av1 crf-search --stdout-format json --encoder libsvtav1 --preset 11 \
  --pix-format yuv420p10le --keyint 240 --scd false --svt lp=2 \
  --samples 2 --sample-duration 1s --vmaf-scale none --vmaf-fps 0 \
  --vmaf n_threads=4 --vmaf n_subsample=2 --cache false --input input.mp4 \
  --min-vmaf 90 --max-encoded-percent 1000 > search.ndjson
crf=$(jq -er 'select(.type=="crf-search-done")|.crf' search.ndjson)
wrapper_crf=$(awk -v c="$crf" 'BEGIN { print (c > 63 ? 63 : c) }')
ffmpeg -i input.mp4 -map 0:v:0 -c:v libsvtav1 -pix_fmt yuv420p10le \
  -g 240 -preset 11 -crf "$wrapper_crf" -svtav1-params "scd=0:crf=$crf:lp=2" \
  -movflags +faststart output.mp4
ffprobe -v error -select_streams v:0 -count_frames \
  -show_entries stream=codec_name,nb_read_frames -of csv=p=0 output.mp4
```

Each output decoded as AV1 with 96 frames. Sum the output video packet sizes as for the input and measure the complete file length separately. The [manifest](../../crates/crfty-engine/examples/estimation/fixtures/pilot-manifest.json) and [labels](../../crates/crfty-engine/examples/estimation/fixtures/pilot-validation.json) use the order of this isolated experiment. They are prepared measurements from direct tool runs. The database integration tests use independent synthetic observations.

## Validation result

```bash
fixtures=crates/crfty-engine/examples/estimation/fixtures
cargo run --locked -p crfty-engine --example estimation -- validation \
  "$fixtures/pilot-manifest.json" "$fixtures/pilot-validation.json"
```

The six training keys produced output-to-input video ratios from 0.00799 to 0.05841. With equal weights the P90/P10 ratio reached 7.31, exceeding the fourfold support limit. The kernel therefore abstained on the single validation work. The codec and resolution median gave 357,754 bytes. The separate post-search prediction gave 697,072 bytes. The settled file contained 613,255 video bytes and measured 614,633 bytes overall. Signed log errors were −0.5412 for the median and +0.1259 for the post-search prediction. The validation scope failed the release gates. This check supplies no evidence for changing the threshold or selecting a content feature.
