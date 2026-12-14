//! Display values and the controller commands exposed by the HTTP service.

use crfty_core::{
    Operation,
    queue_projection::{AddSummary, QueuePage},
};

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    View {
        offset: u64,
    },
    Browse {
        role: Role,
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
        selection: Selection,
    },
    CancelScan {
        generation: String,
    },
    Enqueue {
        generation: String,
        selection: Selection,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddOutcome {
    Added(AddSummary),
    FileError(FileError),
    Rejected,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Health {
    Starting,
    Ready,
    Reconnecting,
    Degraded,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Input,
    Output,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub id: FileRef,
    pub directory: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub offset: u64,
    pub total: u64,
    pub entries: Vec<Entry>,
    /// Directory-wide count independent of pagination.
    pub unavailable: u32,
}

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Selection {
    All,
    Rows(Vec<u64>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnalysisPage {
    pub unreadable_folders: u64,
    pub unavailable_entries: u64,
    pub generation: String,
    pub offset: u64,
    pub total: u64,
    pub activity: crfty_core::AnalysisActivity,
    pub rows: Vec<crfty_core::AnalysisRow>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum QueueEdit {
    Remove { id: u64 },
    Retry { id: u64 },
    Operation { id: u64, operation: Operation },
    Move { id: u64, up: bool },
    ClearCompleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSettings {
    pub scan_extensions: std::collections::BTreeSet<crfty_core::VideoExtension>,
    pub hardware_decode: bool,
    pub background_analysis_cores: Option<std::num::NonZeroU16>,
    pub privacy: crfty_core::PrivacySettings,
}

pub type HistoryCursor = String;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryOrder {
    Date,
    File,
    Before,
    After,
    Change,
    Quality,
    Took,
    Recorded,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryFilter {
    pub search: String,
    pub outcome: Option<crfty_core::HistoryOutcome>,
    pub order: HistoryOrder,
    pub descending: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub matched: u64,
    pub revision: u64,
    pub next: Option<HistoryCursor>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub seq: u64,
    pub name: Option<String>,
    pub observation: crfty_core::Observation,
}
