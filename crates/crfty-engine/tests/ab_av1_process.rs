#![forbid(unsafe_code)]

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn native_runtime_process_contract() {
    let fixture = PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture"));
    let directory = env::temp_dir().join(format!(
        "crfty-ab-av1-contract-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let tools = directory.join("tools");
    fs::create_dir_all(&tools).expect("create contract directories");
    let input = directory.join("input.mkv");
    fs::write(&input, vec![1_u8; 8192]).expect("create input fixture");

    let ffmpeg = copy_tool(&fixture, &tools, "ffmpeg");
    let ffprobe = copy_tool(&fixture, &tools, "ffprobe");
    let status = Command::new(&fixture)
        .arg("run")
        .arg(&input)
        .arg(&directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .env("LOCALAPPDATA", directory.join("cache"))
        .status()
        .expect("run process contract fixture");

    assert!(status.success(), "contract fixture failed: {status}");
    assert!(directory.join("first.mkv").exists());
    assert!(directory.join("second.mkv").exists());
    assert!(directory.join("after-fault.mkv").exists());
    assert!(!directory.join("cancel-descendant.mkv").exists());
    assert!(!directory.join("panic.mkv").exists());
    fs::remove_dir_all(&directory).expect("remove contract directory");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn job_coordinator_process_contract() {
    let fixture = PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture"));
    let directory = env::temp_dir().join(format!(
        "crfty-coordinator-contract-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let tools = directory.join("tools");
    fs::create_dir_all(&tools).expect("create contract directories");
    let input = directory.join("input.mkv");
    fs::write(&input, vec![1_u8; 8192]).expect("create input fixture");
    let ffmpeg = copy_tool(&fixture, &tools, "ffmpeg");
    let ffprobe = copy_tool(&fixture, &tools, "ffprobe");
    let status = Command::new(&fixture)
        .arg("coordinate")
        .arg(&input)
        .arg(&directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .env("LOCALAPPDATA", directory.join("cache"))
        .status()
        .expect("run coordinator contract fixture");
    assert!(status.success(), "coordinator contract failed: {status}");
    assert!(directory.join("input_coordinated.mkv").exists());
    fs::remove_dir_all(directory).expect("remove contract directory");
}

#[cfg(unix)]
#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn workspace_cleanup_failure_ends_the_quality_ladder() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture"));
    let directory = env::temp_dir().join(format!(
        "crfty-cleanup-ladder-contract-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let tools = directory.join("tools");
    fs::create_dir_all(&tools).expect("create contract directories");
    let ffmpeg = copy_tool(&fixture, &tools, "ffmpeg");
    let ffprobe = copy_tool(&fixture, &tools, "ffprobe");
    let status = Command::new(&fixture)
        .arg("cleanup-ladder")
        .arg(&directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .status()
        .expect("run cleanup ladder contract fixture");
    let locked = PathBuf::from(
        fs::read_to_string(directory.join("cleanup-ladder.locked")).expect("read locked path"),
    );
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).expect("unlock residue");
    let workspace = locked.parent().expect("locked residue has a workspace");
    fs::remove_dir_all(workspace).expect("remove search workspace");
    assert!(status.success(), "cleanup ladder contract failed: {status}");
    fs::remove_dir_all(directory).expect("remove contract directory");
}

#[test]
#[expect(clippy::expect_used, reason = "test assertion")]
fn hardware_decode_ladders_retry_with_software() {
    let fixture = PathBuf::from(env!("CARGO_BIN_EXE_crfty-contract-fixture"));
    let directory = env::temp_dir().join(format!(
        "crfty-ladder-contract-{}-{}",
        std::process::id(),
        unique_suffix()
    ));
    let tools = directory.join("tools");
    fs::create_dir_all(&tools).expect("create contract directories");
    let input = directory.join("input.mkv");
    fs::write(&input, vec![1_u8; 8192]).expect("create input fixture");
    let ffmpeg = copy_tool(&fixture, &tools, "ffmpeg");
    let ffprobe = copy_tool(&fixture, &tools, "ffprobe");
    let status = Command::new(&fixture)
        .arg("ladder")
        .arg(&input)
        .arg(&directory)
        .arg(&ffmpeg)
        .arg(&ffprobe)
        .env("XDG_CACHE_HOME", directory.join("cache"))
        .env("LOCALAPPDATA", directory.join("cache"))
        .status()
        .expect("run ladder contract fixture");
    assert!(status.success(), "ladder contract failed: {status}");
    assert!(directory.join("search-ladder_sw.mkv").exists());
    assert!(directory.join("encode-ladder_hw.mkv").exists());
    fs::remove_dir_all(directory).expect("remove contract directory");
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
    let fixture = Path::new(env!("CARGO_BIN_EXE_crfty-contract-fixture"));
    let tools = directory.path().join("tools");
    fs::create_dir(&tools)?;
    let ffmpeg = copy_tool(fixture, &tools, "ffmpeg");
    let ffprobe = copy_tool(fixture, &tools, "ffprobe");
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

#[expect(clippy::expect_used, reason = "fixture setup")]
fn copy_tool(fixture: &Path, directory: &Path, name: &str) -> PathBuf {
    let destination = match fixture.extension() {
        Some(extension) => directory.join(name).with_extension(extension),
        None => directory.join(name),
    };
    fs::copy(fixture, &destination).expect("copy fake media tool");
    destination
}

#[expect(clippy::expect_used, reason = "fixture setup")]
fn unique_suffix() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system time after epoch")
        .as_nanos()
}

#[test]
fn worker_cancellation_waits_for_a_live_search_tree_and_blocks_encode()
-> Result<(), Box<dyn std::error::Error>> {
    run_media_contract("worker-attempt")
}
