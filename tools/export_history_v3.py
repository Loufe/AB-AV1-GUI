#!/usr/bin/env python3
"""Export a V2 conversion history for import into CRFty.

Reads the V2 app's schema-v2 conversion_history.json and writes the keyed
exchange file described in docs/HISTORY_IMPORT.md. Run on the machine that
produced the history so naive update timestamps use the original local
timezone. An unversioned history must first be migrated with the V2 app's
tools/migrate_history_v2.py.

Usage:
    python tools/export_history_v3.py <history-json> [-o output-json]

The default output is crfty_history_import.json beside the source history.
The converter reports counts and never prints information from records.
"""

import argparse
import datetime
import json
import math
import os
import re
import sys
import tempfile

_V2_SCHEMA_VERSION = 2
IMPORT_VERSION = 2
DEFAULT_OUTPUT_NAME = "crfty_history_import.json"

_STATUSES = ("analyzed", "not_worthwhile", "converted")
_RECORD_KEY = re.compile(r"[0-9a-f]{16}")
_CODEC_NAME = re.compile(r"[A-Za-z0-9_-]+")
_MAX_U64 = 2**64 - 1
_MAX_U32 = 2**32 - 1
_MAX_VMAF_HUNDREDTHS = 10_000
_MAX_TARGET = 100
_MS_PER_SECOND = 1_000


def _safe_int(value, maximum: int = _MAX_U64) -> int | None:
    """Keep nonnegative, finite values whose rounded representation fits."""
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    if value < 0 or isinstance(value, float) and not math.isfinite(value):
        return None
    rounded = round(value)
    return rounded if rounded <= maximum else None


def _scaled_int(value, scale: int, maximum: int = _MAX_U64) -> int | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return _safe_int(value * scale, maximum)


def _timestamp_ms(value) -> int | None:
    if not isinstance(value, str):
        return None
    try:
        parsed = datetime.datetime.fromisoformat(value)
        return _scaled_int(parsed.timestamp(), _MS_PER_SECOND)
    except (ValueError, OverflowError, OSError):
        return None


def _text(value) -> str | None:
    if not isinstance(value, str) or not value.strip() or "\0" in value:
        return None
    try:
        value.encode("utf-8")
    except UnicodeEncodeError:
        return None
    return value


def _set(record: dict, field: str, value: int | str | None) -> None:
    if value is not None:
        record[field] = value


def _audio_facts(stream: dict) -> dict:
    facts = {}
    codec = _text(stream.get("codec"))
    if codec and _CODEC_NAME.fullmatch(codec):
        facts["codec"] = codec.lower()
    language = _text(stream.get("language"))
    if language and re.fullmatch("[a-zA-Z]{2,3}", language) and language.lower() != "und":
        facts["language"] = language.lower()
    _set(facts, "channels", _safe_int(stream.get("channels"), 65535) or None)
    _set(facts, "sample_rate_hz", _safe_int(stream.get("sample_rate"), _MAX_U32) or None)
    _set(facts, "bitrate_bps", _scaled_int(stream.get("bitrate_kbps"), 1000) or None)
    return facts


def _record_facts(source: dict, key: str, status: str) -> dict:
    record = {"record_key": key, "status": status}
    _set(record, "path", _text(source.get("original_path")))
    _set(record, "updated_at_ms", _timestamp_ms(source.get("last_updated")))

    _set(record, "first_seen_ms", _timestamp_ms(source.get("first_seen")))
    _set(record, "search_time_ms", _scaled_int(source.get("crf_search_time_sec"), _MS_PER_SECOND))

    size = _safe_int(source.get("file_size_bytes"))
    codec = _text(source.get("video_codec"))
    output_size = _safe_int(source.get("output_size_bytes")) if status == "converted" else None

    # V2 can update the source fields from the output during a rescan.
    output_metadata = status == "converted" and (
        (codec is not None and codec.lower() == "av1")
        or (size is not None and size == output_size)
    )
    if not output_metadata:
        _set(record, "size", size)
        _set(record, "bitrate_bps", _scaled_int(source.get("bitrate_kbps"), 1000) or None)
        audio = source.get("audio_streams")
        if isinstance(audio, list) and audio and all(isinstance(stream, dict) for stream in audio):
            record["audio"] = [_audio_facts(stream) for stream in audio]
        if codec is not None and _CODEC_NAME.fullmatch(codec):
            record["video_codec"] = codec
        _set(record, "width", _safe_int(source.get("width"), _MAX_U32))
        _set(record, "height", _safe_int(source.get("height"), _MAX_U32))
        _set(record, "duration_ms", _scaled_int(source.get("duration_sec"), _MS_PER_SECOND))

    if status == "not_worthwhile":
        requested = _safe_int(source.get("vmaf_target_attempted"), _MAX_TARGET)
        floor = _safe_int(source.get("min_vmaf_attempted"), _MAX_TARGET)
        if requested is None or floor is None or floor <= requested:
            _set(record, "requested_target", requested)
            _set(record, "floor_target", floor)
        return record

    crf = source.get("best_crf")
    vmaf = source.get("best_vmaf_achieved")
    target = source.get("vmaf_target_when_analyzed")
    if status == "converted":
        _set(record, "output_size", output_size)
        _set(record, "encoding_time_ms", _scaled_int(source.get("encoding_time_sec"), _MS_PER_SECOND))
        if source.get("final_crf") is not None:
            crf = source["final_crf"]
        if source.get("final_vmaf") is not None:
            vmaf = source["final_vmaf"]
        if source.get("vmaf_target_used") is not None:
            target = source["vmaf_target_used"]

    _set(record, "crf_thousandths", _scaled_int(crf, 1000, _MAX_U32))
    _set(record, "vmaf_hundredths", _scaled_int(vmaf, 100, _MAX_VMAF_HUNDREDTHS))
    _set(record, "target", _safe_int(target, _MAX_TARGET))
    return record


