"""Tests for the V2 History exchange converter."""

import datetime
import json
import os
import subprocess
import sys
from pathlib import Path

import pytest

from export_history_v3 import export_records

_KEY = "0123456789abcdef"
_CONVERTER = Path(__file__).with_name("export_history_v3.py")


def make_record(*, status="analyzed", **overrides):
    record = {
        "path_hash": _KEY,
        "original_path": "/synthetic/movie.mkv",
        "status": status,
        "file_size_bytes": 1000,
        "file_mtime": 1000.0,
    }
    record.update(overrides)
    return record


def export_one(**record):
    exported, _ = export_records([make_record(**record)])
    assert len(exported) == 1
    return exported[0]


def test_converted_record_prefers_final_values_and_preserves_supported_source_facts():
    updated = "2024-01-02 03:04:05"
    record = export_one(
        status="converted",
        output_size_bytes=400,
        encoding_time_sec=88.25,
        best_crf=28.0,
        best_vmaf_achieved=94.0,
        vmaf_target_when_analyzed=94,
        final_crf=30.5,
        final_vmaf=95.55,
        vmaf_target_used=95,
        video_codec="h264",
        width=1920,
        height=1080,
        duration_sec=61.5,
        last_updated=updated,
    )

    assert record == {
        "record_key": _KEY,
        "path": "/synthetic/movie.mkv",
        "status": "converted",
        "size": 1000,
        "video_codec": "h264",
        "width": 1920,
        "height": 1080,
        "duration_ms": 61500,
        "output_size": 400,
        "encoding_time_ms": 88250,
        "crf_thousandths": 30500,
        "vmaf_hundredths": 9555,
        "target": 95,
        "updated_at_ms": round(datetime.datetime.fromisoformat(updated).timestamp() * 1000),
    }


@pytest.mark.parametrize("status", ["converted", "analyzed"])
def test_quality_uses_search_values_when_final_values_are_absent(status):
    record = export_one(
        status=status,
        best_crf=28.0,
        best_vmaf_achieved=94.2,
        vmaf_target_when_analyzed=94,
        final_crf=99 if status == "analyzed" else None,
        output_size_bytes=123,
    )

    assert record["crf_thousandths"] == 28000
    assert record["vmaf_hundredths"] == 9420
    assert record["target"] == 94
    assert ("output_size" in record) == (status == "converted")


@pytest.mark.parametrize(("codec", "output_size"), [("AV1", 400), ("h264", 1000), ("av1", None)])
def test_converted_records_omit_source_metadata_if_it_could_describe_the_output(codec, output_size):
    record = export_one(
        status="converted",
        output_size_bytes=output_size,
        video_codec=codec,
        width=1920,
        height=1080,
        duration_sec=61.5,
        encoding_time_sec=1.5,
    )

    assert not {"size", "video_codec", "width", "height", "duration_ms"}.intersection(record)
    assert record.get("output_size") == output_size
    assert record["encoding_time_ms"] == 1500


def test_analyzed_av1_keeps_source_metadata():
    record = export_one(video_codec="av1", width=1920, height=1080, duration_sec=61.5)
    assert record["size"] == 1000
    assert record["video_codec"] == "av1"
    assert record["width"] == 1920
    assert record["height"] == 1080
    assert record["duration_ms"] == 61500


def test_export_omits_non_identifier_codec_values():
    assert export_one(video_codec="mpeg2video")["video_codec"] == "mpeg2video"
    assert "video_codec" not in export_one(video_codec="/synthetic/movie.mkv")


def test_not_worthwhile_uses_only_consistent_fallback_targets():
    record = export_one(
        status="not_worthwhile",
        vmaf_target_attempted=95,
        min_vmaf_attempted=90,
        best_crf=25,
        output_size_bytes=400,
    )

    assert record["requested_target"] == 95
    assert record["floor_target"] == 90
    assert "crf_thousandths" not in record
    assert "output_size" not in record

    reversed_targets = export_one(status="not_worthwhile", vmaf_target_attempted=90, min_vmaf_attempted=95)
    assert "requested_target" not in reversed_targets
    assert "floor_target" not in reversed_targets


def test_pathless_decisions_are_retained_and_scans_are_dropped():
    exported, stats = export_records([
        make_record(original_path=None),
        make_record(status="scanned"),
        make_record(status="mystery"),
    ])

    assert exported == [{"record_key": _KEY, "status": "analyzed", "size": 1000}]
    assert stats["pathless"] == 1
    assert stats["dropped_scanned"] == 1
    assert stats["dropped_unknown_status"] == 1
    assert stats["total_out"] == 1


def test_absent_or_invalid_updates_never_fall_back_to_first_seen():
    exported, stats = export_records([
        make_record(last_updated="not a timestamp", first_seen="2023-06-01 12:00:00", original_path="/synthetic/\udcff"),
        make_record(last_updated=None),
    ])

    assert all("updated_at_ms" not in record for record in exported)
    assert "path" not in exported[0]
    assert stats["missing_updated_at"] == 2


