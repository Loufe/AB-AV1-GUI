#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]
use support::scenario::{self, MediaScenario, Render};

pub mod support;

use std::{fs, path::Path, thread, time::Duration};

use crfty_engine::{
    ab_av1::JobTerminal,
    remux::{RemuxRequest, start},
};

const EXPECTED_MAX_STDERR_TAIL_BYTES: usize = 16 * 1024;

#[test]
fn native_remux_process_contract() -> support::TestResult {
    support::bounded(Duration::from_secs(15), || {
        exercise_remux_contract().map_err(|error| error.to_string())
    })??;
    Ok(())
}

fn exercise_remux_contract() -> support::TestResult {
    let fixture_dir = support::temp_dir("remux-contract")?;
    let directory = fixture_dir.path();
    let ffmpeg = support::install_contract_tool(directory, "ffmpeg")?;
    let input = directory.join("input.mp4");
    fs::write(&input, vec![1_u8; 8192])?;

    let output = directory.join("output.part");
    let report = start(request(&ffmpeg, &input, &output))?.wait()?;
    assert!(matches!(report.terminal, JobTerminal::Completed(())));
    assert_eq!(
        report
            .final_telemetry
            .map(|telemetry| telemetry.position_ms),
        Some(2_000)
    );
    assert!(output.exists());

    let incompatible = directory.join("noisy-incompatible.mp4");
    fs::write(&incompatible, vec![2_u8; 8192])?;
    scenario::set(
        &incompatible,
        &MediaScenario {
            remux: Render::RejectNoisy,
            ..MediaScenario::default()
        },
    )?;
    let failed = start(request(
        &ffmpeg,
        &incompatible,
        &directory.join("failed.part"),
    ))?
    .wait()?;
    match failed.terminal {
        JobTerminal::Failed(failure) => {
            assert!(failure.diagnostic.as_str().contains("incompatible stream"));
            assert!(failure.diagnostic.as_str().len() <= EXPECTED_MAX_STDERR_TAIL_BYTES);
        }
        terminal => panic!("expected remux failure, got {terminal:?}"),
    }

    let cancelled = directory.join("cancel-descendant.part");
    scenario::set(
        &cancelled,
        &MediaScenario {
            remux: Render::HangWithDescendant,
            ..MediaScenario::default()
        },
    )?;
    let heartbeat = cancelled.with_extension("heartbeat");
    let job = start(request(&ffmpeg, &input, &cancelled))?;
    support::wait::file(&heartbeat, Duration::from_secs(5))?;
    job.cancel();
    let cancelled_report = job.wait()?;
    assert_eq!(cancelled_report.terminal, JobTerminal::Cancelled);
    let heartbeat_value = fs::read(&heartbeat)?;
    thread::sleep(Duration::from_millis(200));
    assert_eq!(fs::read(&heartbeat)?, heartbeat_value);
    Ok(())
}

fn request(ffmpeg: &Path, input: &Path, output: &Path) -> RemuxRequest {
    RemuxRequest {
        ffmpeg: ffmpeg.to_owned(),
        input: input.to_owned(),
        output: output.to_owned(),
    }
}
