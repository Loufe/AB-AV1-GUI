use std::{
    fs::{self, File},
    io::Read,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
};

use hyper::header::HeaderValue;
use serde::Deserialize;

const PROFILE_LIMIT: u64 = 4096;

/// Diagnostics never include profile contents or parser errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileError {
    Invalid,
    Unreadable,
    InvalidName,
    Permissions,
    RelativeRoot,
    MissingRoot,
    WorkerMismatch,
    InvalidLibraries,
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Invalid => "Expected a connection profile with a port and a 64-digit hex token.",
            Self::Unreadable => {
                "Cannot read the connection profile. Check its location and permissions."
            }
            Self::InvalidName => {
                "Invalid connection name. Use letters, numbers, hyphens or underscores."
            }
            Self::Permissions => "Restrict the connection profile to its owner with chmod 600.",
            Self::RelativeRoot => "CRFTY_PROFILE_DIR must be absolute.",
            Self::MissingRoot => "No configuration directory for connection profiles.",
            Self::WorkerMismatch => {
                "Use the same port and different worker and controller credentials."
            }
            Self::InvalidLibraries => {
                "Check libraries.json and use distinct absolute server folders."
            }
        })
    }
}

impl std::error::Error for ProfileError {}

/// No URL, hostname, proxy or redirect can move a credential off loopback.
pub struct Profile {
    pub(crate) address: SocketAddrV4,
    pub(crate) authorization: HeaderValue,
    #[cfg(target_os = "linux")]
    pub(crate) workers: Option<(HeaderValue, crfty_engine::worker::WorkerPool)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProfile {
    port: u16,
    token: String,
}

impl Profile {
    pub fn new(port: u16, token: String) -> Result<Self, ProfileError> {
        if port == 0 || token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(ProfileError::Invalid);
        }
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| ProfileError::Invalid)?;
        authorization.set_sensitive(true);
        Ok(Self {
            address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
            authorization,
            #[cfg(target_os = "linux")]
            workers: None,
        })
    }

    #[cfg(target_os = "linux")]
    pub fn worker_pool(&self) -> crfty_engine::worker::WorkerPool {
        self.workers
            .as_ref()
            .map(|(_, pool)| pool.clone())
            .unwrap_or_default()
    }

    #[cfg(target_os = "linux")]
    pub fn load_server() -> Result<Self, ProfileError> {
        let root = root()?;
        let server = Self::load(&root.join("server.json"))?;
        let path = root.join("worker.json");
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(server),
            _ => server.with_worker(Self::load(&path)?),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_worker(mut self, worker: Self) -> Result<Self, ProfileError> {
        if !self.accepts_worker(&worker) {
            return Err(ProfileError::WorkerMismatch);
        }
        self.workers = Some((worker.authorization, Default::default()));
        Ok(self)
    }

    pub(crate) fn accepts_worker(&self, worker: &Self) -> bool {
        self.address == worker.address
            && !self
                .authorization
                .as_bytes()
                .eq_ignore_ascii_case(worker.authorization.as_bytes())
    }

    #[cfg(target_os = "linux")]
    pub fn load_libraries() -> Result<crfty_engine::libraries::Libraries, ProfileError> {
        use crfty_engine::libraries::Libraries;
        use std::collections::BTreeMap;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Config {
            inputs: BTreeMap<String, PathBuf>,
            outputs: BTreeMap<String, PathBuf>,
        }
        let path = root()?.join("libraries.json");
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Libraries::default());
            }
            Ok(metadata) if metadata.is_file() => {}
            _ => return Err(ProfileError::InvalidLibraries),
        }
        let bytes = profile_bytes(&path)?;
        let config: Config =
            serde_json::from_slice(&bytes).map_err(|_| ProfileError::InvalidLibraries)?;
        Libraries::restricted(config.inputs, config.outputs).map_err(|error| {
            tracing::error!(kind = ?error.kind(), "Invalid server library roots");
            ProfileError::InvalidLibraries
        })
    }

    pub fn load_worker(name: &str) -> Result<Self, ProfileError> {
        Self::load(&root()?.join("workers").join(client_filename(name)?))
    }

    pub fn load_client(name: &str) -> Result<Self, ProfileError> {
        let filename = client_filename(name)?;
        Self::load(&root()?.join("connections").join(filename))
    }

    fn load(path: &Path) -> Result<Self, ProfileError> {
        let bytes = profile_bytes(path)?;
        let profile: StoredProfile =
            serde_json::from_slice(&bytes).map_err(|_| ProfileError::Invalid)?;
        Self::new(profile.port, profile.token)
    }
}

