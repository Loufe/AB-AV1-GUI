//! Search identity for both local and worker claims. A successful synthetic
//! encode proves availability. Only ordinary native linkage can also establish
//! that the executable digest covers the encoder (ADR-007).

use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

use blake2::{Blake2b512, Digest};
use crfty_core::{ProbeFailure, ToolCapability, ToolRevisions};
use object::{Object, ObjectSection, ReadCache, read::elf::ProgramHeader};

use super::MediaTools;
use crate::job::Cancellation;

pub(super) fn inspect(
    tools: &MediaTools,
    cancel: &Cancellation,
) -> Result<ToolRevisions, ProbeFailure> {
    let (_, ab_av1) = executable(&tools.ab_av1, ToolCapability::AbAv1Json, cancel)?;
    let (file, ffmpeg) = executable(&tools.ffmpeg, ToolCapability::Svtav1Encoder, cancel)?;
    let encoder = if bundled(file) {
        format!("bundled:{ffmpeg}")
    } else {
        tracing::info!("SVT-AV1 linkage uncertain, limiting analysis reuse to this probe");
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|error| ProbeFailure::CouldNotRun {
            capability: ToolCapability::Svtav1Encoder,
            detail: format!("cannot generate encoder probe identity: {error}"),
        })?;
        format!("probe:{:032x}", u128::from_ne_bytes(nonce))
    };
    Ok(ToolRevisions {
        ab_av1,
        ffmpeg,
        encoder,
    })
}

fn executable(
    path: &Path,
    capability: ToolCapability,
    cancel: &Cancellation,
) -> Result<(File, String), ProbeFailure> {
    let failure = |error| ProbeFailure::CouldNotRun {
        capability,
        detail: format!("cannot inspect executable: {error}"),
    };
    let mut file = File::open(path).map_err(failure)?;
    let revision = digest(&mut file, || cancel.is_cancelled()).map_err(failure)?;
    Ok((file, revision))
}

pub(super) fn digest(file: &mut File, cancelled: impl Fn() -> bool) -> io::Result<String> {
    let mut digest = Blake2b512::new();
    let mut bytes = [0_u8; 8192];
    loop {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let count = file.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        if let Some(bytes) = bytes.get(..count) {
            digest.update(bytes);
        }
    }
    Ok(format!("blake2b:{:x}", digest.finalize()))
}

