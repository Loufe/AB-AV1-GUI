//! Explicit media behaviors shared by the test and the real child process.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use blake2::{Blake2s256, Digest};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaScenario {
    pub probe: Probe,
    pub search: Search,
    pub encode: Render,
    pub remux: Render,
    pub staged_probe: Probe,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub enum Probe {
    #[default]
    Pass,
    Mp4,
    Av1Mp4,
    Av1,
    ShortAv1,
    ExtraAudio,
    Reject,
    RejectNoisy,
    Invalid,
    Oversized,
    Append,
    Link,
    Concurrent,
    Count,
    Hang,
    HangAfterFirst,
    WaitForSource(PathBuf),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Search {
    #[default]
    Pass,
    RejectHardware,
    ExhaustRemoteLadder,
    /// Fails under hardware decode part-way, misses the default target in
    /// software, then selects at the next target.
    Ladder,
    HangAfterTrials,
    FailAfterTrials,
    CleanupFailure,
    SourceChangesOnFallback,
    Hang,
    WaitForRelease,
    Relay,
    Invalid,
    Oversized,
    Missing,
    Noisy,
    Disagree,
    Reject,
    Orphan,
    ProbeBefore,
    ProbeCapability,
    ProbeDuring,
    ReadBefore,
    ReadDuring,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Render {
    #[default]
    Pass,
    Reject,
    RejectNoisy,
    Hang,
    HangWithDescendant,
    WaitForSource,
    RejectHardware,
    RejectHardwareAfterSourceRead,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub enum Capability {
    #[default]
    Pass,
    MissingEncoder,
    HangEncoder,
    HangSearch,
}

/// Encoded media carries its codec in the bytes so promotion and worker
/// transfers preserve it without moving a sidecar alongside the artifact.
pub const ENCODED_MEDIA: [u8; 4096] = {
    let mut bytes = [0; 4096];
    bytes.split_at_mut(13).0.copy_from_slice(b"CRFty AV1 v1!");
    bytes
};

pub fn set(path: &Path, scenario: &MediaScenario) -> io::Result<()> {
    write(&sidecar(path), scenario)
}

pub fn load(path: &Path) -> io::Result<MediaScenario> {
    read(&sidecar(path))
}

pub fn set_capability(directory: &Path, scenario: Capability) -> io::Result<()> {
    write(&capability_path(directory), &scenario)
}

pub fn load_capability(directory: &Path) -> io::Result<Capability> {
    read(&capability_path(directory))
}

pub fn capability_path(directory: &Path) -> PathBuf {
    directory.join("crfty-fixture-probe.json")
}

fn sidecar(path: &Path) -> PathBuf {
    let name = path.file_name().unwrap_or(path.as_os_str());
    let key = Blake2s256::digest(name.as_encoded_bytes());
    path.with_file_name(format!(".crfty-fixture-{key:x}.json"))
}

fn read<T: serde::de::DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(error) => Err(error),
    }
}

fn write(path: &Path, value: &impl Serialize) -> io::Result<()> {
    fs::write(path, serde_json::to_vec(value)?)
}
