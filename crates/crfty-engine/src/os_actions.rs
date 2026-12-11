//! Desktop actions that do not mutate engine state.

use std::{
    fmt,
    path::{Path, PathBuf},
};

/// Why a desktop action did not happen. `Missing` is the caller's problem
/// (a stale path — reject it); `Failed` is the desktop's (surface it).
#[derive(Debug)]
pub enum OsActionError {
    Missing { path: PathBuf },
    Failed { message: String },
}

impl fmt::Display for OsActionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing { path } => write!(formatter, "{} does not exist", path.display()),
            Self::Failed { message } => formatter.write_str(message),
        }
    }
}

/// Opens a file or folder with the operating system's default program.
pub fn open_path(path: &Path) -> Result<(), OsActionError> {
    checked(path)?;
    opener::open(path).map_err(|error| failed("open", path, &error))
}

/// Reveals a path selected in the system file manager.
pub fn reveal_path(path: &Path) -> Result<(), OsActionError> {
    checked(path)?;
    #[cfg(target_os = "linux")]
    let result = crate::linux_desktop::reveal(path);
    #[cfg(not(target_os = "linux"))]
    let result = opener::reveal(path);
    result.map_err(|error| failed("reveal", path, &error))
}

/// Opens a trusted URL in the default browser.
pub fn open_url(url: &str) -> Result<(), OsActionError> {
    opener::open(url).map_err(|error| {
        tracing::warn!("failed to open {url}: {error}");
        OsActionError::Failed {
            message: format!("failed to open {url}: {error}"),
        }
    })
}

fn checked(path: &Path) -> Result<(), OsActionError> {
    if path.exists() {
        Ok(())
    } else {
        Err(OsActionError::Missing {
            path: path.to_path_buf(),
        })
    }
}

fn failed(action: &str, path: &Path, error: &impl fmt::Display) -> OsActionError {
    tracing::warn!("failed to {action} {}: {error}", path.display());
    OsActionError::Failed {
        message: format!("failed to {action} {}: {error}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{OsActionError, open_path, reveal_path};

    // Only the missing-path guard is testable: succeeding would launch real
    // desktop programs, so the opener calls themselves stay uncovered here.
    #[test]
    fn missing_paths_are_rejected_before_reaching_the_desktop() {
        let path = Path::new("/nonexistent/crfty-os-actions-test");
        assert!(matches!(
            open_path(path),
            Err(OsActionError::Missing { path: reported }) if reported == path
        ));
        assert!(matches!(
            reveal_path(path),
            Err(OsActionError::Missing { path: reported }) if reported == path
        ));
    }
}
