//! Display values and the controller commands exposed by the HTTP service.

use crfty_core::{
    ExecutionSlotId, HistoryOutcome, ItemOutcome, JobPhase, Operation, QueueItemState, SearchTrial,
};

use serde::{Deserialize, Serialize};

/// Limit the number of rows in one queue page.
pub const PAGE_SIZE: u64 = 50;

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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueView {
    pub offset: u64,
    pub total: u64,
    pub pending: u64,
    pub rows: Vec<QueueRow>,
    pub active: Vec<ActiveRow>,
    pub health: Health,
    pub session: Session,
    pub tools: Tools,
    /// The latest server file add. A server restart forgets it.
    pub add: Option<AddStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddSummary {
    pub added: u32,
    pub skipped: u32,
    pub unpersistable: u32,
    /// Unavailable entries included in the skipped total.
    pub unavailable: u32,
}

/// The server accepts one file add at a time and expands it after replying.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddStatus {
    Running,
    Finished(AddOutcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddOutcome {
    Added(AddSummary),
    FileError(FileError),
    Rejected,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRow {
    pub blocked_by: Option<crfty_core::RunId>,
    pub id: u64,
    pub name: String,
    pub operation: Operation,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRow {
    pub run_id: crfty_core::RunId,
    pub row: QueueRow,
    pub slot: Option<ExecutionSlotId>,
    pub progress: Progress,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub phase: JobPhase,
    pub activity: Activity,
    pub fps_centi: Option<u32>,
    pub eta_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Working,
    Transfer {
        received_bytes: u64,
        total_bytes: u64,
    },
    Search {
        elapsed_ms: u64,
        target_vmaf: u8,
        last_trial: Option<SearchTrial>,
    },
    Output {
        position_ms: u64,
        duration_ms: Option<u64>,
    },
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
pub enum Session {
    Idle,
    Running,
    Draining,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tools {
    Missing,
    Pending,
    Verified,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Queued,
    Active,
    Analyzed,
    Converted,
    Remuxed,
    NotWorthwhile,
    Stopped,
    Incomplete,
    Skipped,
    Failed,
}

impl From<&QueueItemState> for Status {
    fn from(state: &QueueItemState) -> Self {
        match state {
            QueueItemState::Queued => Self::Queued,
            QueueItemState::Reserved { .. }
            | QueueItemState::Claimed { .. }
            | QueueItemState::Running { .. } => Self::Active,
            QueueItemState::Finished(outcome) => match outcome {
                ItemOutcome::Analyzed => Self::Analyzed,
                ItemOutcome::Converted(_) => Self::Converted,
                ItemOutcome::Remuxed(_) => Self::Remuxed,
                ItemOutcome::NotWorthwhile { .. } => Self::NotWorthwhile,
                ItemOutcome::Stopped => Self::Stopped,
                ItemOutcome::Incomplete => Self::Incomplete,
                ItemOutcome::Skipped { .. } => Self::Skipped,
                ItemOutcome::Failed(_) => Self::Failed,
            },
        }
    }
}

impl From<HistoryOutcome> for Status {
    fn from(outcome: HistoryOutcome) -> Self {
        match outcome {
            HistoryOutcome::Converted => Self::Converted,
            HistoryOutcome::Remuxed => Self::Remuxed,
            HistoryOutcome::NotWorthwhile => Self::NotWorthwhile,
            HistoryOutcome::Analyzed => Self::Analyzed,
            HistoryOutcome::Failed => Self::Failed,
            HistoryOutcome::Stopped => Self::Stopped,
            HistoryOutcome::Incomplete => Self::Incomplete,
        }
    }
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
