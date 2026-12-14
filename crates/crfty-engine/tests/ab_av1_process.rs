#![forbid(unsafe_code)]
#![cfg(feature = "contract-test-fixture")]

pub mod support;

use std::{fs, process::Command};

#[test]
fn native_runtime_process_contract() -> support::TestResult {
    let fixture = support::contract_fixture();
    let fixture_dir = support::temp_dir("ab-av1-contract")?;
    let directory = fixture_dir.path();
    let tools = directory.join("tools");
    fs::create_dir_all(&tools)?;
    let input = directory.join("input.mkv");
    fs::write(&input, vec![1_u8; 8192])?;

    let ffmpeg = support::install_contract_tool(&tools, "ffmpeg")?;
    let ffprobe = support::install_contract_tool(&tools, "ffprobe")?;
    let status = Command::new(fixture)
        .arg("run")
        .arg(&input)
        .arg(directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .env("LOCALAPPDATA", directory.join("cache"))
        .status()?;

    assert!(status.success(), "contract fixture failed: {status}");
    assert!(directory.join("first.mkv").exists());
    assert!(directory.join("second.mkv").exists());
    assert!(directory.join("after-fault.mkv").exists());
    assert!(!directory.join("cancel-descendant.mkv").exists());
    assert!(!directory.join("panic.mkv").exists());
    Ok(())
}

#[test]
fn job_coordinator_process_contract() -> support::TestResult {
    let fixture = support::contract_fixture();
    let fixture_dir = support::temp_dir("coordinator-contract")?;
    let directory = fixture_dir.path();
    let tools = directory.join("tools");
    fs::create_dir_all(&tools)?;
    let input = directory.join("input.mkv");
    fs::write(&input, vec![1_u8; 8192])?;
    let ffmpeg = support::install_contract_tool(&tools, "ffmpeg")?;
    let ffprobe = support::install_contract_tool(&tools, "ffprobe")?;
    let status = Command::new(fixture)
        .arg("coordinate")
        .arg(&input)
        .arg(directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .env("LOCALAPPDATA", directory.join("cache"))
        .status()?;
    assert!(status.success(), "coordinator contract failed: {status}");
    assert!(directory.join("input_coordinated.mkv").exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn workspace_cleanup_failure_ends_the_quality_ladder() -> support::TestResult {
    use std::os::unix::fs::PermissionsExt;
    let fixture = support::contract_fixture();
    let fixture_dir = support::temp_dir("cleanup-ladder-contract")?;
    let directory = fixture_dir.path();
    let tools = directory.join("tools");
    fs::create_dir_all(&tools)?;
    let ffmpeg = support::install_contract_tool(&tools, "ffmpeg")?;
    let ffprobe = support::install_contract_tool(&tools, "ffprobe")?;
    let status = Command::new(fixture)
        .arg("cleanup-ladder")
        .arg(directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .status()?;
    let locked =
        std::path::PathBuf::from(fs::read_to_string(directory.join("cleanup-ladder.locked"))?);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))?;
    let workspace = locked.parent().ok_or("locked residue has a workspace")?;
    fs::remove_dir_all(workspace)?;
    assert!(status.success(), "cleanup ladder contract failed: {status}");
    Ok(())
}

#[test]
fn hardware_decode_ladders_retry_with_software() -> support::TestResult {
    let fixture = support::contract_fixture();
    let fixture_dir = support::temp_dir("ladder-contract")?;
    let directory = fixture_dir.path();
    let tools = directory.join("tools");
    fs::create_dir_all(&tools)?;
    let input = directory.join("input.mkv");
    fs::write(&input, vec![1_u8; 8192])?;
    let ffmpeg = support::install_contract_tool(&tools, "ffmpeg")?;
    let ffprobe = support::install_contract_tool(&tools, "ffprobe")?;
    let status = Command::new(fixture)
        .arg("ladder")
        .arg(&input)
        .arg(directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .env("LOCALAPPDATA", directory.join("cache"))
        .status()?;
    assert!(status.success(), "ladder contract failed: {status}");
    assert!(directory.join("search-ladder_sw.mkv").exists());
    assert!(directory.join("encode-ladder_hw.mkv").exists());
    Ok(())
}

#[test]
fn source_continuity_is_enforced_across_search_encode_and_restart()
-> Result<(), Box<dyn std::error::Error>> {
    run_media_contract("source-continuity")
}

#[test]
fn overwrite_cannot_replace_a_queued_input() -> Result<(), Box<dyn std::error::Error>> {
    run_media_contract("protect-input")
}

fn run_media_contract(case: &str) -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let fixture = support::contract_fixture();
    let tools = directory.path().join("tools");
    fs::create_dir(&tools)?;
    let ffmpeg = support::install_contract_tool(&tools, "ffmpeg")?;
    let ffprobe = support::install_contract_tool(&tools, "ffprobe")?;
    let status = Command::new(fixture)
        .arg(case)
        .arg(directory.path())
        .arg(ffmpeg)
        .arg(ffprobe)
        .env("XDG_CACHE_HOME", directory.path().join("cache"))
        .env("LOCALAPPDATA", directory.path().join("cache"))
        .status()?;
    assert!(status.success(), "{case} fixture failed: {status}");
    Ok(())
}

#[test]
fn worker_cancellation_waits_for_a_live_search_tree_and_blocks_encode()
-> Result<(), Box<dyn std::error::Error>> {
    run_media_contract("worker-attempt")
}
