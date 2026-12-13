use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, Metadata},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use crfty_core::{FileSystemId, VideoExtension};
use rustix::fs::{Access, AtFlags, CWD, Mode, OFlags, ResolveFlags, accessat, mkdirat, openat2};

use super::{Libraries, PinnedPath};
use crate::{
    media,
    scan::{ScannedFile, is_discoverable_video},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryRole {
    Input,
    Output,
}

#[derive(Debug)]
pub(super) struct Root {
    name: String,
    path: PathBuf,
    role: LibraryRole,
    directory: File,
}

#[derive(Clone)]
pub struct LibraryEntry {
    pub name: String,
    pub directory: bool,
    pub role: LibraryRole,
    path: PathBuf,
    identity: FileSystemId,
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "library access denied")
}

fn identity(metadata: &Metadata) -> FileSystemId {
    media::unix_observation(metadata).destructive.file_id
}

fn open_root(path: &Path) -> io::Result<File> {
    Ok(openat2(
        CWD,
        path,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

fn beneath(directory: &File, path: &Path) -> io::Result<File> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    Ok(openat2(
        directory,
        path,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

fn descriptor(file: &File) -> PathBuf {
    PathBuf::from(format!(
        "/proc/{}/fd/{}",
        std::process::id(),
        file.as_raw_fd()
    ))
}

fn directory_access(directory: &File, write: bool) -> io::Result<()> {
    let mut mode = Access::READ_OK | Access::EXEC_OK;
    if write {
        mode |= Access::WRITE_OK;
    }
    accessat(directory, ".", mode, AtFlags::EACCESS)?;
    Ok(())
}

impl PinnedPath {
    pub(super) fn for_tool(mut self, original: &Path) -> io::Result<Self> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let alias = tempfile::Builder::new()
            .prefix("crfty-media-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let name = alias
            .path()
            .join("media")
            .with_extension(original.extension().ok_or_else(denied)?);
        symlink(&self.path, &name)?;
        self.path = name;
        self.alias = Some(alias);
        Ok(self)
    }
}

impl Root {
    fn open(&self, path: &Path) -> io::Result<File> {
        let relative = path.strip_prefix(&self.path).map_err(|_| denied())?;
        let root = open_root(&self.path)?;
        if identity(&root.metadata()?) != identity(&self.directory.metadata()?) {
            return Err(denied());
        }
        beneath(&root, relative)
    }
}

impl Libraries {
    pub fn restricted(
        inputs: BTreeMap<String, PathBuf>,
        outputs: BTreeMap<String, PathBuf>,
    ) -> io::Result<Self> {
        let mut roots: Vec<Root> = Vec::new();
        for (role, names) in [(LibraryRole::Input, inputs), (LibraryRole::Output, outputs)] {
            for (name, path) in names {
                if name.trim().is_empty()
                    || name.len() > 128
                    || name.chars().any(char::is_control)
                    || !path.is_absolute()
                    || path.components().any(|part| part == Component::ParentDir)
                {
                    return Err(denied());
                }
                let directory = open_root(&path)?;
                // A bind mount can spell an existing library or its ancestor
                // without a common lexical prefix.
                for other in &roots {
                    if contains(&other.directory, &path)? || contains(&directory, &other.path)? {
                        return Err(denied());
                    }
                }
                roots.push(Root {
                    name,
                    path,
                    role,
                    directory,
                });
            }
        }
        Ok(Self {
            roots: Some(Arc::new(roots)),
        })
    }

    pub(super) fn root(&self, path: &Path, role: Option<LibraryRole>) -> io::Result<&Root> {
        self.roots
            .as_ref()
            .and_then(|roots| {
                roots.iter().find(|root| {
                    role.is_none_or(|role| root.role == role) && path.starts_with(&root.path)
                })
            })
            .ok_or_else(denied)
    }

    fn checked(&self, entry: &LibraryEntry, role: LibraryRole) -> io::Result<File> {
        let file = self.root(&entry.path, Some(role))?.open(&entry.path)?;
        let metadata = file.metadata()?;
        if role != entry.role
            || identity(&metadata) != entry.identity
            || entry.directory != metadata.is_dir()
        {
            return Err(denied());
        }
        if entry.directory {
            directory_access(&file, role == LibraryRole::Output)?;
        } else if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(denied());
        }
        Ok(file)
    }

    pub(super) fn destination(&self, target: &crfty_core::OutputTarget) -> io::Result<()> {
        let crfty_core::OutputTarget::SeparateFolder { directory, .. } = target else {
            return Err(denied());
        };
        let dir = self
            .root(directory, Some(LibraryRole::Output))?
            .open(directory)?;
        directory_access(&dir, true)
    }

    pub(super) fn pin(&self, path: &Path, role: Option<LibraryRole>) -> io::Result<PinnedPath> {
        let file = self.root(path, role)?.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(denied());
        }
        let path = descriptor(&file);
        File::open(&path)?;
        Ok(PinnedPath {
            path,
            _file: Some(file),
            alias: None,
        })
    }

    pub(super) fn pin_parent(&self, path: &Path) -> io::Result<PinnedPath> {
        let parent = path.parent().ok_or_else(denied)?;
        let directory = self.root(parent, Some(LibraryRole::Output))?.open(parent)?;
        directory_access(&directory, true)?;
        let path = descriptor(&directory).join(path.file_name().ok_or_else(denied)?);
        Ok(PinnedPath {
            path,
            _file: Some(directory),
            alias: None,
        })
    }

    pub(super) fn prepare_directory(&self, path: &Path) -> io::Result<bool> {
        let parent = path.parent().ok_or_else(denied)?;
        let root = self.root(parent, Some(LibraryRole::Output))?;
        let mut dir = root.open(&root.path)?;
        let mut current = root.path.clone();
        for part in parent
            .strip_prefix(&root.path)
            .map_err(|_| denied())?
            .components()
        {
            let Component::Normal(name) = part else {
                return Err(denied());
            };
            current.push(name);
            dir = match root.open(&current) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    mkdirat(&dir, name, Mode::RWXU)?;
                    root.open(&current)?
                }
                other => other?,
            };
        }
        directory_access(&dir, true)?;
        match self.pin(path, Some(LibraryRole::Output)) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn list(
        &self,
        role: LibraryRole,
        directory: Option<&LibraryEntry>,
        extensions: &BTreeSet<VideoExtension>,
    ) -> io::Result<Vec<LibraryEntry>> {
        let mut entries = Vec::new();
        let Some(directory) = directory else {
            for root in self
                .roots
                .iter()
                .flat_map(|roots| roots.iter())
                .filter(|root| root.role == role)
            {
                entries.push(LibraryEntry {
                    name: root.name.clone(),
                    directory: true,
                    role,
                    path: root.path.clone(),
                    identity: identity(&root.directory.metadata()?),
                });
            }
            return Ok(entries);
        };
        if !directory.directory {
            return Err(denied());
        }
        let handle = self.checked(directory, role)?;
        for item in fs::read_dir(descriptor(&handle))? {
            let item = item?;
            let name = item.file_name();
            let path = directory.path.join(&name);
            let kind = item.file_type()?;
            if !kind.is_dir()
                && !(role == LibraryRole::Input
                    && kind.is_file()
                    && is_discoverable_video(&path, extensions))
            {
                continue;
            }
            let file = beneath(&handle, Path::new(&name))?;
            let metadata = file.metadata()?;
            if kind.is_dir() != metadata.is_dir()
                || (!kind.is_dir() && (!metadata.is_file() || metadata.nlink() != 1))
            {
                continue;
            }
            entries.push(LibraryEntry {
                name: name
                    .to_string_lossy()
                    .chars()
                    .map(|ch| if ch.is_control() { '�' } else { ch })
                    .collect(),
                directory: kind.is_dir(),
                role,
                path,
                identity: identity(&metadata),
            });
        }
        entries.sort_by(|a, b| b.directory.cmp(&a.directory).then(a.path.cmp(&b.path)));
        Ok(entries)
    }

    pub(crate) fn expand(
        &self,
        source: &LibraryEntry,
        destination: &LibraryEntry,
        extensions: &BTreeSet<VideoExtension>,
    ) -> io::Result<(Vec<ScannedFile>, PathBuf)> {
        if !destination.directory {
            return Err(denied());
        }
        self.checked(destination, LibraryRole::Output)?;
        let mut pending = VecDeque::from([source.clone()]);
        let mut files = Vec::new();
        while let Some(entry) = pending.pop_front() {
            if entry.directory {
                pending.extend(self.list(LibraryRole::Input, Some(&entry), extensions)?);
            } else {
                let file = self.checked(&entry, LibraryRole::Input)?;
                File::open(descriptor(&file))?;
                let identity = media::unix_observation(&file.metadata()?).destructive;
                files.push(ScannedFile {
                    path_hash: Some(media::hash_native_path(&entry.path)?),
                    timestamp_reliability: media::timestamp_reliability(
                        &identity,
                        std::time::SystemTime::now(),
                    ),
                    identity: Some(identity),
                    path: entry.path,
                    source_root: source.directory.then(|| source.path.clone()),
                });
            }
        }
        self.checked(source, LibraryRole::Input)?;
        self.checked(destination, LibraryRole::Output)?;
        Ok((files, destination.path.clone()))
    }
}

fn contains(root: &File, path: &Path) -> io::Result<bool> {
    let id = identity(&root.metadata()?);
    for ancestor in path.ancestors() {
        if identity(&open_root(ancestor)?.metadata()?) == id {
            return Ok(true);
        }
    }
    Ok(false)
}
