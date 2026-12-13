//! The worker has exclusive use of a private child of the configured parent.
//! Only disposable runs within that child are eligible for restart cleanup.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use crfty_core::VideoExtension;

use super::RunWorkspace;
use crate::{
    filesystem::sync_parent,
    lock::{DataLock, DataLockError},
    scan::is_link_or_reparse,
};

const ROOT: &str = ".crfty-worker";
pub(super) const RUN_PREFIX: &str = "crfty-run-";
const DISPOSABLE: &str = ".discard-on-restart";

pub struct Scratch {
    root: PathBuf,
    lock: Arc<DataLock>,
}

impl Scratch {
    /// The parent must be a trusted local path. On Windows the worker
    /// directory inherits the parent's access controls.
    pub fn open(parent: &Path) -> io::Result<Self> {
        if !parent.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "scratch root must be absolute",
            ));
        }
        let root = parent.join(ROOT);
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(&root)?;
        let metadata = root.symlink_metadata()?;
        if !metadata.is_dir() || is_link_or_reparse(&metadata) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
        }
        let lock = Arc::new(DataLock::acquire(&root).map_err(|error| match error {
            DataLockError::AlreadyHeld { .. } => io::Error::new(io::ErrorKind::WouldBlock, error),
            DataLockError::Io { .. } => io::Error::other(error),
        })?);
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with(RUN_PREFIX)
                && disposable(&entry.path())?
            {
                fs::remove_dir_all(entry.path())?;
            }
        }
        Ok(Self { root, lock })
    }

    /// The input exists at its expected length. The downloader must overwrite
    /// from byte zero without truncating and independently count received bytes.
    pub fn create(&self, extension: VideoExtension, bytes: u64) -> io::Result<RunWorkspace> {
        let mut workspace = RunWorkspace::create(&self.root, extension)?;
        workspace.scratch_lock = Some(Arc::clone(&self.lock));
        File::create_new(workspace.directory.path().join(DISPOSABLE))?;
        reserve(&File::create_new(workspace.input())?, bytes)?;
        Ok(workspace)
    }
}

fn disposable(path: &Path) -> io::Result<bool> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Ok(false);
    }
    match path.join(DISPOSABLE).symlink_metadata() {
        Ok(marker) => Ok(marker.is_file() && !is_link_or_reparse(&marker)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn reserve(file: &File, bytes: u64) -> io::Result<()> {
    // Budget another input's worth for samples or the candidate. A later
    // write can still exhaust the volume, including on compressed filesystems.
    let budget = bytes
        .checked_mul(2)
        .filter(|size| *size > 0 && i64::try_from(*size).is_ok())
        .ok_or(io::ErrorKind::InvalidInput)?;
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{FallocateFlags, fallocate, fstatvfs};
        let volume = fstatvfs(file)?;
        if volume.f_bavail.saturating_mul(volume.f_frsize) < budget {
            return Err(io::ErrorKind::StorageFull.into());
        }
        fallocate(file, FallocateFlags::empty(), 0, bytes)?;
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        file.set_len(budget)?;
        file.set_len(bytes)
    }
}

impl RunWorkspace {
    /// Call before sending a candidate. Once the receiver can own a copy,
    /// only a confirmed settlement permits explicit cleanup via `close`.
    pub fn retain_candidate(&mut self) -> io::Result<()> {
        let metadata = self.candidate().symlink_metadata()?;
        if !metadata.is_file() || is_link_or_reparse(&metadata) || metadata.len() == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        File::options()
            .write(true)
            .open(self.candidate())?
            .sync_all()?;
        if self.scratch_lock.is_some() {
            fs::remove_file(self.directory.path().join(DISPOSABLE))?;
            sync_parent(self.candidate())?;
            sync_parent(self.directory.path())?;
        }
        self.directory.disable_cleanup(true);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_sweeps_only_disposable_runs_and_respects_a_live_workspace() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let unrelated = parent.path().join("crfty-run-unrelated");
        fs::create_dir(&unrelated)?;
        fs::write(unrelated.join(DISPOSABLE), b"untouched")?;
        let scratch = Scratch::open(parent.path())?;
        let foreign = scratch.root.join("crfty-run-unowned");
        fs::create_dir(&foreign)?;
        fs::write(foreign.join("other"), b"keep")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&unrelated, scratch.root.join("crfty-run-link"))?;

        let mut partial = scratch.create(VideoExtension::Mp4, 32)?;
        assert_eq!(partial.input().metadata()?.len(), 32);
        let abandoned = partial.directory.path().to_owned();
        partial.directory.disable_cleanup(true);
        drop(partial);
        let mut pending = scratch.create(VideoExtension::Mkv, 32)?;
        let candidate = pending.candidate().to_owned();
        fs::write(&candidate, b"pending")?;
        pending.retain_candidate()?;
        drop(scratch);
        assert!(Scratch::open(parent.path()).is_err());
        assert!(abandoned.exists());
        drop(pending);

        let restarted = Scratch::open(parent.path())?;
        assert!(!abandoned.exists());
        assert_eq!(fs::read(&candidate)?, b"pending");
        assert_eq!(fs::read(unrelated.join(DISPOSABLE))?, b"untouched");
        assert_eq!(fs::read(foreign.join("other"))?, b"keep");
        let mut settled = restarted.create(VideoExtension::Mkv, 32)?;
        let output = settled.candidate().to_owned();
        fs::write(&output, b"confirmed")?;
        settled.retain_candidate()?;
        settled.close()?;
        assert!(!output.exists());
        Ok(())
    }

    #[test]
    fn failed_reservation_leaves_no_run() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let scratch = Scratch::open(parent.path())?;
        let before = fs::read_dir(&scratch.root)?.count();
        for bytes in [0, u64::MAX] {
            assert!(scratch.create(VideoExtension::Mp4, bytes).is_err());
        }
        #[cfg(target_os = "linux")]
        {
            let result = scratch.create(VideoExtension::Mp4, u64::MAX / 4);
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::StorageFull));
        }
        assert_eq!(fs::read_dir(&scratch.root)?.count(), before);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_redirected_worker_directory() -> io::Result<()> {
        let parent = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        std::os::unix::fs::symlink(outside.path(), parent.path().join(ROOT))?;
        assert!(Scratch::open(parent.path()).is_err());
        assert_eq!(fs::read_dir(outside.path())?.count(), 0);
        Ok(())
    }
}
