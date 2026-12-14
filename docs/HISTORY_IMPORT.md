# Import conversion history

Use the bundled converter on the machine that produced the V2 history so its local timezone is available. Close the V2 application before exporting.

```sh
python tools/export_history_v3.py /path/to/conversion_history.json
```

The converter writes `crfty_history_import.json` beside the source file. Use `-o` to choose a different output path. In CRFty, open History, choose **Import V2 History…**, and select the exchange file. Import is available while the queue is idle. An unversioned V2 history needs the V2 application's `tools/migrate_history_v2.py` before export.

## Import results

A translated observation uses the V2 record's path hash as its key. The converter exports pathless decisions, omits scans, and sorts the exported records by key. It preserves readable source paths as recorded. CRFty stores those paths only when History path recording is enabled.

CRFty rejects a malformed exchange file as a whole. A valid file is processed in record order and commits as one transaction. A new key inserts a record. An existing key with identical facts is a duplicate. An existing key with different facts is a conflict and keeps the first record. Paths are excluded from equality, so re-importing an identical record after a scrub leaves it pathless.

Translated observations appear in History and contribute to the imported cohort in Statistics. They supply no queue decisions, standing, Analysis levels, or reusable quality searches. See [ADR-025](adr/025-import-history-as-keyed-translated-observations.md).

## Exchange format

The UTF-8 JSON file can be up to 256 MiB. The root object requires an integer `import_version` of `2` and a `records` array, which may be empty. Unknown or repeated fields reject the file. Omit any optional field whose value is unknown.

```json
{
  "import_version": 2,
  "records": [
    {
      "record_key": "0123456789abcdef",
      "status": "converted",
      "output_size": 1048576
    }
  ]
}
```

All numeric fields use unsigned integers. Sizes, durations, and timestamps are 64-bit. Dimensions and CRF are 32-bit.

| Field | Accepted values | Meaning |
| --- | --- | --- |
| `record_key` | 16 lowercase hexadecimal characters, required | The V2 record's `path_hash`. |
| `status` | `analyzed`, `not_worthwhile`, or `converted`, required | The recorded outcome. |
| `path` | Nonblank string without null bytes | Source path as recorded by V2. |
| `size` | Bytes | Reported source size. |
| `video_codec` | String | Import uses the same codec names as a live probe. It recognizes `av1`, `h264`, `hevc`, `h265`, and `vp9` regardless of case and treats `h265` as `hevc`. Other identifiers may contain ASCII letters, digits, underscores, and hyphens. Import stores them in lowercase. |
| `width`, `height` | Pixels | Reported source dimensions. |
| `duration_ms` | Milliseconds | Reported source duration. |
| `bitrate_bps` | Positive bits per second | Recorded container bitrate from the V2 format probe. |
| `audio` | Ordered array of objects | One entry per reported source audio stream. |
| `search_time_ms` | Milliseconds | Recorded CRF search duration for any decided outcome. |
| `first_seen_ms` | Unix epoch milliseconds | V2 first-seen field. Some V2 writers reset it on completion. |
| `output_size` | Bytes, converted only | Reported output size. |
| `encoding_time_ms` | Milliseconds, converted only | Reported encode duration. |
| `crf_thousandths` | CRF × 1000, converted or analyzed only | Recorded CRF. |
| `vmaf_hundredths` | VMAF × 100, 0–10000, converted or analyzed only | Recorded score. |
| `target` | 0–100, converted or analyzed only | The VMAF target the result satisfied. |
| `requested_target`, `floor_target` | 0–100, not worthwhile only | The requested VMAF target and fallback floor. The floor cannot exceed the target. |
| `updated_at_ms` | Unix epoch milliseconds | The V2 record's last update, which may be later than its decision. |

Audio objects accept optional `codec` identifiers, `channels` (positive 16-bit), `sample_rate_hz` (positive 32-bit), `bitrate_bps` (positive 64-bit) and `language` (two or three lowercase ASCII letters except `und`). The converter drops titles and arbitrary tags. An empty object preserves an unidentified stream. The converter omits empty V2 lists because the V2 default cannot prove that the source had no audio.

The converter omits source size, codec, dimensions, duration, bitrate and audio together when a converted record reports AV1 or equal known source and output sizes. Either can indicate that V2 recorded output metadata during a rescan. Available source metadata remains V2-reported. An invalid codec identifier and a missing or unusable update timestamp stay absent. First-seen and update times remain independent. Neither supplies a missing value for the other. The exchange carries no modification time, effective preset or reusable analysis.