def export_records(records: list[dict]) -> tuple[list[dict], dict[str, int]]:
    """Translate decided records, preserving their V2 keys and sparse facts."""
    stats = {
        "total_in": len(records),
        "dropped_scanned": 0,
        "dropped_unknown_status": 0,
        "pathless": 0,
        "missing_updated_at": 0,
        "total_out": 0,
    }
    exported: list[dict] = []
    for index, source in enumerate(records, start=1):
        if not isinstance(source, dict):
            raise ValueError(f"Source record {index} is not an object.")
        status = source.get("status")
        if status == "scanned":
            stats["dropped_scanned"] += 1
            continue
        if status not in _STATUSES:
            stats["dropped_unknown_status"] += 1
            continue
        key = source.get("path_hash")
        if not isinstance(key, str) or not _RECORD_KEY.fullmatch(key):
            raise ValueError(f"Source record {index} lacks a valid V2 path hash.")
        record = _record_facts(source, key, status)
        if "path" not in record:
            stats["pathless"] += 1
        if "updated_at_ms" not in record:
            stats["missing_updated_at"] += 1
        exported.append(record)

    exported.sort(key=lambda record: record["record_key"])
    stats["total_out"] = len(exported)
    return exported, stats


def _write_export(output_path: str, payload: dict) -> None:
    directory = os.path.dirname(os.path.abspath(output_path))
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="w", encoding="utf-8", dir=directory, delete=False) as output:
            temporary = output.name
            json.dump(payload, output, ensure_ascii=False, separators=(",", ":"))
        os.replace(temporary, output_path)
        temporary = None
    finally:
        if temporary is not None:
            os.unlink(temporary)


def main() -> int:
    parser = argparse.ArgumentParser(description="Export a V2 conversion history for import into CRFty.")
    parser.add_argument("path", help="The V2 app's conversion_history.json to export")
    parser.add_argument(
        "-o",
        "--output",
        help=f"Where to write the import file (default: {DEFAULT_OUTPUT_NAME} beside the history file)",
    )
    args = parser.parse_args()
    try:
        with open(args.path, encoding="utf-8") as history:
            data = json.load(history)
    except (OSError, ValueError):
        print("Could not read the V2 history file.", file=sys.stderr)
        return 1

    if isinstance(data, list):
        print("Legacy unversioned history. Run the V2 app's tools/migrate_history_v2.py first.", file=sys.stderr)
        return 1
    version = data.get("schema_version") if isinstance(data, dict) else None
    if type(version) is not int or version != _V2_SCHEMA_VERSION:
        print("Expected a V2 history file with schema version 2.", file=sys.stderr)
        return 1
    records = data.get("records")
    if not isinstance(records, list):
        print("Expected a list of V2 history records.", file=sys.stderr)
        return 1

    try:
        exported, stats = export_records(records)
    except ValueError as error:
        print(error, file=sys.stderr)
        return 1
    output_path = args.output or os.path.join(os.path.dirname(os.path.abspath(args.path)), DEFAULT_OUTPUT_NAME)
    try:
        try:
            same_file = os.path.samefile(args.path, output_path)
        except FileNotFoundError:
            same_file = False
        if same_file:
            print("Choose a different output file to preserve the V2 history.", file=sys.stderr)
            return 1
        _write_export(output_path, {"import_version": IMPORT_VERSION, "records": exported})
    except OSError:
        print("Could not write the CRFty import file.", file=sys.stderr)
        return 1

    print(f"Exported {stats['total_out']} of {stats['total_in']} records.")
    for key in ("dropped_scanned", "dropped_unknown_status", "pathless", "missing_updated_at"):
        if stats[key]:
            print(f"  {key}: {stats[key]}")
    print("In CRFty, open History and choose Import V2 History.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