fn profile_bytes(path: &Path) -> Result<Vec<u8>, ProfileError> {
    let entry = fs::symlink_metadata(path).map_err(|_| ProfileError::Unreadable)?;
    if !entry.is_file() {
        return Err(ProfileError::Unreadable);
    }
    let file = File::open(path).map_err(|_| ProfileError::Unreadable)?;
    let metadata = file.metadata().map_err(|_| ProfileError::Unreadable)?;
    if !metadata.is_file() || metadata.len() > PROFILE_LIMIT {
        return Err(ProfileError::Invalid);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(ProfileError::Permissions);
        }
    }
    // A parser diagnostic can contain the unknown field or its value.
    let mut bytes = Vec::new();
    file.take(PROFILE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ProfileError::Unreadable)?;
    if bytes.len() as u64 > PROFILE_LIMIT {
        return Err(ProfileError::Invalid);
    }

    Ok(bytes)
}

fn root() -> Result<PathBuf, ProfileError> {
    if let Some(path) = std::env::var_os("CRFTY_PROFILE_DIR") {
        let root = PathBuf::from(path);
        if !root.is_absolute() {
            return Err(ProfileError::RelativeRoot);
        }
        return Ok(root);
    }
    directories::BaseDirs::new()
        .map(|dirs| dirs.config_dir().join(crfty_engine::startup::APP_ID))
        .ok_or(ProfileError::MissingRoot)
}

fn client_filename(name: &str) -> Result<String, ProfileError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(ProfileError::InvalidName);
    }
    let upper = name.to_ascii_uppercase();
    if matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || upper
            .strip_prefix("COM")
            .or_else(|| upper.strip_prefix("LPT"))
            .is_some_and(|suffix| matches!(suffix.as_bytes(), [b'1'..=b'9']))
    {
        return Err(ProfileError::InvalidName);
    }
    Ok(format!("{name}.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contributor_uses_the_same_endpoint_with_distinct_credentials() -> Result<(), ProfileError> {
        let controller = Profile::new(9856, "a".repeat(64))?;
        assert!(controller.accepts_worker(&Profile::new(9856, "b".repeat(64))?));
        assert!(!controller.accepts_worker(&Profile::new(9857, "b".repeat(64))?));
        assert!(!controller.accepts_worker(&Profile::new(9856, "A".repeat(64))?));
        Ok(())
    }

    #[test]
    fn names_are_portable_single_components() -> Result<(), ProfileError> {
        for name in [
            "",
            "../home",
            "/file",
            "x\\home",
            "home.json",
            "home ",
            "com1",
            "NUL",
            "C:home",
        ] {
            assert_eq!(client_filename(name), Err(ProfileError::InvalidName));
        }
        assert_eq!(client_filename("home_20-a")?, "home_20-a.json");
        Ok(())
    }

    #[test]
    fn profiles_never_redirect_or_disclose_credentials() -> Result<(), Box<dyn std::error::Error>> {
        let file = tempfile::NamedTempFile::new()?;
        let token = "ca".repeat(32);
        let profile = serde_json::json!({"port": 9856, "token": token});
        fs::write(file.path(), profile.to_string())?;
        let loaded = Profile::load(file.path())?;
        assert_eq!(loaded.address, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9856));
        assert!(loaded.authorization.is_sensitive());
        assert!(!format!("{:?}", loaded.authorization).contains(&token));
        for invalid in [
            serde_json::json!({"port": 9856, "token": token, "host": "outside"}),
            serde_json::json!({"port": 0, "token": token}),
            serde_json::json!({"port": 9856, "token": "bad"}),
            serde_json::json!({"port": 9856, "token": token, token.clone(): 1}),
        ] {
            fs::write(file.path(), invalid.to_string())?;
            let Err(error) = Profile::load(file.path()) else {
                return Err("unsafe profile accepted".into());
            };
            assert_eq!(error, ProfileError::Invalid);
            assert!(!error.to_string().contains(&token));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::write(file.path(), profile.to_string())?;
            fs::set_permissions(file.path(), fs::Permissions::from_mode(0o644))?;
            assert!(matches!(
                Profile::load(file.path()),
                Err(ProfileError::Permissions)
            ));
        }
        Ok(())
    }
}
