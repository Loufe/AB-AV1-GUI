use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, Metadata},
    io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use crfty_core::{FileSystemId, VideoExtension};
use rustix::fs::{
    Access, AtFlags, CWD, Mode, OFlags, ResolveFlags, StatxFlags, accessat, mkdirat, openat2, statx,
};

use super::{Libraries, PinnedPath};
use crate::{
    media,
    scan::{DirectoryContents, ScannedFile, collect_entries, is_discoverable_video},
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

#[derive(Default)]
pub struct LibraryListing {
    pub entries: Vec<LibraryEntry>,
    /// Entries whose lookup failed while reading the directory.
    pub skipped: u32,
}

pub(crate) struct LibraryExpansion {
    pub(crate) files: Vec<ScannedFile>,
    pub(crate) destination: PathBuf,
    pub(crate) skipped: u32,
}

fn warn_skipped(operation: &str, skipped: u32) {
    if skipped != 0 {
        tracing::warn!(operation, skipped, "could not access library entries");
    }
}

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "library access denied")
}

fn identity(metadata: &Metadata) -> FileSystemId {
    media::unix_observation(metadata).destructive.file_id
}

fn mount(file: &File) -> io::Result<u64> {
    let flags = StatxFlags::MNT_ID;
    let stat = statx(file, "", AtFlags::EMPTY_PATH, flags)?;
    if stat.stx_mask & flags.bits() == 0 {
        return Err(io::Error::other("cannot establish library mount identity"));
    }
    Ok(stat.stx_mnt_id)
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
        if directory.metadata()?.mode() & 0o222 == 0 {
            return Err(denied());
        }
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
        if identity(&root.metadata()?) != identity(&self.directory.metadata()?)
            || mount(&root)? != mount(&self.directory)?
        {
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
                // A bind mount may expose a subtree without naming the
                // source's ancestors. Distinct mounts of one device cannot
                // prove disjointness using paths or root inode equality.
                let id = mount(&directory)?;
                for other in &roots {
                    if (directory.metadata()?.dev() == other.directory.metadata()?.dev()
                        && id != mount(&other.directory)?)
                        || contains(&other.directory, &path)?
                        || contains(&directory, &other.path)?
                    {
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

    pub(crate) fn resource(&self, path: &Path) -> io::Result<crfty_core::ResourceIdentity> {
        let root = self.root(path, None)?;
        let mut ancestor = path.parent().ok_or_else(denied)?;
        // A queued subfolder may disappear before another job reserves its
        // output. Only an absent descendant permits climbing to an anchor.
        let parent = loop {
            match root.open(ancestor) {
                Ok(parent) => break parent,
                Err(error) if error.kind() == io::ErrorKind::NotFound && ancestor != root.path => {
                    ancestor = ancestor.parent().ok_or_else(denied)?;
                }
                Err(error) => return Err(error),
            }
        };
        let name = path.strip_prefix(ancestor).map_err(|_| denied())?;
        let object = match beneath(&parent, name) {
            Ok(file) => Some(identity(&file.metadata()?)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(crfty_core::ResourceIdentity {
            parent: identity(&parent.metadata()?),
            name: name.as_os_str().to_owned(),
            object,
        })
    }

    pub(crate) fn check_output(&self, path: &Path, create: bool) -> io::Result<bool> {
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
                    directory_access(&dir, true)?;
                    if !create {
                        return Ok(false);
                    }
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

    pub(crate) fn selected_directory(
        &self,
        entry: &LibraryEntry,
        role: LibraryRole,
    ) -> io::Result<PathBuf> {
        if !entry.directory {
            return Err(denied());
        }
        self.checked(entry, role)?;
        Ok(entry.path.clone())
    }

    pub(crate) fn analysis_directory(
        &self,
        path: &Path,
        extensions: &BTreeSet<VideoExtension>,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<crate::scan::VideoDirectory>, crate::scan::DirectoryReadError> {
        use crate::scan::{DirectoryReadError::Unreadable, VideoDirectory, VideoEntry};
        if cancelled() {
            return Ok(None);
        }
        let role = LibraryRole::Input;
        let handle = self
            .root(path, Some(role))
            .and_then(|root| root.open(path))
            .map_err(Unreadable)?;
        directory_access(&handle, false).map_err(Unreadable)?;
        let Some(contents) =
            Self::children(&handle, path, role, extensions, &cancelled).map_err(Unreadable)?
        else {
            return Ok(None);
        };
        if cancelled() {
            return Ok(None);
        }
        let mut entries: Vec<_> = contents
            .entries
            .into_iter()
            .map(|entry| VideoEntry {
                path: entry.path,
                is_directory: entry.directory,
            })
            .collect();
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        if cancelled() {
            return Ok(None);
        }
        let errors = contents.errors.map(|(first, count)| {
            warn_skipped("discover", count);
            (io::Error::from(first.kind()), count)
        });
        Ok(Some(VideoDirectory { entries, errors }))
    }

    pub(crate) fn list(
        &self,
        role: LibraryRole,
        directory: Option<&LibraryEntry>,
        extensions: &BTreeSet<VideoExtension>,
    ) -> io::Result<LibraryListing> {
        let Some(directory) = directory else {
            let mut listing = LibraryListing::default();
            for root in self
                .roots
                .iter()
                .flat_map(|roots| roots.iter())
                .filter(|root| root.role == role)
            {
                listing.entries.push(LibraryEntry {
                    name: root.name.clone(),
                    directory: true,
                    role,
                    path: root.path.clone(),
                    identity: identity(&root.directory.metadata()?),
                });
            }
            return Ok(listing);
        };
        let listing = self.list_directory(role, directory, extensions)?;
        warn_skipped("browse", listing.skipped);
        Ok(listing)
    }

    fn list_directory(
        &self,
        role: LibraryRole,
        directory: &LibraryEntry,
        extensions: &BTreeSet<VideoExtension>,
    ) -> io::Result<LibraryListing> {
        if !directory.directory {
            return Err(denied());
        }
        let handle = self.checked(directory, role)?;
        let contents = Self::children(&handle, &directory.path, role, extensions, || false)?
            .ok_or(io::ErrorKind::Interrupted)?;
        let mut entries = contents.entries;
        entries.sort_by(|a, b| b.directory.cmp(&a.directory).then(a.path.cmp(&b.path)));
        Ok(LibraryListing {
            entries,
            skipped: contents.errors.map_or(0, |(_, count)| count),
        })
    }

    fn children(
        handle: &File,
        directory: &Path,
        role: LibraryRole,
        extensions: &BTreeSet<VideoExtension>,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Option<DirectoryContents<LibraryEntry>>> {
        let entries = fs::read_dir(descriptor(handle))?;
        Ok(collect_entries(
            entries,
            |item| Self::child(handle, directory, role, extensions, item),
            cancelled,
        ))
    }

    fn child(
        handle: &File,
        directory: &Path,
        role: LibraryRole,
        extensions: &BTreeSet<VideoExtension>,
        item: fs::DirEntry,
    ) -> io::Result<Option<LibraryEntry>> {
        let name = item.file_name();
        let path = directory.join(&name);
        let kind = item.file_type()?;
        if !kind.is_dir()
            && !(role == LibraryRole::Input
                && kind.is_file()
                && is_discoverable_video(&path, extensions))
        {
            return Ok(None);
        }
        let file = beneath(handle, Path::new(&name))?;
        let metadata = file.metadata()?;
        if metadata.nlink() == 0 {
            return Err(io::ErrorKind::NotFound.into());
        }
        if kind.is_dir() != metadata.is_dir() || (!kind.is_dir() && !metadata.is_file()) {
            return Err(denied());
        }
        if !kind.is_dir() && metadata.nlink() != 1 {
            return Ok(None);
        }
        Ok(Some(LibraryEntry {
            name: name
                .to_string_lossy()
                .chars()
                .map(|ch| if ch.is_control() { '�' } else { ch })
                .collect(),
            directory: kind.is_dir(),
            role,
            path,
            identity: identity(&metadata),
        }))
    }

    pub(crate) fn expand(
        &self,
        source: &LibraryEntry,
        destination: &LibraryEntry,
        extensions: &BTreeSet<VideoExtension>,
    ) -> io::Result<LibraryExpansion> {
        if !destination.directory {
            return Err(denied());
        }
        self.checked(destination, LibraryRole::Output)?;
        let mut pending = VecDeque::new();
        let mut files = Vec::new();
        let mut skipped = 0u32;
        let role = LibraryRole::Input;
        if source.directory {
            let listing = self.list_directory(role, source, extensions)?;
            skipped = listing.skipped;
            pending.extend(listing.entries);
        } else {
            files.push(self.scanned_file(source.clone(), None)?);
        }
        while let Some(entry) = pending.pop_front() {
            let result = if entry.directory {
                self.list_directory(role, &entry, extensions)
                    .map(|listing| {
                        skipped = skipped.saturating_add(listing.skipped);
                        pending.extend(listing.entries);
                    })
            } else {
                self.scanned_file(entry, Some(source.path.clone()))
                    .map(|file| files.push(file))
            };
            if result.is_err() {
                skipped = skipped.saturating_add(1);
            }
        }
        warn_skipped("expand", skipped);
        self.checked(source, role)?;
        let destination = self.selected_directory(destination, LibraryRole::Output)?;
        Ok(LibraryExpansion {
            files,
            destination,
            skipped,
        })
    }

    fn scanned_file(
        &self,
        entry: LibraryEntry,
        source_root: Option<PathBuf>,
    ) -> io::Result<ScannedFile> {
        let file = self.checked(&entry, LibraryRole::Input)?;
        let readable = File::open(descriptor(&file))?;
        let metadata = readable.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(denied());
        }
        let identity = media::unix_observation(&metadata).destructive;
        Ok(ScannedFile {
            path_hash: Some(media::hash_native_path(&entry.path)),
            timestamp_reliability: media::timestamp_reliability(
                &identity,
                std::time::SystemTime::now(),
            ),
            identity: Some(identity),
            path: entry.path,
            source_root,
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{job::CancellationSource, output::OutputManager, scan::read_video_directory};
    use crfty_core::{OutputState, Replacement, RunId};
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        process::Command,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn a_child_removed_after_enumeration_counts_as_skipped() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let movie = fixture.path().join("removed.mkv");
        let kept = fixture.path().join("kept.mkv");
        fs::write(&movie, b"fixture")?;
        fs::write(&kept, b"fixture")?;
        let handle = open_root(fixture.path())?;
        let entries = fs::read_dir(descriptor(&handle))?.collect::<io::Result<Vec<_>>>()?;
        fs::remove_file(movie)?;

        let extensions = [VideoExtension::Mkv].into();
        let listing = collect_entries(
            entries.into_iter().map(Ok),
            |entry| {
                Libraries::child(
                    &handle,
                    fixture.path(),
                    LibraryRole::Input,
                    &extensions,
                    entry,
                )
            },
            || false,
        )
        .ok_or("directory collection was cancelled")?;
        assert!(
            listing
                .entries
                .into_iter()
                .map(|entry| entry.path)
                .eq([kept])
        );
        assert!(
            matches!(listing.errors, Some((error, 1)) if error.kind() == io::ErrorKind::NotFound)
        );
        Ok(())
    }

    #[test]
    fn restricted_and_native_discovery_agree_on_entry_filters_and_order() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let nested = root.join("z-folder");
        fs::create_dir(&nested)?;
        for relative in ["a.MKV", "b.mp4", ".b.crfty-71.part.mkv", "nested.txt"] {
            fs::write(root.join(relative), b"fixture")?;
        }
        symlink(root.join("a.MKV"), root.join("video-link.mkv"))?;
        symlink(nested, root.join("folder-link"))?;
        let libraries =
            Libraries::restricted([("Input".into(), root.to_owned())].into(), BTreeMap::new())?;
        let extensions = [VideoExtension::Mkv].into();
        let paths = |contents: crate::scan::VideoDirectory| {
            assert!(contents.errors.is_none());
            contents
                .entries
                .into_iter()
                .map(|entry| (entry.path, entry.is_directory))
                .collect::<Vec<_>>()
        };
        let restricted = libraries
            .analysis_directory(root, &extensions, || false)
            .ok()
            .flatten()
            .ok_or("restricted discovery failed")?;
        let native = read_video_directory(root, &extensions, || false)
            .ok()
            .flatten()
            .ok_or("native discovery failed")?;
        let expected = vec![(root.join("a.MKV"), false), (root.join("z-folder"), true)];
        assert_eq!(paths(restricted), expected);
        assert_eq!(paths(native), expected);
        Ok(())
    }

    #[test]
    fn expansion_skips_unreadable_descendants_but_rejects_selected_folders() -> TestResult {
        let fixture = tempfile::tempdir()?;
        let input = fixture.path().join("input");
        let output = fixture.path().join("output");
        let subfolder = input.join("subfolder");
        let unreadable_path = subfolder.join("unreadable");
        fs::create_dir_all(&unreadable_path)?;
        fs::create_dir(&output)?;
        let kept = input.join("kept.mkv");
        fs::write(&kept, b"fixture")?;
        fs::write(unreadable_path.join("hidden.mkv"), b"fixture")?;
        let libraries = Libraries::restricted(
            [("Input".into(), input)].into(),
            [("Output".into(), output)].into(),
        )?;
        let extensions = [VideoExtension::Mkv].into();
        let source = libraries
            .list(LibraryRole::Input, None, &extensions)?
            .entries
            .into_iter()
            .next()
            .ok_or("input root")?;
        let destination = libraries
            .list(LibraryRole::Output, None, &extensions)?
            .entries
            .into_iter()
            .next()
            .ok_or("output root")?;
        let subfolder_entry = libraries
            .list(LibraryRole::Input, Some(&source), &extensions)?
            .entries
            .into_iter()
            .find(|entry| entry.directory)
            .ok_or("subfolder")?;
        let unreadable_entry = libraries
            .list(LibraryRole::Input, Some(&subfolder_entry), &extensions)?
            .entries
            .into_iter()
            .next()
            .ok_or("unreadable entry")?;

        fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o000))?;
        let permissions_enforced = fs::read_dir(&unreadable_path).is_err();
        let partial = libraries.expand(&source, &destination, &extensions);
        let only_skipped = libraries.expand(&subfolder_entry, &destination, &extensions);
        let denied_expansion = libraries.expand(&unreadable_entry, &destination, &extensions);
        let denied_listing =
            libraries.list(LibraryRole::Input, Some(&unreadable_entry), &extensions);
        fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o700))?;
        if permissions_enforced {
            let partial = partial?;
            assert_eq!(partial.skipped, 1);
            assert!(partial.files.into_iter().map(|file| file.path).eq([kept]));
            let only_skipped = only_skipped?;
            assert_eq!(only_skipped.skipped, 1);
            assert!(only_skipped.files.is_empty());
            assert!(
                matches!(denied_expansion, Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
            );
            assert!(
                matches!(denied_listing, Err(error) if error.kind() == io::ErrorKind::PermissionDenied)
            );
        }
        Ok(())
    }

    #[test]
    fn cancelled_library_discovery_discards_the_directory_snapshot() -> TestResult {
        use std::cell::Cell;

        let fixture = tempfile::tempdir()?;
        let input = fixture.path().join("input");
        let output = fixture.path().join("output");
        fs::create_dir(&input)?;
        fs::create_dir(&output)?;
        fs::write(input.join("movie.mkv"), b"fixture")?;
        let libraries = Libraries::restricted(
            [("Input".into(), input.clone())].into(),
            [("Output".into(), output)].into(),
        )?;
        let extensions = [VideoExtension::Mkv].into();
        let checked = Cell::new(0);
        let cancelled = libraries.analysis_directory(&input, &extensions, || {
            let check = checked.get() + 1;
            checked.set(check);
            check == 2
        });
        assert!(matches!(cancelled, Ok(None)));
        assert_eq!(checked.get(), 2);
        let cancelled = libraries.analysis_directory(&input.join("missing"), &extensions, || true);
        assert!(matches!(cancelled, Ok(None)));
        Ok(())
    }

    #[test]
    fn reject_aliases_and_escape_before_creating_directories() -> TestResult {
        let root = tempfile::tempdir()?;
        let input = root.path().join("input");
        let output = root.path().join("output");
        let outside = root.path().join("outside");
        fs::create_dir_all(input.join("nested"))?;
        fs::create_dir(&output)?;
        fs::create_dir(&outside)?;
        symlink(&outside, output.join("link"))?;
        let make = |target| {
            Libraries::restricted(
                [("Input".into(), input.clone())].into(),
                [("Output".into(), target)].into(),
            )
        };
        for alias in [
            input.clone(),
            input.join("nested"),
            root.path().to_owned(),
            output.join("link"),
        ] {
            assert!(make(alias).is_err());
        }
        let restricted = make(output.clone())?;
        assert!(restricted.prepare_output(&input.join("bad.mkv")).is_err());
        assert!(
            restricted
                .prepare_output(&output.join("../outside/bad.mkv"))
                .is_err()
        );
        let escape = output.join("link/new/bad.mkv");
        let missing = restricted.resource(&input.join("gone/series/clip.mkv"))?;
        assert_eq!(missing.name, "gone/series/clip.mkv");
        assert_eq!(missing.object, None);
        assert!(restricted.resource(&escape).is_err());
        assert!(restricted.check_output(&escape, false).is_err());
        assert!(restricted.prepare_output(&escape).is_err());
        assert_eq!(fs::read_dir(outside)?.count(), 0);
        Ok(())
    }

    #[test]
    fn tool_reopens_pinned_files_after_directory_swaps_and_recovery_refuses_links() -> TestResult {
        let root = tempfile::tempdir()?;
        let input = root.path().join("source");
        let output = root.path().join("destination");
        let outside = root.path().join("outside");
        fs::create_dir_all(input.join("folder"))?;
        fs::create_dir(&output)?;
        fs::create_dir(&outside)?;
        let source = input.join("folder/movie.mp4");
        let final_path = output.join("folder/movie.mkv");
        fs::write(&source, b"chosen movie")?;
        fs::write(outside.join("movie.mp4"), b"wrong input")?;
        let libraries = Libraries::restricted(
            [("Input".into(), input.clone())].into(),
            [("Output".into(), output.clone())].into(),
        )?;
        assert!(!libraries.check_output(&final_path, false)?);
        assert!(!output.join("folder").exists());
        assert!(!libraries.prepare_output(&final_path)?);
        let manager =
            OutputManager::for_media(None, CancellationSource::new().token(), libraries.clone());
        let mut transaction = manager.plan(
            RunId(1),
            &source,
            &final_path,
            Replacement::KeepOriginal,
            false,
        )?;
        transaction.state = OutputState::StagingCreated {
            initial: manager.create_staging(&transaction)?,
        };
        let stage = transaction.staging.file_name().ok_or("staging name")?;
        fs::write(outside.join(stage), b"unrelated")?;
        let pinned_input = libraries.tool_input(&source)?;
        let pinned_stage = libraries.tool_output(&transaction)?;
        for tree in [&input, &output] {
            fs::rename(tree.join("folder"), tree.join("moved"))?;
            symlink(&outside, tree.join("folder"))?;
        }
        let status = Command::new("sh")
            .args(["-c", r#"cat "$1" > "$2""#, "fixture"])
            .arg(&pinned_input.path)
            .arg(&pinned_stage.path)
            .status()?;
        assert!(status.success());
        assert_eq!(fs::read(output.join("moved").join(stage))?, b"chosen movie");
        assert_eq!(fs::read(outside.join(stage))?, b"unrelated");
        assert!(libraries.tool_input(&source).is_err());
        assert!(libraries.tool_output(&transaction).is_err());
        assert!(manager.recover_once(&transaction).is_err());
        assert!(libraries.resource(&source).is_err());
        Ok(())
    }
}
