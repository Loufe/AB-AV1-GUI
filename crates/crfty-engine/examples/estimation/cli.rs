//! Keep the manifest inspection path independent of measured evidence.

use std::{ffi::OsString, fs, io::Write, path::Path};

use blake2::{Blake2b, Digest, digest::consts::U32};
use serde::{Serialize, de::DeserializeOwned};

use super::{ManifestFile, Split, Summary, Target, audit, history, neighbours};

const USAGE: &str = "usage: estimation audit MANIFEST...\n       estimation validation|holdout MANIFEST [--expect-manifest DIGEST] (OUTCOMES [--neighbours EVIDENCE] | --history BINDINGS DIRECTORY)";

#[derive(Serialize)]
struct ReplayReport<'a> {
    revision: &'a str,
    manifest_blake2b_256: String,
    evidence: &'static str,
    profile: &'a str,
    target: Target,
    partition: Split,
    scopes: Vec<Summary<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    neighbours: Option<neighbours::Report<'a>>,
}

impl ManifestFile {
    fn read(path: &Path) -> Result<Self, String> {
        let bytes = read(path, "manifest")?;
        Self::parse(&bytes)
    }

    fn parse(bytes: &[u8]) -> Result<Self, String> {
        Ok(Self {
            benchmark: parse(bytes, "manifest")?,
            digest: fingerprint(bytes),
        })
    }
}

fn fingerprint(bytes: &[u8]) -> String {
    format!("{:x}", Blake2b::<U32>::digest(bytes))
}

fn read(path: &Path, kind: &str) -> Result<Vec<u8>, String> {
    fs::read(path).map_err(|e| format!("reading {kind}: {e}"))
}

fn load<T: DeserializeOwned>(path: &Path, kind: &str) -> Result<T, String> {
    parse(&read(path, kind)?, kind)
}

fn parse<T: DeserializeOwned>(bytes: &[u8], kind: &str) -> Result<T, String> {
    serde_json::from_slice(bytes)
        .map_err(|e| format!("invalid {kind} at line {}, column {}", e.line(), e.column()))
}

fn report(writer: impl Write, value: impl Serialize) -> Result<(), String> {
    serde_json::to_writer_pretty(writer, &value).map_err(|e| format!("writing report: {e}"))
}

