//! Engine-owned structured logging: a reconfigurable file/stderr sink with
//! privacy scrubbing applied inside the write path.
//!
//! Initialized by the shell before any durable-state work. The
//! subscriber layers never change after [`init`]; everything a settings
//! change can alter — the anonymization toggle, the configured-folder
//! placeholders, the log folder — lives behind one shared [`LogControl`].
//! [`reconfigure`] applies privacy changes before attempting a folder
//! switch. Scrubbing happens inside the write path, and a failed folder
//! switch keeps the old sink.
//!
//! A scrub pins the directory while it rewrites old launches. Appends need
//! to wait only for the active launch and its rotation set. Stderr only
//! needs the sink state lock.
//! Tracing re-enters this sink, so report internal failures directly to
//! stderr or emit events after releasing all locks.

mod rolling;

use std::{
    borrow::Cow,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

use crfty_core::Settings;
use tracing_subscriber::{
    Layer,
    filter::{LevelFilter, Targets},
    fmt::{self, MakeWriter},
    layer::SubscriberExt,
};

use crate::redaction::PathScrubber;
use rolling::{FILE_CAP_BYTES, launch_file_name, launch_key, prune_selection, rotation_plan};

static CONTROL: OnceLock<Arc<LogControl>> = OnceLock::new();

/// Result of a retroactive log scrub, counted per file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrubOutcome {
    pub total: u32,
    pub modified: u32,
    pub failed: u32,
}

struct LogControl {
    /// Lock order is maintenance, file operations, then state. Ordinary
    /// appends skip maintenance because rotation only touches this launch.
    maintenance: Mutex<()>,
    file_operations: Mutex<()>,
    state: Mutex<SinkState>,
}

struct SinkState {
    scrub_enabled: bool,
    scrubber: PathScrubber,
    /// `<data_dir>/logs`, used whenever no custom folder is configured or
    /// the custom folder is unusable.
    default_dir: PathBuf,
    active_dir: PathBuf,
    base_name: String,
    file: Option<fs::File>,
    written: u64,
    write_error_reported: bool,
}

impl LogControl {
    fn lock_maintenance(&self) -> MutexGuard<'_, ()> {
        self.maintenance
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_file_operations(&self) -> MutexGuard<'_, ()> {
        self.file_operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock(&self) -> MutexGuard<'_, SinkState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Scrubs (when enabled) and writes one line to the target sink.
    fn write_line(&self, target: SinkTarget, line: &str) {
        match target {
            SinkTarget::Stderr => {
                let rendered = self.lock().render_line(line);
                let mut stderr = io::stderr().lock();
                let _ = writeln!(stderr, "{rendered}");
            }
            SinkTarget::File => {
                let _files = self.lock_file_operations();
                let mut state = self.lock();
                let rendered = state.render_line(line);
                write_file_line(&mut state, &rendered);
            }
        }
    }

    fn reconfigure(&self, settings: &Settings) -> io::Result<Option<PathBuf>> {
        let target = {
            let mut state = self.lock();
            state.scrub_enabled = settings.privacy.anonymize_logs;
            state.scrubber.set_configured_folders(
                settings.last_input_folder.as_deref(),
                settings.output.separate_folder.as_deref(),
            );
            let target = settings.log_folder.as_deref().unwrap_or(&state.default_dir);
            if state.active_dir == target {
                return Ok(None);
            }
            target.to_path_buf()
        };
        let _maintenance = self.lock_maintenance();
        let _files = self.lock_file_operations();
        let base_name = launch_file_name(unix_now_seconds());
        fs::create_dir_all(&target)?;
        let (file, written) = open_append(&target.join(&base_name))?;
        let mut state = self.lock();
        let previous = std::mem::replace(&mut state.active_dir, target);
        state.base_name = base_name;
        state.file = Some(file);
        state.written = written;
        state.write_error_reported = false;
        Ok(Some(previous))
    }
}

impl SinkState {
    fn render_line<'line>(&self, line: &'line str) -> Cow<'line, str> {
        if self.scrub_enabled {
            self.scrubber.scrub_line(line)
        } else {
            Cow::Borrowed(line)
        }
    }
}

