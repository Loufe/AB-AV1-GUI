use std::{env, error::Error, fs, path::Path, process::Command};

use crfty_core::{
    DecodeMode, OutputDelta, OutputState, OutputTransaction, Replacement, RunId, SourceAssessment,
};

use super::*;
use crate::{
    ab_av1::{AbAv1Runtime, EncodeRequest, JobTerminal},
    job::CancellationSource,
    libraries::Libraries,
    output::{MediaArtifactInspector, OutputError, OutputManager},
    tools::MediaTools,
};

#[test]
fn packet_spans_follow_presentation_time_and_ignore_unmapped_streams() -> Result<(), Box<dyn Error>>
{
    let mut scan = PacketScan::new(&[1, 3]);
    scan.push(b"packet|stream_index=1|pts_time=2.000000|dts_time=0.000000|duration_time=0.250000|flags=K__\r")?;
    scan.push(b"\npacket|stream_index=1|pts_time=1.000000|duration_time=0.250000\n")?;
    scan.push(b"packet|stream_index=2|pts_time=900.000000|duration_time=N/A\n")?;
    scan.push(b"packet|stream_index=3|pts_time=N/A|dts_time=4.000000|duration_time=0.500000|\n")?;
    let spans = scan.finish(&[1, 3])?;
    assert_eq!(
        spans.first().and_then(|span| span.timing),
        Some((1.0, 2.25))
    );
    assert_eq!(spans.get(1).and_then(|span| span.timing), Some((4.0, 4.5)));

    let mut cut = PacketScan::new(&[1]);
    cut.push(b"packet|stream_index=1|pts_time=0.000000|duration_time=0.250000\n")?;
    assert!(
        spans
            .first()
            .zip(cut.finish(&[1])?.first())
            .is_some_and(|(expected, observed)| !expected.matches(*observed))
    );
    assert!(cut.push(b"packet|stream_index=1|flags=__C\n").is_err());
    Ok(())
}

#[test]
fn packet_scan_rejects_an_incomplete_or_oversized_record() -> Result<(), Box<dyn Error>> {
    let mut scan = PacketScan::new(&[0]);
    scan.push(b"packet|stream_index=0")?;
    assert!(scan.finish(&[0]).is_err());
    assert!(scan.push(&[b'x'; PACKET_LINE_BYTES]).is_err());
    Ok(())
}

#[test]
#[ignore = "requires CRFTY_AB_AV1, CRFTY_FFMPEG with libsvtav1 and CRFTY_FFPROBE"]
fn replacement_verification_preserves_originals_for_incomplete_media() -> Result<(), Box<dyn Error>>
{
    let tools = real_tools()?;
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("source.mkv");
    let full = directory.path().join("full.mkv");
    let short = directory.path().join("short.mkv");
    let no_subtitle = directory.path().join("no-subtitle.mkv");
    let subtitle = directory.path().join("subtitle.srt");
    let attachment = directory.path().join("attachment.txt");
    fs::write(&subtitle, b"1\n00:00:00,500 --> 00:00:01,500\nSubtitle\n")?;
    fs::write(&attachment, b"Attachment contents\n")?;
    ffmpeg(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=256x144:rate=24:duration=3",
            "-f",
            "lavfi",
            "-i",
            "sine=sample_rate=48000:duration=3",
            "-i",
        ],
    )
    .arg(&subtitle)
    .args([
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "2:s",
        "-map",
        "0:v",
        "-c:v",
        "ffv1",
        "-c:a",
        "pcm_s16le",
        "-c:s",
        "copy",
        "-attach",
    ])
    .arg(&attachment)
    .args(["-metadata:s:t", "mimetype=text/plain"])
    .arg(&source)
    .status()
    .and_then(success)?;
    encode(&tools, &source, &full)?;
    for (output, options) in [(&short, ["-t", "1.5"]), (&no_subtitle, ["-map", "-0:s"])] {
        ffmpeg(&tools, &["-i"])
            .arg(&full)
            .args(["-map", "0", "-c", "copy"])
            .args(options)
            .arg(output)
            .status()
            .and_then(success)?;
    }

    let original = fs::read(&source)?;
    let complete = fs::read(&full)?;
    let truncated = complete
        .get(..complete.len() * 3 / 4)
        .ok_or("missing truncated bytes")?;
    let cancellation = CancellationSource::new().token();
    let inspector = MediaInspector::new(tools.ffprobe.clone());
    let manager = OutputManager::for_media(
        Some(tools.ffprobe),
        cancellation.clone(),
        Libraries::default(),
    );
    let final_path = directory.path().join("retirement.mkv");
    let short = fs::read(short)?;
    let no_subtitle = fs::read(no_subtitle)?;
    for (replacement, destination) in [
        (Replacement::ReplaceInPlace, &source),
        (Replacement::RetireOriginal, &final_path),
    ] {
        let mut transaction = manager.plan(RunId(1), &source, destination, replacement, false)?;
        let expected = manager.expect_av1(
            &source,
            &transaction.input_identity,
            Av1Verification::Packets,
            &cancellation,
        )?;
        let headers = inspector.expect_av1(
            &source,
            &transaction.input_identity,
            Av1Verification::Headers,
            &cancellation,
        )?;
        let received = stage_candidate(&manager, &mut transaction, truncated)?;
        assert!(
            inspector
                .verify_av1_conversion(&transaction.staging, 1, &headers, &cancellation)
                .is_ok()
        );
        assert!(
            manager
                .verify_received(&transaction, &received, &expected)
                .is_err()
        );
        settle(&manager, &mut transaction)?;
        assert_eq!(transaction.state, OutputState::Abandoned);

        for (bytes, duration_mismatch) in [(&short, true), (&no_subtitle, false)] {
            transaction = manager.plan(RunId(1), &source, destination, replacement, false)?;
            let received = stage_candidate(&manager, &mut transaction, bytes)?;
            let result = manager.verify_received(&transaction, &received, &expected);
            assert!(match result {
                Err(OutputError::Failure {
                    source: MediaError::OutputDurationMismatch { .. },
                    ..
                }) => duration_mismatch,
                Err(OutputError::Failure {
                    source: MediaError::OutputStreamMismatch { .. },
                    ..
                }) => !duration_mismatch,
                _ => false,
            });
            settle(&manager, &mut transaction)?;
            assert_eq!(transaction.state, OutputState::Abandoned);
            assert_eq!(fs::read(&source)?, original);
            assert!(!final_path.exists());
        }

        transaction = manager.plan(RunId(1), &source, destination, replacement, false)?;
        let received = stage_candidate(&manager, &mut transaction, &complete)?;
        assert!(
            manager
                .verify_received(&transaction, &received, &headers)
                .is_err()
        );
        let staging_identity = manager.verify_received(&transaction, &received, &expected)?;
        transaction.fold_delta(&OutputDelta::OutputReady {
            run_id: transaction.run_id,
            staging_identity,
            assessment: SourceAssessment::Matched,
        });
        settle(&manager, &mut transaction)?;
        assert!(matches!(
            (replacement, transaction.state),
            (Replacement::ReplaceInPlace, OutputState::Committed { .. })
                | (Replacement::RetireOriginal, OutputState::Retired { .. })
        ));
        assert_eq!(fs::read(destination)?, complete);
        if replacement == Replacement::RetireOriginal {
            assert!(!source.exists());
        }
        fs::write(&source, &original)?;
    }
    Ok(())
}