pub(super) fn run(args: &[OsString], writer: impl Write) -> Result<(), String> {
    let [mode, manifest, rest @ ..] = args else {
        return Err(USAGE.into());
    };
    let partition = match mode.to_str() {
        Some("audit") => {
            let files = std::iter::once(manifest)
                .chain(rest)
                .map(|file| ManifestFile::read(Path::new(file)))
                .collect::<Result<Vec<_>, _>>()?;
            return report(writer, audit::audit(&files)?);
        }
        Some("validation") => Split::Validation,
        Some("holdout") => Split::Holdout,
        _ => return Err(USAGE.into()),
    };
    let ManifestFile { benchmark, digest } = ManifestFile::read(Path::new(manifest))?;
    let sources = match rest {
        [flag, expected, sources @ ..] if flag == "--expect-manifest" => {
            if expected.to_str() != Some(digest.as_str()) {
                return Err("manifest digest mismatch before reading evidence".into());
            }
            sources
        }
        _ => rest,
    };
    let plan = benchmark.plan(partition)?;
    let (sources, neighbours) = match sources {
        [file, flag, evidence] if flag == "--neighbours" => {
            (std::slice::from_ref(file), Some(Path::new(evidence)))
        }
        _ => (sources, None),
    };
    let (evidence, outcomes) = match sources {
        [file] if file != "--history" && file != "--expect-manifest" => {
            ("prepared", load(Path::new(file), "outcomes")?)
        }
        [flag, file, directory] if flag == "--history" => {
            let bindings: history::Bindings = load(Path::new(file), "History bindings")?;
            ("history", bindings.outcomes(&plan, Path::new(directory))?)
        }
        _ => return Err(USAGE.into()),
    };
    let replay = plan.join(outcomes)?;
    let scopes = plan.summaries(&replay)?;
    let neighbours = neighbours
        .map(|path| {
            let bytes = read(path, "neighbour evidence")?;
            let evidence = parse(&bytes, "neighbour evidence")?;
            neighbours::compare(&plan, &replay, evidence, fingerprint(&bytes))
        })
        .transpose()?;
    report(
        writer,
        ReplayReport {
            revision: &benchmark.manifest.revision,
            manifest_blake2b_256: digest,
            evidence,
            profile: &benchmark.profile,
            target: benchmark.target,
            partition,
            scopes,
            neighbours,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frozen_manifest_replays_without_revealing_work_ids() -> Result<(), String> {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/estimation/fixtures");
        let manifest = fixtures.join("pilot-manifest.json").into_os_string();
        let mut bytes = Vec::new();
        run(&["audit".into(), manifest.clone()], &mut bytes)?;
        let audit: serde_json::Value = parse(&bytes, "audit")?;
        let digest = audit
            .pointer("/benchmarks/0/manifest_blake2b_256")
            .and_then(|v| v.as_str())
            .ok_or("missing fingerprint")?;
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert!(!audit.to_string().contains("caminandes"));
        bytes.clear();
        run(
            &[
                "validation".into(),
                manifest,
                "--expect-manifest".into(),
                digest.into(),
                fixtures.join("pilot-validation.json").into_os_string(),
            ],
            &mut bytes,
        )?;
        let replay: serde_json::Value = parse(&bytes, "replay")?;
        assert_eq!(
            replay.get("manifest_blake2b_256").and_then(|v| v.as_str()),
            Some(digest)
        );
        assert_eq!(
            replay
                .pointer("/scopes/0/abstentions/wide_interval")
                .and_then(|v| v.as_u64()),
            Some(1)
        );
        Ok(())
    }

    fn rejected_before_evidence(mode: &str, path: &Path, digest: Option<&str>, reason: &str) {
        let absent = path.with_file_name("absent").into_os_string();
        for history in [false, true] {
            let mut args = vec![mode.into(), path.as_os_str().to_owned()];
            if let Some(digest) = digest {
                args.extend(["--expect-manifest".into(), digest.into()]);
            }
            if history {
                args.extend(["--history".into(), absent.clone(), absent.clone()]);
            } else {
                args.push(absent.clone());
            }
            assert_eq!(run(&args, std::io::sink()), Err(reason.into()));
        }
    }

    #[test]
    fn invalid_inputs_or_absent_partition_leave_outcomes_and_bindings_unopened()
    -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = dir.path().join("manifest.json");
        let validation = include_str!("fixtures/history-manifest.json");
        for (mode, missing) in [
            ("holdout", validation.to_owned()),
            ("validation", validation.replace("w9", "w10")),
        ] {
            fs::write(&path, &missing).map_err(|e| e.to_string())?;
            rejected_before_evidence(mode, &path, None, "no captures in requested partition");

            let invalid =
                include_str!("fixtures/manifest.json").replace("video_bytes", "predicted_size");
            fs::write(&path, &invalid).map_err(|e| e.to_string())?;
            rejected_before_evidence(mode, &path, None, "stage inputs do not match the target");
        }
        Ok(())
    }

    #[test]
    fn changed_manifest_is_rejected_before_opening_either_evidence_source() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let path = dir.path().join("manifest.json");
        let original = include_bytes!("fixtures/manifest.json");
        let frozen = ManifestFile::parse(original)?;
        let mut changed = original.to_vec();
        changed.push(b'\n');
        fs::write(&path, changed).map_err(|e| e.to_string())?;
        rejected_before_evidence(
            "holdout",
            &path,
            Some(&frozen.digest),
            "manifest digest mismatch before reading evidence",
        );
        Ok(())
    }
}