def test_numeric_conversion_keeps_full_width_facts_and_omits_out_of_range_values():
    record = export_one(
        file_size_bytes=2**64 - 1,
        duration_sec=1e308,
        width=2**32,
        height=-0.1,
        best_crf=1e308,
        best_vmaf_achieved=float("nan"),
        vmaf_target_when_analyzed=101,
    )

    assert record["size"] == 2**64 - 1
    assert not {"duration_ms", "width", "height", "crf_thousandths", "vmaf_hundredths", "target"}.intersection(record)
    assert "size" not in export_one(file_size_bytes=2**64)


def test_keys_determine_order_and_are_unchanged_by_a_new_path_or_facts():
    records = [
        make_record(path_hash="ffffffffffffffff", original_path="B:\\alpha.mkv"),
        make_record(path_hash="0000000000000000", original_path="B:\\zebra.mkv"),
    ]
    exported, _ = export_records(records)
    assert [record["record_key"] for record in exported] == ["0000000000000000", "ffffffffffffffff"]
    assert [record["path"] for record in exported] == ["B:\\zebra.mkv", "B:\\alpha.mkv"]

    updated, _ = export_records([dict(records[0], original_path=None, file_size_bytes=1500)])
    assert updated[0]["record_key"] == exported[1]["record_key"]
    assert updated[0]["size"] != exported[1]["size"]


@pytest.mark.parametrize("key", [None, "0123456789ABCDEF", "/synthetic/readable-path.mkv", "a"])
def test_invalid_keys_refuse_export(key):
    with pytest.raises(ValueError, match=r"^Source record 2 lacks a valid V2 path hash\.$"):
        export_records([make_record(), make_record(path_hash=key)])


def test_cli_prints_counts_and_leaves_existing_output_after_invalid_input(tmp_path):
    source = tmp_path / "v2.json"
    output = tmp_path / "crfty_history_import.json"
    source.write_text(json.dumps({"schema_version": 2, "records": [make_record()]}), encoding="utf-8")
    args = [sys.executable, str(_CONVERTER), str(source)]
    accepted = subprocess.run(args, capture_output=True, text=True, check=True)
    assert "Exported 1 of 1 records." in accepted.stdout
    assert "open History and choose Import V2 History" in accepted.stdout
    assert "/synthetic/movie.mkv" not in accepted.stdout
    previous = output.read_bytes()
    assert json.loads(previous)["import_version"] == 2

    source.write_text(
        json.dumps({"schema_version": 2, "records": [make_record(path_hash="/synthetic/invalid.mkv")]}),
        encoding="utf-8",
    )
    rejected = subprocess.run(args, capture_output=True, text=True, check=False)
    assert rejected.returncode == 1
    assert "Source record 1 lacks a valid V2 path hash." in rejected.stderr
    assert "/synthetic/invalid.mkv" not in rejected.stderr
    assert output.read_bytes() == previous


def test_cli_refuses_to_overwrite_the_source_or_a_hard_link_to_it(tmp_path):
    source = tmp_path / "v2.json"
    alias = tmp_path / "same-file.json"
    original = json.dumps({"schema_version": 2, "records": [make_record()]})
    source.write_text(original, encoding="utf-8")
    os.link(source, alias)

    for output in (source, alias):
        rejected = subprocess.run(
            [sys.executable, str(_CONVERTER), str(source), "-o", str(output)],
            capture_output=True,
            text=True,
            check=False,
        )
        assert rejected.returncode == 1
        assert "Choose a different output file to preserve the V2 history." in rejected.stderr
        assert source.read_text(encoding="utf-8") == original
        assert output.read_text(encoding="utf-8") == original


@pytest.mark.parametrize("status", ["analyzed", "not_worthwhile", "converted"])
def test_enriched_facts_are_sparse_ordered_and_independent_of_path_and_update(status):
    record = export_one(
        status=status,
        original_path=None,
        first_seen="1970-01-02T00:00:00+00:00",
        crf_search_time_sec=10.125,
        bitrate_kbps=512.75,
        audio_streams=[
            {"codec": "AAC", "channels": 2, "sample_rate": 48000, "language": "ENG",
             "bitrate_kbps": 128.5, "title": "private"},
            {"codec": "synthetic/file", "language": "private", "bitrate_kbps": -1},
        ],
    )
    assert record["first_seen_ms"] == 86400000
    assert "updated_at_ms" not in record
    assert record["search_time_ms"] == 10125
    assert record["bitrate_bps"] == 512750
    assert record["audio"] == [
        {"codec": "aac", "channels": 2, "sample_rate_hz": 48000, "language": "eng", "bitrate_bps": 128500},
        {},
    ]


def test_rescanned_output_cannot_supply_source_streams_or_bitrate():
    record = export_one(status="converted", video_codec="av1", audio_streams=[{"codec": "aac"}],
                        bitrate_kbps=345, crf_search_time_sec=12)
    assert "audio" not in record and "bitrate_bps" not in record
    assert record["search_time_ms"] == 12000
    assert "audio" not in export_one(audio_streams=[])
