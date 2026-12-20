//! Display values and the controller commands exposed by the HTTP service.

use crfty_core::{
    AnalysisDisplayText, AnalysisRowId, AnalysisRowStatus, AnalysisScanFailure, AnalysisSelection,
    Operation, VideoMeta,
    queue_projection::{AddSummary, QueuePage},
};
use crfty_engine::{
    history_store::{Direction, Order},
    libraries::LibraryRole,
};
use serde::{Deserialize, Serialize};

#[cfg(test)]
mod tests;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    View {
        offset: u64,
    },
    Browse {
        role: LibraryRole,
        directory: Option<FileRef>,
        offset: u64,
    },
    Add {
        source: FileRef,
        destination: FileRef,
    },
    Discover {
        source: FileRef,
    },
    Analysis {
        offset: u64,
    },
    BasicScan {
        generation: String,
        selection: AnalysisSelection,
    },
    CancelScan {
        generation: String,
    },
    Enqueue {
        generation: String,
        selection: AnalysisSelection,
        operation: Operation,
        destination: Option<FileRef>,
    },
    Edit(QueueEdit),
    History {
        cursor: Option<HistoryCursor>,
        filter: HistoryFilter,
    },
    Statistics {
        utc_offset_minutes: i32,
    },
    Settings,
    SaveSettings(ServerSettings),
    Start,
    Drain,
    CancelRun {
        run_id: crfty_core::RunId,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    Analysis(Option<AnalysisPage>),
    History(HistoryPage),
    Statistics {
        native: Box<crfty_core::StatisticsPayload>,
        imported: Option<Box<crfty_core::StatisticsPayload>>,
    },
    Settings(ServerSettings),
    View(QueueView),
    Listing(Listing),
    Added(AddSummary),
    FileError(FileError),
    Accepted,
    Rejected,
    /// The server could not read stored data. Its log records the cause.
    Unavailable,
    Unknown,
}

/// A queue page with the server connection and file-add status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueView {
    /// The same per-host namespace that scopes Analysis generations.
    pub namespace: String,
    pub revisions: crfty_engine::driver::read_model::ReportRevisions,
    #[serde(flatten)]
    pub queue: QueuePage,
    pub health: Health,
    /// The latest server file add. A server restart forgets it.
    pub add: Option<AddStatus>,
}

/// The server accepts one file add at a time and expands it after replying.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddStatus {
    Running,
    Finished(AddOutcome),
}

/// The possible terminal results of a server file add.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddOutcome {
    Added(AddSummary),
    FileError(FileError),
    Rejected,
    Unknown,
}

/// Connection state with engine diagnostics removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Starting,
    Ready,
    Reconnecting,
    Degraded,
    Unavailable,
}

/// An opaque reference to a native path retained by the host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef(pub String);

/// A library entry with a display name and opaque reference in place of its native path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub id: FileRef,
    pub directory: bool,
}

/// A page of path-free library entries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub offset: u64,
    pub total: u64,
    pub entries: Vec<Entry>,
    /// Directory-wide count independent of pagination.
    pub unavailable: u32,
}

/// A file-access failure with filesystem diagnostics removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileError {
    Expired,
    Denied,
    Unavailable,
}

impl std::fmt::Display for FileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Expired => "Selection expired. Choose the server folder again.",
            Self::Denied => "Access denied. Check the server library permissions.",
            Self::Unavailable => "Cannot open the selection. Refresh the server folder.",
        })
    }
}

/// Display rows with relative paths and a host-scoped generation token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisPage {
    pub unreadable_folders: u64,
    pub unavailable_entries: u64,
    pub generation: String,
    pub offset: u64,
    pub total: u64,
    pub activity: crfty_core::AnalysisActivity,
    pub rows: Vec<AnalysisFile>,
}

/// The client needs no content identity, native path or diagnostic output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisFile {
    pub id: AnalysisRowId,
    pub display_name: AnalysisDisplayText,
    pub display_path: AnalysisDisplayText,
    pub metadata: Option<VideoMeta>,
    pub standing: Result<Option<Box<AnalysisRowStatus>>, ScanFailure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanFailure {
    Missing,
    Unavailable,
    TimedOut,
    Rejected,
    InvalidOutput,
    Supervision,
    Changed,
}

impl From<&AnalysisScanFailure> for ScanFailure {
    fn from(failure: &AnalysisScanFailure) -> Self {
        match failure {
            AnalysisScanFailure::Missing => Self::Missing,
            AnalysisScanFailure::Unavailable { .. } => Self::Unavailable,
            AnalysisScanFailure::TimedOut { .. } => Self::TimedOut,
            AnalysisScanFailure::Rejected { .. } => Self::Rejected,
            AnalysisScanFailure::InvalidOutput { .. } => Self::InvalidOutput,
            AnalysisScanFailure::Supervision { .. } => Self::Supervision,
            AnalysisScanFailure::ChangedAfterProbe | AnalysisScanFailure::ChangedDuringSampling => {
                Self::Changed
            }
        }
    }
}

/// Queue changes a controller can request without accessing paths or changing output policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum QueueEdit {
    Remove { id: u64 },
    Retry { id: u64 },
    Operation { id: u64, operation: Operation },
    Move { id: u64, up: bool },
    ClearCompleted,
}

/// The settings a controller may read or edit. Paths and output defaults are host-local.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSettings {
    pub scan_extensions: std::collections::BTreeSet<crfty_core::VideoExtension>,
    pub hardware_decode: bool,
    pub background_analysis_cores: Option<std::num::NonZeroU16>,
    pub privacy: crfty_core::PrivacySettings,
}

impl From<&crfty_core::Settings> for ServerSettings {
    fn from(settings: &crfty_core::Settings) -> Self {
        Self {
            scan_extensions: settings.scan_extensions.clone(),
            hardware_decode: settings.hardware_decode,
            background_analysis_cores: settings.background_analysis_cores,
            privacy: settings.privacy.clone(),
        }
    }
}

impl ServerSettings {
    /// A privacy save must not also change or restore stale processing settings.
    pub fn same_processing(&self, other: &Self) -> bool {
        let Self {
            scan_extensions,
            hardware_decode,
            background_analysis_cores,
            privacy: _,
        } = self;
        *scan_extensions == other.scan_extensions
            && *hardware_decode == other.hardware_decode
            && *background_analysis_cores == other.background_analysis_cores
    }
}

/// An opaque token for a host cursor, whose sort key can contain a filename.
pub type HistoryCursor = String;

/// A controller may filter by one outcome. The host controls the page limit and cursor state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryFilter {
    pub search: String,
    pub outcome: Option<crfty_core::HistoryOutcome>,
    pub order: Order,
    pub direction: Direction,
}

/// A page of path-free History entries with an opaque continuation token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub matched: u64,
    pub revision: u64,
    pub next: Option<HistoryCursor>,
}

/// A History entry that replaces recorded paths with an optional source display name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub seq: u64,
    pub name: Option<String>,
    pub observation: crfty_core::Observation,
}
