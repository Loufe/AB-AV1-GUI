//! A server library is a host policy. Standalone execution retains native
//! paths. The journal always contains native paths, even when a media child
//! must reopen a pinned file through the coordinator's descriptor table.

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

use crfty_core::OutputTransaction;
use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{LibraryEntry, LibraryListing};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryRole {
    Input,
    Output,
}

#[derive(Clone, Debug, Default)]
pub struct Libraries {
    #[cfg(target_os = "linux")]
    roots: Option<std::sync::Arc<Vec<linux::Root>>>,
}

/// The descriptor and, for extension-sensitive tools, a private alias must
/// outlive every child process that can reopen the file.
pub(crate) struct PinnedPath {
    pub(crate) path: PathBuf,
    _file: Option<File>,
    #[cfg(target_os = "linux")]
    alias: Option<tempfile::TempDir>,
}

impl PinnedPath {
    fn native(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            _file: None,
            #[cfg(target_os = "linux")]
            alias: None,
        }
    }
}

impl Libraries {
    pub(crate) fn restricted_mode(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.roots.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    /// Under the data lock, before recovery can touch a persisted path.
    pub(crate) fn bind(&self, data: &Path) -> io::Result<()> {
        let marker = data.join("restricted-libraries");
        match marker.symlink_metadata() {
            Ok(meta) if meta.is_file() && self.restricted_mode() => return Ok(()),
            Ok(_) => {
                return Err(io::Error::other(
                    "This server data directory requires libraries.json.",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if self.restricted_mode() {
            File::create_new(&marker)?.sync_all()?;
            crate::filesystem::sync_parent(&marker)?;
        }
        Ok(())
    }

    pub(crate) fn reserve(&self, job: &crfty_core::ReservedJob) -> io::Result<PinnedPath> {
        #[cfg(target_os = "linux")]
        if self.restricted_mode() && job.parameters.operation == crfty_core::Operation::Convert {
            self.destination(&job.parameters.output_target)?;
        }
        self.tool_input(&job.input)
    }

    pub(crate) fn validate_transaction(&self, transaction: &OutputTransaction) -> io::Result<()> {
        if self.restricted_mode() {
            if transaction.replacement != crfty_core::Replacement::KeepOriginal
                || transaction.final_preimage.is_some()
            {
                return Err(io::Error::other(
                    "server output cannot overwrite existing files",
                ));
            }
            self.output_entry(&transaction.staging)?;
            self.output_entry(&transaction.final_path)?;
            #[cfg(target_os = "linux")]
            self.root(&transaction.input, Some(LibraryRole::Input))?;
        }
        Ok(())
    }

    pub(crate) fn input(&self, path: &Path) -> io::Result<PinnedPath> {
        #[cfg(target_os = "linux")]
        if self.roots.is_some() {
            return self.pin(path, Some(LibraryRole::Input));
        }
        Ok(PinnedPath::native(path))
    }

    pub(crate) fn media(&self, path: &Path) -> io::Result<PinnedPath> {
        #[cfg(target_os = "linux")]
        if self.roots.is_some() {
            return self.pin(path, None);
        }
        Ok(PinnedPath::native(path))
    }

    pub(crate) fn tool_input(&self, path: &Path) -> io::Result<PinnedPath> {
        #[cfg(target_os = "linux")]
        if self.roots.is_some() {
            return self.input(path)?.for_tool(path);
        }
        Ok(PinnedPath::native(path))
    }

    pub(crate) fn tool_output(&self, transaction: &OutputTransaction) -> io::Result<PinnedPath> {
        #[cfg(target_os = "linux")]
        if self.roots.is_some() {
            let pinned = self.pin(&transaction.staging, Some(LibraryRole::Output))?;
            let current = crate::media::destructive_identity(&pinned.path)?;
            if !matches!(&transaction.state, crfty_core::OutputState::StagingCreated { initial } if initial == &current)
            {
                return Err(io::Error::other("staging ownership changed"));
            }
            return pinned.for_tool(&transaction.staging);
        }
        Ok(PinnedPath::native(&transaction.staging))
    }

    /// Resolve the parent each time. The caller must use leaf operations that
    /// never follow links (exclusive create, unlink, or rename).
    pub(crate) fn output_entry(&self, path: &Path) -> io::Result<PinnedPath> {
        #[cfg(target_os = "linux")]
        if self.roots.is_some() {
            return self.pin_parent(path);
        }
        Ok(PinnedPath::native(path))
    }

    pub(crate) fn prepare_output(&self, path: &Path) -> io::Result<bool> {
        #[cfg(target_os = "linux")]
        if self.roots.is_some() {
            return self.check_output(path, true);
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Ok(path.exists())
    }
}