pub(crate) fn valid(revisions: &ToolRevisions) -> bool {
    let hex = |s: &str, len| {
        s.len() == len
            && s.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    let digest = |s: &str| s.strip_prefix("blake2b:").is_some_and(|s| hex(s, 128));
    digest(&revisions.ab_av1)
        && digest(&revisions.ffmpeg)
        && (revisions.encoder.strip_prefix("bundled:") == Some(&revisions.ffmpeg)
            || revisions
                .encoder
                .strip_prefix("probe:")
                .is_some_and(|s| hex(s, 32)))
}

fn bundled(file: File) -> bool {
    if cfg!(target_os = "linux")
        && ["LD_PRELOAD", "LD_AUDIT"]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
    {
        return false;
    }
    // Read only the tables and read-only data. Bound the addressable
    // input even for a valid executable with oversized debug sections.
    let data = ReadCache::new(file);
    let data = data.range(
        0,
        object::ReadRef::len(&data)
            .unwrap_or_default()
            .min(512 * 1024 * 1024),
    );
    match bundled_encoder(data) {
        Ok(result) => result,
        Err(error) => {
            tracing::debug!(%error, "cannot inspect FFmpeg imports");
            false
        }
    }
}

const ELF_RUNTIME: &str = "
    ld-linux-aarch64.so.1 ld-linux-x86-64.so.2 libatomic.so.1 libc.so.6 libdl.so.2
    libgcc_s.so.1 libm.so.6 libmvec.so.1 libpthread.so.0 libresolv.so.2 librt.so.1
    libstdc++.so.6";

const PE_RUNTIME: &str = "
    api-ms-win-core-synch-l1-2-0.dll
    api-ms-win-crt-conio-l1-1-0.dll api-ms-win-crt-convert-l1-1-0.dll
    api-ms-win-crt-environment-l1-1-0.dll api-ms-win-crt-filesystem-l1-1-0.dll
    api-ms-win-crt-heap-l1-1-0.dll api-ms-win-crt-locale-l1-1-0.dll
    api-ms-win-crt-math-l1-1-0.dll api-ms-win-crt-multibyte-l1-1-0.dll
    api-ms-win-crt-private-l1-1-0.dll api-ms-win-crt-process-l1-1-0.dll
    api-ms-win-crt-runtime-l1-1-0.dll api-ms-win-crt-stdio-l1-1-0.dll
    api-ms-win-crt-string-l1-1-0.dll api-ms-win-crt-time-l1-1-0.dll
    api-ms-win-crt-utility-l1-1-0.dll
    advapi32.dll authz.dll avicap32.dll avrt.dll bcrypt.dll bcryptprimitives.dll cfgmgr32.dll
    comctl32.dll comdlg32.dll crypt32.dll cryptbase.dll d2d1.dll d3d11.dll d3d12.dll d3d9.dll
    d3dcompiler_47.dll dbghelp.dll dinput8.dll dnsapi.dll dsound.dll dwmapi.dll dwrite.dll dxgi.dll
    dxva2.dll gdi32.dll hid.dll imm32.dll iphlpapi.dll kernel32.dll ksuser.dll mf.dll
    mfplat.dll mfuuid.dll mpr.dll msimg32.dll msvcrt.dll ncrypt.dll netapi32.dll normaliz.dll
    ntdll.dll ole32.dll oleacc.dll oleaut32.dll opengl32.dll powrprof.dll propsys.dll
    psapi.dll rpcrt4.dll secur32.dll setupapi.dll shcore.dll shell32.dll shlwapi.dll
    strmiids.dll ucrtbase.dll user32.dll userenv.dll usp10.dll uxtheme.dll version.dll
    vfw32.dll winhttp.dll wininet.dll winmm.dll winspool.drv wintrust.dll wldap32.dll
    ws2_32.dll wtsapi32.dll";

const OPTION: &[u8] = b"svtav1-params\0";

fn bundled_encoder<'a>(data: impl object::ReadRef<'a>) -> object::read::Result<bool> {
    let file = object::File::parse(data)?;
    if !system_imports(&file)? {
        return Ok(false);
    }
    // A native launcher can also have only system imports. Require the
    // FFmpeg SVT wrapper's option key in read-only data as positive evidence.
    let name = if matches!(file, object::File::Pe64(_)) {
        ".rdata"
    } else {
        ".rodata"
    };
    let Some(section) = file.section_by_name(name) else {
        return Ok(false);
    };
    Ok(section
        .data()?
        .windows(OPTION.len())
        .any(|bytes| bytes == OPTION))
}