fn write_file_line(state: &mut SinkState, line: &str) {
    if state.file.is_none() {
        return;
    }
    let pending = line.len() as u64 + 1;
    if state.written + pending > FILE_CAP_BYTES {
        rotate(state);
    }
    let Some(file) = state.file.as_mut() else {
        return;
    };
    let result = file
        .write_all(line.as_bytes())
        .and_then(|()| file.write_all(b"\n"));
    match result {
        Ok(()) => state.written += pending,
        Err(error) => {
            // The sink is what tracing writes into; report the loss directly
            // to stderr, once, and keep the app running: logging must
            // never abort work.
            state.file = None;
            if !state.write_error_reported {
                state.write_error_reported = true;
                eprintln!("log file write failed; continuing without a log file: {error}");
            }
        }
    }
}

/// Executes the rename cascade and reopens a fresh base file. Failures leave
/// the sink fileless rather than panicking; the next launch starts clean.
fn rotate(state: &mut SinkState) {
    state.file = None;
    let plan = rotation_plan(&state.active_dir, &state.base_name);
    if let Err(error) = fs::remove_file(&plan.discard)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("failed to discard oldest rolled log: {error}");
    }
    for (from, to) in &plan.renames {
        if let Err(error) = fs::rename(from, to)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("failed to roll log file: {error}");
        }
    }
    match open_append(&state.active_dir.join(&state.base_name)) {
        Ok((file, written)) => {
            state.file = Some(file);
            state.written = written;
        }
        Err(error) => {
            if !state.write_error_reported {
                state.write_error_reported = true;
                eprintln!("failed to reopen log file after rotation: {error}");
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SinkTarget {
    File,
    Stderr,
}

#[derive(Clone)]
struct SinkMakeWriter {
    control: Arc<LogControl>,
    target: SinkTarget,
}

impl<'a> MakeWriter<'a> for SinkMakeWriter {
    type Writer = LineBuffer;

    fn make_writer(&'a self) -> Self::Writer {
        LineBuffer {
            control: Arc::clone(&self.control),
            target: self.target,
            buffer: Vec::new(),
        }
    }
}

/// Buffers formatted event bytes and hands complete lines to the control, so
/// scrubbing always sees whole lines.
struct LineBuffer {
    control: Arc<LogControl>,
    target: SinkTarget,
    buffer: Vec<u8>,
}

impl LineBuffer {
    fn drain_complete_lines(&mut self) {
        while let Some(position) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let mut line: Vec<u8> = self.buffer.drain(..=position).collect();
            line.pop();
            let text = String::from_utf8_lossy(&line);
            self.control.write_line(self.target, &text);
        }
    }
}

impl io::Write for LineBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.drain_complete_lines();
        Ok(())
    }
}

impl Drop for LineBuffer {
    fn drop(&mut self) {
        self.drain_complete_lines();
        if !self.buffer.is_empty() {
            let text = String::from_utf8_lossy(&self.buffer).into_owned();
            self.control.write_line(self.target, &text);
        }
    }
}

