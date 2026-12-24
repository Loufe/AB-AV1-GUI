# Public video source works

The [source roster](ugc-source-works.csv) fixes 236 candidate work IDs before measurement. It uses the [YouTube user-generated content collection](https://media.withyoutube.com/download) of silent excerpts. Each selected object is the publisher's H.264 CRF 10 rendition with a nominal 20-second window. The two resolution labels come from the publisher. Confirm the decoded dimensions, duration, cadence and stream layout on each download.

| Nominal height | Train | Validation | Holdout | Total | Object bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1080p | 122 | 34 | 33 | 189 | 19,935,353,790 |
| 2160p | 29 | 9 | 9 | 47 | 17,626,340,161 |
| Combined | 151 | 43 | 42 | 236 | 37,561,693,951 |

The [14-work pilot](ugc-size-pilot.md) is the only study that used this roster. A larger one was [planned and dropped](estimation.md#size-prediction). This metadata audit supplies zero measured inputs and zero qualifying labels. A combined cohort has only two spare holdout candidates above the [minimum of 40](estimation.md#metrics-and-acceptance). Excluding three would already rule out that cohort. Neither resolution can qualify separately. At least 30 independent held-out works must also have predictions from both methods. Each executor and tool group must meet the requirements independently.

## Reproduce the selection

The [attribution file](https://storage.googleapis.com/ugc-dataset/ATTRIBUTION?generation=1797364031712306) gives the source title, creator and [CC BY 4.0 license](https://creativecommons.org/licenses/by/4.0/) for each excerpt. Its SHA-256 is `1ecef28b617da90ec1190f1b48710fe307ba72b95a29f49de55fe7b8821e158d`. Keep the corresponding attribution, license link and description of changes with any distributed excerpt. The roster contains only identifiers and object metadata.

1. Join the 1,068 attribution IDs to the [public H.264 object listing](https://storage.googleapis.com/storage/v1/b/ugc-dataset/o?prefix=original_videos_h264%2F&maxResults=1000&fields=nextPageToken,items%28name,generation,size,md5Hash%29). Follow each `nextPageToken` as `pageToken`. Match the exact key `original_videos_h264/{id}_crf_10_ss_00_t_20.0.mp4`. The audited listing matched 1,048 IDs. The 20 unmatched IDs were all 1080p. The missing suffixes for `Lecture_1080P-` were `1b5f 1daf 238b 280a 2b11 3077 3ce0 3cf3 3dc4 412e 454c 4991 5083 50a2 51b8 547b 5d58 6089` and for `Sports_1080P-` were `78fa 7b51`. For comparison, the SHA-256 of the 1,048 matching IDs in ascending ASCII order, each followed by one LF, is `79d03cc647cdbf618f7cfa9797995cb56814c547340d205b65e479394af4b786`.
2. Keep IDs matching `^[A-Za-z]+_(1080|2160)P-[0-9a-f]{4}$`. Of the 386 matches, exclude the categories `HDR` (38), `VR` (57) and `VerticalVideo` (15). These involve different colour or viewing assumptions. The 276 remaining objects have distinct publisher checksums.
3. Extract title and creator separately from each attribution line. For each field, apply Unicode compatibility decomposition and canonical composition (`NFKC`), apply full default case folding, then keep only letters and numbers (Unicode 15.1). Both fields were nonempty after normalization. There were 261 distinct titles and 236 distinct creator labels. Every repeated title had the same normalized creator. In ascending ASCII order of ID, keep the first clip for each creator, even across categories and resolutions. This excludes 40 further clips.
4. Prefix the selected ID with `ytugc-` to form the permanent work ID. Apply the [fixed evaluator split](../../crates/crfty-engine/examples/estimation/manifest.rs) to that full case-sensitive ID. Hash the UTF-8 bytes of `crfty-estimation-v1:` followed by the work ID with BLAKE2b configured for 32 output bytes. First-byte values 0–153 train, 154–204 validate and 205–255 belong to the holdout. Preserve assignments for every segment, derivative, repeat, target and execution environment.

The CSV uses ASCII, LF line endings and a final newline. Its SHA-256 is `66f410ea9716206b209e5d5833aa698d10def47212ac72fcc5a272a970ef17d3`. Keep the frozen roster if the live catalog changes. Count missing objects explicitly. Never substitute a different generation or select a replacement based on its split.

## Use the roster

Remove the leading `ytugc-` from `work` to recover the excerpt ID. Download the exact object at `https://storage.googleapis.com/ugc-dataset/original_videos_h264/{id}_crf_10_ss_00_t_20.0.mp4?generation={generation}`. Treat the decimal generation as an opaque identifier. Check the downloaded length and the publisher's MD5, represented in lowercase hex in the CSV. Compute a separate whole-file SHA-256 on each executor before assigning matching content keys.

Creator labels can alias one another. Different uploads can reuse footage, and distinct file checksums cannot prove independence. A later comparison of titles, labels and decoded pictures across all 236 works found no shared footage. It left one doubt. `ytugc-MusicVideo_1080P-7265` and `ytugc-Vlog_2160P-0577`, both holdout, may share a creator. Excluding both leaves exactly 40 holdout works. Exclude ambiguous or overlapping works before opening outcomes. These short silent clips cannot establish full-length search behaviour, multi-window costs or copied-audio accuracy.

Use the [replay procedure](../ESTIMATION_REPLAY.md#prepare-the-manifest) to freeze actual capture order, horizons, inputs and verified cohorts. Keep the holdout closed until source independence, support, configuration and the candidate are established. A validation pilot can test the measurement pipeline without opening it.