fn system_imports<'a>(
    file: &object::File<'a, impl object::ReadRef<'a>>,
) -> object::read::Result<bool> {
    let libraries = match file {
        object::File::Elf64(elf) => {
            let segments = elf.elf_program_headers();
            if !segments
                .iter()
                .any(|p| p.p_type(elf.endian()) == object::elf::PT_LOAD)
            {
                return Ok(false);
            }
            if !segments
                .iter()
                .any(|p| p.p_type(elf.endian()) == object::elf::PT_DYNAMIC)
            {
                return Ok(true);
            }
            ELF_RUNTIME
        }
        object::File::Pe64(_) => PE_RUNTIME,
        _ => return Ok(false),
    };
    // A missing section table can hide ELF dependencies even when the
    // dynamic segment is present. Never accept an empty import list here.
    let mut found = false;
    for library in file.import_libraries()? {
        let name = library?.name();
        if !libraries.split_ascii_whitespace().any(|system| match file {
            object::File::Pe64(_) => name.eq_ignore_ascii_case(system.as_bytes()),
            _ => name == system.as_bytes(),
        }) {
            return Ok(false);
        }
        found = true;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::{error::Error, fs};

    use super::*;
    use crate::job::CancellationSource;

    type TestResult = Result<(), Box<dyn Error>>;

    #[test]
    fn uncertain_linkage_is_scoped_to_one_probe() -> TestResult {
        let dir = tempfile::tempdir()?;
        let tools = MediaTools {
            ab_av1: dir.path().join("ab-av1"),
            ffmpeg: dir.path().join("ffmpeg"),
            ffprobe: dir.path().join("ffprobe"),
        };
        fs::write(&tools.ab_av1, "search")?;
        fs::write(&tools.ffmpeg, "#!/bin/sh")?;
        fs::write(&tools.ffprobe, "unchanged")?;
        let source = CancellationSource::new();
        let cancel = source.token();
        let probe = || inspect(&tools, &cancel).map_err(|failure| format!("{failure:?}"));
        let first = probe()?;
        assert!(valid(&first));
        assert!(first.encoder.starts_with("probe:"));
        let second = probe()?;
        assert_eq!(first.ffmpeg, second.ffmpeg);
        assert_ne!(first.encoder, second.encoder);
        fs::write(&tools.ffmpeg, "different build")?;
        let third = probe()?;
        assert_ne!(first.ffmpeg, third.ffmpeg);
        assert_eq!(first.ab_av1, third.ab_av1);
        source.cancel();
        assert!(inspect(&tools, &cancel).is_err());
        Ok(())
    }

    #[test]
    fn only_canonical_worker_revisions_can_reach_a_claim() {
        let mut revisions = ToolRevisions {
            ab_av1: format!("blake2b:{}", "a".repeat(128)),
            ffmpeg: format!("blake2b:{}", "b".repeat(128)),
            encoder: format!("bundled:blake2b:{}", "b".repeat(128)),
        };
        assert!(valid(&revisions));
        for invalid in [
            format!("bundled:{}", revisions.ab_av1),
            "/path/to/encoder".into(),
            "probe:".into(),
            "8.1".into(),
        ] {
            revisions.encoder = invalid;
            assert!(!valid(&revisions));
        }
    }

    // Use the test binary's actual ELF or PE tables, substituting import names
    // in a private byte buffer. No linker, installed codec or subprocess needed.
    #[test]
    #[cfg(any(target_os = "windows", all(target_os = "linux", target_env = "gnu")))]
    fn a_shared_encoder_or_codec_library_precludes_bundled_identity() -> TestResult {
        let mut bytes = fs::read(std::env::current_exe()?)?;
        let file = object::File::parse(bytes.as_slice())?;
        let mut ranges = Vec::new();
        for library in file.import_libraries()? {
            let name = library?.name();
            let start = name.as_ptr().addr() - bytes.as_ptr().addr();
            ranges.push(start..start + name.len());
        }
        let (system, codec, encoder) = if cfg!(windows) {
            ("MF.DLL", "avcodec.dll", "SvtAv1Enc.dll")
        } else {
            ("libc.so.6", "libavcodec.so", "libSvtAv1Enc.so")
        };
        let longest = ranges
            .iter()
            .max_by_key(|r| r.len())
            .ok_or("missing imports")?
            .clone();
        for range in ranges {
            let bytes = bytes.get_mut(range).ok_or("invalid import range")?;
            bytes.fill(0);
            bytes
                .get_mut(..system.len())
                .ok_or("short name")?
                .copy_from_slice(system.as_bytes());
        }
        // The test executable itself contains OPTION. Removing it simulates
        // a thin native launcher with otherwise identical imports.
        assert!(bundled_encoder(bytes.as_slice())?);
        let mut launcher = bytes.clone();
        while let Some(start) = launcher
            .windows(OPTION.len())
            .position(|part| part == OPTION)
        {
            *launcher.get_mut(start).ok_or("invalid key")? = 0;
        }
        assert!(!bundled_encoder(launcher.as_slice())?);
        assert!(bundled_encoder(&ReadCache::new(io::Cursor::new(&bytes)))?);
        for name in [codec, encoder] {
            let slot = bytes
                .get_mut(longest.clone())
                .ok_or("invalid import range")?;
            slot.fill(0);
            slot.get_mut(..name.len())
                .ok_or("short import")?
                .copy_from_slice(name.as_bytes());
            assert!(!bundled_encoder(bytes.as_slice())?);
        }
        Ok(())
    }
}