/// Starts logging from Settings loaded under the data-directory lock.
pub(crate) fn init(default_log_dir: &Path, settings: &Settings) {
    if CONTROL.get().is_some() {
        return;
    }
    let mut scrubber = PathScrubber::new(cfg!(windows));
    scrubber.set_configured_folders(
        settings.last_input_folder.as_deref(),
        settings.output.separate_folder.as_deref(),
    );
    let mut notes: Vec<String> = Vec::new();
    let active_dir = resolve_directory(default_log_dir, settings.log_folder.as_deref(), &mut notes);
    let base_name = launch_file_name(unix_now_seconds());
    let (file, written) = match open_append(&active_dir.join(&base_name)) {
        Ok((file, written)) => (Some(file), written),
        Err(error) => {
            notes.push(format!(
                "failed to open a log file; continuing on stderr only: {error}"
            ));
            (None, 0)
        }
    };
    let control = Arc::new(LogControl {
        maintenance: Mutex::new(()),
        file_operations: Mutex::new(()),
        state: Mutex::new(SinkState {
            scrub_enabled: settings.privacy.anonymize_logs,
            scrubber,
            default_dir: default_log_dir.to_path_buf(),
            active_dir: active_dir.clone(),
            base_name,
            file,
            written,
            write_error_reported: false,
        }),
    });
    if CONTROL.set(Arc::clone(&control)).is_err() {
        return;
    }
    let file_targets = Targets::new()
        .with_default(LevelFilter::INFO)
        .with_target("crfty", LevelFilter::DEBUG);
    // Layers emit in registration order. Write to stderr before a file
    // operation can make the emitting thread wait.
    let subscriber = tracing_subscriber::registry()
        .with(
            fmt::layer()
                .with_ansi(false)
                .with_writer(SinkMakeWriter {
                    control: Arc::clone(&control),
                    target: SinkTarget::Stderr,
                })
                .with_filter(LevelFilter::INFO),
        )
        .with(
            fmt::layer()
                .with_ansi(false)
                .with_writer(SinkMakeWriter {
                    control: Arc::clone(&control),
                    target: SinkTarget::File,
                })
                .with_filter(file_targets),
        );
    // A pre-installed subscriber (tests) keeps ownership; the sink still
    // serves reconfigure and scrub.
    let _ = tracing::subscriber::set_global_default(subscriber);
    for note in notes {
        tracing::warn!("{note}");
    }
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        directory = ?active_dir,
        "logging started"
    );
    prune_old_launches(&control, &active_dir);
}

/// Applies changed privacy/log-folder settings to the live sink. A folder
/// switch opens the new file first and only then swaps, so a failure keeps
/// the current sink (the acceptance rule: switching can never lose it).
pub(crate) fn reconfigure(settings: &Settings) {
    let Some(control) = CONTROL.get() else {
        return;
    };
    match control.reconfigure(settings) {
        Ok(Some(previous)) => {
            tracing::info!(previous = ?previous, "log folder switched");
        }
        Ok(None) => {}
        Err(error) => {
            tracing::error!("failed to switch log folder; keeping the current one: {error}");
        }
    }
}

/// Masks recognized paths in CRFty logs in the active log folder, regardless
/// of the live toggle. The active file reopens before older launches are scrubbed.
pub fn scrub_log_files() -> Result<ScrubOutcome, String> {
    let Some(control) = CONTROL.get() else {
        return Err("logging is not initialized".to_owned());
    };
    scrub_logs(control).inspect_err(|error| tracing::warn!(%error, "Log scrub failed"))
}

fn scrub_logs(control: &LogControl) -> Result<ScrubOutcome, String> {
    scrub_logs_with(control, scrub_one_file)
}

fn scrub_logs_with(
    control: &LogControl,
    mut scrub_file: impl FnMut(&Path, &PathScrubber) -> io::Result<bool>,
) -> Result<ScrubOutcome, String> {
    let maintenance = control.lock_maintenance();
    let files = control.lock_file_operations();
    let (active_dir, active_path, scrubber) = {
        let state = control.lock();
        (
            state.active_dir.clone(),
            state.active_dir.join(&state.base_name),
            state.scrubber.clone(),
        )
    };
    let paths = log_files_in(&active_dir)
        .map_err(|error| format!("Could not list the log folder: {error}"))?;
    control.lock().file = None;
    let mut outcome = ScrubOutcome {
        total: 0,
        modified: 0,
        failed: 0,
    };
    let mut first_failure = None;
    fn key(path: &Path) -> Option<&str> {
        path.file_name()?.to_str().and_then(launch_key)
    }
    let active = key(&active_path);
    let (current, archived): (Vec<_>, Vec<_>) =
        paths.into_iter().partition(|path| key(path) == active);
    let mut scrub = |path: PathBuf| {
        outcome.total += 1;
        match scrub_file(&path, &scrubber) {
            Ok(true) => outcome.modified += 1,
            Ok(false) => {}
            Err(error) => {
                outcome.failed += 1;
                first_failure
                    .get_or_insert((path.file_name().map(std::ffi::OsStr::to_owned), error));
            }
        }
    };
    current.into_iter().for_each(&mut scrub);
    let reopened = match open_append(&active_path) {
        Ok((file, written)) => {
            let mut state = control.lock();
            state.file = Some(file);
            state.written = written;
            state.write_error_reported = false;
            Ok(())
        }
        Err(error) => Err(format!("Could not reopen the active log: {error}")),
    };
    drop(files);
    archived.into_iter().for_each(scrub);
    drop(maintenance);
    if let Some((name, error)) = first_failure {
        tracing::warn!(failed = outcome.failed, first_file = ?name, %error, "Could not scrub log files");
    }
    tracing::info!(
        total = outcome.total,
        modified = outcome.modified,
        failed = outcome.failed,
        "log scrub file counts"
    );
    reopened.map(|()| outcome)
}

