//! Framing for FFmpeg's machine-readable progress protocol.

const MAX_LINE_BYTES: usize = 4096;

#[derive(Default)]
pub(crate) struct ProgressLines {
    pending: Vec<u8>,
    saw_end: bool,
}

impl ProgressLines {
    pub(crate) fn finish(&self) -> Result<(), String> {
        if self.saw_end && self.pending.is_empty() {
            Ok(())
        } else {
            Err("FFmpeg progress stream is incomplete".into())
        }
    }

    pub(crate) fn push(
        &mut self,
        bytes: &[u8],
        mut on_field: impl FnMut(&str, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        for &byte in bytes {
            if self.saw_end {
                return Err("FFmpeg wrote data after progress=end".into());
            }
            if byte != b'\n' {
                if self.pending.len() >= MAX_LINE_BYTES {
                    return Err("FFmpeg progress line is too long".into());
                }
                self.pending.push(byte);
                continue;
            }
            let line =
                std::str::from_utf8(&self.pending).map_err(|_| "invalid FFmpeg progress text")?;
            if let Some((key, value)) = line.trim_end_matches('\r').split_once('=') {
                self.saw_end = key == "progress" && value == "end";
                on_field(key, value)?;
            }
            self.pending.clear();
        }
        Ok(())
    }
}

pub(crate) fn position(value: &str) -> Result<std::time::Duration, String> {
    let microseconds: i64 = value.parse().map_err(|_| "invalid FFmpeg output time")?;
    Ok(std::time::Duration::from_micros(
        u64::try_from(microseconds).unwrap_or_default(),
    ))
}