fn stage_candidate(
    manager: &OutputManager<MediaArtifactInspector>,
    transaction: &mut OutputTransaction,
    bytes: &[u8],
) -> Result<DestructiveIdentity, Box<dyn Error>> {
    let initial = manager.create_staging(transaction)?;
    transaction.fold_delta(&OutputDelta::StagingCreated {
        run_id: transaction.run_id,
        initial,
    });
    let mut stage = manager.open_upload_stage(transaction)?;
    stage.write_chunk(bytes)?;
    Ok(stage.finish(bytes.len() as u64)?)
}

fn settle(
    manager: &OutputManager<MediaArtifactInspector>,
    transaction: &mut OutputTransaction,
) -> Result<(), Box<dyn Error>> {
    while !transaction.is_settled() {
        let next = manager
            .recover_once(transaction)?
            .ok_or("missing output transition")?;
        transaction.fold_delta(&next);
    }
    Ok(())
}

#[test]
#[ignore = "requires CRFTY_AB_AV1, CRFTY_FFMPEG with libsvtav1 and CRFTY_FFPROBE"]
fn a_real_timecode_data_stream_is_excluded_from_the_av1_mapping() -> Result<(), Box<dyn Error>> {
    let tools = real_tools()?;
    let directory = tempfile::tempdir()?;
    let source = directory.path().join("timecode.mp4");
    let target = directory.path().join("timecode.mkv");
    ffmpeg(
        &tools,
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=256x144:rate=24:duration=2",
            "-c:v",
            "mpeg4",
            "-timecode",
            "01:00:00:00",
        ],
    )
    .arg(&source)
    .status()
    .and_then(success)?;
    encode(&tools, &source, &target)?;

    let cancellation = CancellationSource::new().token();
    let inspector = MediaInspector::new(tools.ffprobe);
    let identity = destructive_identity(&source)?;
    let header = inspector.probe(&source, identity.size, &cancellation)?;
    assert!(
        header
            .streams
            .iter()
            .any(|stream| stream.codec_type == "data")
    );
    let expected =
        inspector.expect_av1(&source, &identity, Av1Verification::Packets, &cancellation)?;
    assert_eq!(expected.streams.len(), 1);
    fs::remove_file(source)?;
    inspector.verify_av1_conversion(&target, 1, &expected, &cancellation)?;
    Ok(())
}

fn real_tools() -> Result<MediaTools, Box<dyn Error>> {
    Ok(MediaTools {
        ab_av1: env::var_os("CRFTY_AB_AV1")
            .ok_or("CRFTY_AB_AV1 is required")?
            .into(),
        ffmpeg: env::var_os("CRFTY_FFMPEG")
            .ok_or("CRFTY_FFMPEG is required")?
            .into(),
        ffprobe: env::var_os("CRFTY_FFPROBE")
            .ok_or("CRFTY_FFPROBE is required")?
            .into(),
    })
}

fn ffmpeg(tools: &MediaTools, args: &[&str]) -> Command {
    let mut command = Command::new(&tools.ffmpeg);
    command.args(["-v", "error", "-nostdin"]).args(args);
    command
}

fn success(status: std::process::ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "unable to generate media fixture: {status}"
        )))
    }
}

fn encode(tools: &MediaTools, source: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    let runtime = AbAv1Runtime::start()?;
    let report = runtime
        .start_encode(
            tools.clone(),
            EncodeRequest {
                input: source.to_owned(),
                output: target.to_owned(),
                crf: 35.0,
                preset: 12,
                decode_mode: DecodeMode::Software,
            },
        )?
        .wait()?;
    runtime.shutdown()?;
    assert_eq!(report.terminal, JobTerminal::Completed(()));
    Ok(())
}
