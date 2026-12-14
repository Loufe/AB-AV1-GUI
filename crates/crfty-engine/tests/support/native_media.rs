use std::{error::Error, path::Path, process::Command};

pub fn generate_fixture(
    ffmpeg: &Path,
    output: &Path,
    duration: &str,
    size: &str,
) -> Result<(), Box<dyn Error>> {
    let status = Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!("testsrc2=size={size}:rate=24:duration={duration}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!(
            "sine=frequency=1000:sample_rate=48000:duration={duration}"
        ))
        .args(["-c:v", "ffv1", "-c:a", "pcm_s16le"])
        .arg(output)
        .status()?;
    if !status.success() {
        return Err(format!("fixture generation failed: {status}").into());
    }
    Ok(())
}

pub fn probe_codec(ffprobe: &Path, input: &Path) -> Result<String, Box<dyn Error>> {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(input)
        .output()?;
    if !output.status.success() {
        return Err(format!("output probe failed: {}", output.status).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}