/// Scrubs one file; `Ok(true)` when the content changed and was atomically
/// replaced.
fn scrub_one_file(path: &Path, scrubber: &PathScrubber) -> Result<bool, io::Error> {
    let text = fs::read_to_string(path)?;
    let scrubbed = scrub_text(&text, scrubber);
    if scrubbed == text {
        return Ok(false);
    }
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(scrubbed.as_bytes())?;
    temporary.as_file_mut().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(true)
}

/// Scrubs a whole file body line by line, preserving original line endings.
fn scrub_text(text: &str, scrubber: &PathScrubber) -> String {
    let mut output = String::with_capacity(text.len());
    for segment in text.split_inclusive('\n') {
        let body = segment.trim_end_matches(['\r', '\n']);
        let ending = segment.get(body.len()..).unwrap_or("");
        output.push_str(&scrubber.scrub_line(body));
        output.push_str(ending);
    }
    output
}

fn resolve_directory(
    default_dir: &Path,
    configured: Option<&Path>,
    notes: &mut Vec<String>,
) -> PathBuf {
    if let Some(configured) = configured {
        match fs::create_dir_all(configured) {
            Ok(()) => return configured.to_path_buf(),
            Err(error) => notes.push(format!(
                "configured log folder is unusable, falling back to the default: {error}"
            )),
        }
    }
    if let Err(error) = fs::create_dir_all(default_dir) {
        notes.push(format!("failed to create the log folder: {error}"));
    }
    default_dir.to_path_buf()
}

/// Opens (creating if needed) a log file for appending and reports its
/// current length so the rotation budget includes pre-existing content.
fn open_append(path: &Path) -> Result<(fs::File, u64), io::Error> {
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let written = file.metadata()?.len();
    Ok((file, written))
}

