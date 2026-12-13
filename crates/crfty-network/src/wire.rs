//! Display values and the controller commands exposed by the HTTP service.

use crfty_core::{ExecutionSlotId, ItemOutcome, JobPhase, Operation, QueueItemState, SearchTrial};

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
    Start,
    Drain,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Response {
    View(QueueView),
    Listing(Listing),
    Added {
        added: u32,
        skipped: u32,
        unpersistable: u32,
    },
    FileError(FileError),
    Accepted,
    Rejected,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRow {
    pub id: u64,
    pub name: String,
    pub operation: Operation,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveRow {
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