fn log_files_in(directory: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_name().to_str().and_then(launch_key).is_some() && entry.file_type()?.is_file()
        {
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn prune_old_launches(control: &LogControl, directory: &Path) {
    let maintenance = control.lock_maintenance();
    let files = control.lock_file_operations();
    let paths = match log_files_in(directory) {
        Ok(paths) => paths,
        Err(error) => {
            drop(files);
            drop(maintenance);
            tracing::warn!(%error, "Could not list older log files for pruning");
            return;
        }
    };
    let names: Vec<String> = paths
        .iter()
        .filter_map(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    let deletions = prune_selection(&names);
    if deletions.is_empty() {
        return;
    }
    let mut removed = 0u32;
    let mut failures = Vec::new();
    for name in &deletions {
        match fs::remove_file(directory.join(name)) {
            Ok(()) => removed += 1,
            Err(error) => failures.push(error),
        }
    }
    drop(files);
    drop(maintenance);
    for error in failures {
        tracing::warn!("failed to prune old log file: {error}");
    }
    tracing::debug!(removed, "pruned old launch logs");
}

fn unix_now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// A process without local queue settings always masks paths.
pub fn init_masked(directory: &Path) {
    let mut settings = Settings::default();
    settings.privacy.anonymize_logs = true;
    init(directory, &settings);
}

#[cfg(test)]
mod tests {
    use std::{
        fs, io,
        path::Path,
        sync::{Arc, Mutex, mpsc},
        thread,
        time::Duration,
    };

    use tempfile::tempdir;

    use crate::redaction::PathScrubber;

    use super::{
        LogControl, ScrubOutcome, Settings, SinkMakeWriter, SinkState, SinkTarget,
        launch_file_name, open_append, rolling::rolled_file_name, scrub_logs, scrub_logs_with,
        scrub_one_file, scrub_text,
    };

    fn log_control(directory: &Path) -> std::io::Result<LogControl> {
        let base_name = launch_file_name(0);
        let (file, written) = open_append(&directory.join(&base_name))?;
        Ok(LogControl {
            maintenance: Mutex::new(()),
            file_operations: Mutex::new(()),
            state: Mutex::new(SinkState {
                scrub_enabled: true,
                scrubber: PathScrubber::new(false),
                default_dir: directory.to_path_buf(),
                active_dir: directory.to_path_buf(),
                base_name,
                file: Some(file),
                written,
                write_error_reported: false,
            }),
        })
    }

    #[test]
    fn failed_folder_switch_keeps_appending_with_the_new_privacy_setting() -> io::Result<()> {
        let root = tempdir()?;
        let control = log_control(root.path())?;
        let original_active = root.path().join(launch_file_name(0));
        let blocked = root.path().join("blocked");
        fs::write(&blocked, b"not a directory")?;
        control.lock().scrub_enabled = false;
        control.write_line(SinkTarget::File, "initial line");

        let mut settings = Settings {
            log_folder: Some(blocked.clone()),
            ..Settings::default()
        };
        settings.privacy.anonymize_logs = true;
        assert!(control.reconfigure(&settings).is_err());
        control.write_line(SinkTarget::File, "queued /mnt/media/sample.mkv");

        fs::remove_file(&blocked)?;
        assert_eq!(
            control.reconfigure(&settings)?,
            Some(root.path().to_path_buf())
        );
        control.write_line(SinkTarget::File, "after switch");

        assert_eq!(
            fs::read_to_string(original_active)?,
            "initial line\nqueued folder_d5127c96b35c/file_8d5a8c8c9e18.mkv\n"
        );
        assert_eq!(
            fs::read_to_string(blocked.join(&control.lock().base_name))?,
            "after switch\n"
        );
        Ok(())
    }

    #[test]
    fn reopened_log_rotates_only_when_the_next_line_exceeds_the_cap() -> std::io::Result<()> {
        let directory = tempdir()?;
        let base_name = launch_file_name(0);
        let active = directory.path().join(&base_name);
        let rolled = directory.path().join(rolled_file_name(&base_name, 1));
        let last_line = "é";
        let remaining = last_line.len() as u64 + 1;
        fs::File::create(&active)?.set_len(super::FILE_CAP_BYTES - remaining)?;

        let control = log_control(directory.path())?;
        control.write_line(SinkTarget::File, last_line);
        assert_eq!(fs::metadata(&active)?.len(), super::FILE_CAP_BYTES);
        assert!(!rolled.try_exists()?);

        control.write_line(SinkTarget::File, "next");
        assert_eq!(fs::metadata(rolled)?.len(), super::FILE_CAP_BYTES);
        assert_eq!(fs::read(active)?, b"next\n");
        Ok(())
    }

    #[test]
    fn formatted_path_is_masked_in_live_writes_and_existing_log_scrubs() -> std::io::Result<()> {
        let directory = tempdir()?;
        let control = Arc::new(log_control(directory.path())?);
        let active = directory.path().join(&control.lock().base_name);
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(SinkMakeWriter {
                control: Arc::clone(&control),
                target: SinkTarget::File,
            })
            .finish();
        let dispatch = tracing::Dispatch::new(subscriber);
        let path = Path::new("/synthetic-root/Example Folder/my film 2024.mkv");
        let emit = || {
            tracing::dispatcher::with_default(&dispatch, || {
                tracing::warn!(?path, "synthetic path warning");
            });
        };

        control.lock().scrub_enabled = false;
        emit();
        assert!(fs::read_to_string(&active)?.contains("Example Folder/my film 2024.mkv"));
        assert_eq!(
            scrub_logs(&control)
                .map_err(std::io::Error::other)?
                .modified,
            1
        );
        control.lock().scrub_enabled = true;
        emit();

        let scrubbed = fs::read_to_string(active)?;
        assert_eq!(scrubbed.matches("synthetic path warning").count(), 2);
        assert_eq!(scrubbed.matches("file_61e6dc28cb20.mkv").count(), 2);
        for private_fragment in ["synthetic-root", "Example Folder", "my film 2024"] {
            assert!(!scrubbed.contains(private_fragment));
        }
        assert_eq!(
            scrub_logs(&control)
                .map_err(std::io::Error::other)?
                .modified,
            0
        );
        Ok(())
    }

    #[test]
    fn scrub_limits_rewrites_to_crfty_logs_and_reports_partial_failure() -> std::io::Result<()> {
        let directory = tempdir()?;
        let control = log_control(directory.path())?;
        let base_name = control.lock().base_name.clone();
        let rolled = directory.path().join(rolled_file_name(&base_name, 1));
        let damaged = directory.path().join(rolled_file_name(&base_name, 2));
        let unrelated = directory.path().join("crfty_notes.log");
        let line = "queued /mnt/media/sample.mkv\n";
        fs::write(&rolled, line)?;
        fs::write(&damaged, b"invalid UTF-8: \xff")?;
        fs::write(&unrelated, line)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            &unrelated,
            directory.path().join(rolled_file_name(&base_name, 3)),
        )?;

        assert_eq!(
            scrub_logs(&control).map_err(std::io::Error::other)?,
            ScrubOutcome {
                total: 3,
                modified: 1,
                failed: 1
            },
        );
        assert_eq!(
            fs::read_to_string(rolled)?,
            "queued folder_d5127c96b35c/file_8d5a8c8c9e18.mkv\n"
        );
        assert_eq!(fs::read(damaged)?, b"invalid UTF-8: \xff");
        assert_eq!(fs::read_to_string(unrelated)?, line);
        Ok(())
    }

    #[test]
    fn scrub_keeps_stderr_live_and_appends_waiting_lines_after_reopening() -> io::Result<()> {
        const TIMEOUT: Duration = Duration::from_secs(5);

        let directory = tempdir()?;
        let control = &log_control(directory.path())?;
        let active = directory.path().join(launch_file_name(0));
        control.lock().scrub_enabled = false;
        control.write_line(SinkTarget::File, "before scrub /mnt/media/sample.mkv");

        thread::scope(|scope| -> io::Result<()> {
            let (scrub_started, started) = mpsc::channel();
            let (resume, scrub_resume) = mpsc::channel();
            let scrub = scope.spawn(move || {
                scrub_logs_with(control, |path, scrubber| {
                    scrub_started.send(()).map_err(io::Error::other)?;
                    scrub_resume
                        .recv_timeout(TIMEOUT)
                        .map_err(io::Error::other)?;
                    scrub_one_file(path, scrubber)
                })
                .map_err(io::Error::other)
            });
            started.recv_timeout(TIMEOUT).map_err(io::Error::other)?;

            let (stderr_finished, stderr_done) = mpsc::channel();
            scope.spawn(move || {
                let mut settings = Settings::default();
                settings.privacy.anonymize_logs = true;
                let reconfigured = control.reconfigure(&settings);
                control.write_line(
                    SinkTarget::Stderr,
                    "concurrent stderr event /mnt/media/sample.mkv",
                );
                let _ = stderr_finished.send(reconfigured);
            });
            let stderr_ready = stderr_done.recv_timeout(TIMEOUT);
            let (write_started, writing) = mpsc::channel();
            let file_write = scope.spawn(move || {
                let _ = write_started.send(());
                control.write_line(SinkTarget::File, "during scrub /mnt/media/sample.mkv");
            });
            let writer_ready = writing.recv_timeout(TIMEOUT);
            let files_paused = control.file_operations.try_lock().is_err();
            resume.send(()).map_err(io::Error::other)?;

            let outcome = scrub
                .join()
                .map_err(|_| io::Error::other("scrub test thread panicked"))??;
            file_write
                .join()
                .map_err(|_| io::Error::other("write test thread panicked"))?;
            assert_eq!(stderr_ready.map_err(io::Error::other)??, None);
            writer_ready.map_err(io::Error::other)?;
            assert!(files_paused);
            assert_eq!(
                outcome,
                ScrubOutcome {
                    total: 1,
                    modified: 1,
                    failed: 0,
                }
            );
            Ok(())
        })?;

        assert_eq!(
            fs::read_to_string(active)?,
            concat!(
                "before scrub folder_d5127c96b35c/file_8d5a8c8c9e18.mkv\n",
                "during scrub folder_d5127c96b35c/file_8d5a8c8c9e18.mkv\n",
            )
        );
        Ok(())
    }

    #[test]
    fn archived_scrub_allows_appends_but_excludes_folder_switches() -> io::Result<()> {
        let directory = tempdir()?;
        let control = log_control(directory.path())?;
        let active = directory.path().join(launch_file_name(0));
        let rolled = directory
            .path()
            .join(rolled_file_name(&launch_file_name(0), 1));
        let archive = directory.path().join(launch_file_name(1));
        fs::write(&rolled, "rolled")?;
        fs::write(&archive, "archived")?;
        let result = scrub_logs_with(&control, |path, scrubber| {
            assert!(control.maintenance.try_lock().is_err());
            if path == archive {
                assert!(control.file_operations.try_lock().is_ok());
                control.write_line(SinkTarget::File, "while scrubbing archive");
            } else {
                assert!(control.file_operations.try_lock().is_err());
            }
            scrub_one_file(path, scrubber)
        })
        .map_err(io::Error::other)?;
        assert_eq!(result.total, 3);
        assert_eq!(fs::read_to_string(active)?, "while scrubbing archive\n");
        Ok(())
    }

    #[test]
    fn scrub_reports_a_lost_log_folder_and_keeps_the_open_sink() -> std::io::Result<()> {
        let root = tempdir()?;
        let control = log_control(root.path())?;
        control.lock().active_dir = root.path().join("missing");
        assert!(
            matches!(scrub_logs(&control), Err(error) if error.starts_with("Could not list the log folder"))
        );
        assert!(control.lock().file.is_some());
        Ok(())
    }

    #[test]
    fn scrub_reports_a_failed_reopen_after_successful_file_rewrites() -> std::io::Result<()> {
        let root = tempdir()?;
        let control = log_control(root.path())?;
        let log = root.path().join(launch_file_name(1));
        std::fs::write(&log, "queued /mnt/media/sample.mkv\n")?;
        control.lock().base_name = "missing/crfty_test.log".to_owned();

        assert!(
            matches!(scrub_logs(&control), Err(error) if error.starts_with("Could not reopen the active log"))
        );
        assert_eq!(
            std::fs::read_to_string(log)?,
            "queued folder_d5127c96b35c/file_8d5a8c8c9e18.mkv\n"
        );
        assert!(control.lock().file.is_none());
        assert!(
            matches!(scrub_logs(&control), Err(error) if error.starts_with("Could not reopen the active log"))
        );
        std::fs::create_dir(root.path().join("missing"))?;
        assert!(scrub_logs(&control).is_ok());
        assert!(control.lock().file.is_some());
        Ok(())
    }

    #[test]
    fn scrub_text_preserves_line_endings() {
        let scrubber = PathScrubber::new(false);
        let text = "probing /mnt/media/sample.mkv\r\nplain line\nno trailing newline";
        let scrubbed = scrub_text(text, &scrubber);
        assert_eq!(
            scrubbed,
            "probing folder_d5127c96b35c/file_8d5a8c8c9e18.mkv\r\nplain line\nno trailing newline"
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn scrub_one_file_rewrites_only_when_content_changes() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("crfty_test.log");
        std::fs::write(&path, "queued /mnt/media/sample.mkv\n").expect("fixture log");
        let scrubber = PathScrubber::new(false);
        assert!(scrub_one_file(&path, &scrubber).expect("first scrub"));
        let scrubbed = std::fs::read_to_string(&path).expect("scrubbed content");
        assert_eq!(
            scrubbed,
            "queued folder_d5127c96b35c/file_8d5a8c8c9e18.mkv\n"
        );
        // Second pass: idempotent, no rewrite.
        assert!(!scrub_one_file(&path, &scrubber).expect("second scrub"));
    }
}
