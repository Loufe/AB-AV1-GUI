use std::collections::BTreeMap;

use crate::{
    AnalysisRowStatus, ContentKey, DestructiveIdentity, MediaObservation, PathHash, VideoMeta,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AnalysisGenerationId(pub u64);

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct AnalysisRowId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AnalysisSelection {
    AllFiles,
    Selected { row_ids: Vec<AnalysisRowId> },
}

/// The complete public identity of an Analysis row. Row ids are allocated
/// only within one generation and must never be accepted on their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AnalysisRowRef {
    pub generation: AnalysisGenerationId,
    pub row_id: AnalysisRowId,
}

/// Presentation text derived from a native path. `lossy` is explicit so the
/// UI never mistakes a replacement-character rendering for a reversible path.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnalysisDisplayText {
    pub text: String,
    pub lossy: bool,
}

/// Filesystem facts emitted during discovery. IDs increase in discovery order,
/// and a child refers to a folder published by an earlier batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredEntry {
    pub id: AnalysisRowId,
    pub origin: DiscoveryOrigin,
    pub display_name: AnalysisDisplayText,
    pub display_path: AnalysisDisplayText,
}

/// Every selected root is a folder. Only children may be files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryOrigin {
    Root,
    Child {
        parent: AnalysisRowId,
        kind: DiscoveredKind,
    },
}

impl DiscoveryOrigin {
    #[must_use]
    pub const fn kind(self) -> DiscoveredKind {
        match self {
            Self::Root => DiscoveredKind::Folder,
            Self::Child { kind, .. } => kind,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveredKind {
    Folder,
    File,
}

/// A directory-local Level-0 failure. The generation continues after every
/// variant: this is standing row state, not a generation-wide terminal error.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AnalysisDirectoryFailure {
    Missing,
    PermissionDenied,
    NotDirectory,
    TraversalRefused,
    EntriesUnavailable { count: u32, detail: String },
    Unavailable { detail: String },
}

/// Bounded, path-scrubbed diagnostic output from one ffprobe invocation.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnalysisDiagnosticTail {
    pub text: String,
    pub truncated: bool,
}

/// A file-local Basic Scan failure. One row failing never aborts its
/// generation; infrastructure failures that prevent the pool from making
/// progress remain generation-wide failures.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AnalysisScanFailure {
    Missing,
    Unavailable {
        detail: String,
    },
    TimedOut {
        diagnostic: AnalysisDiagnosticTail,
    },
    Rejected {
        diagnostic: AnalysisDiagnosticTail,
    },
    InvalidOutput {
        detail: String,
        diagnostic: AnalysisDiagnosticTail,
    },
    Supervision {
        detail: String,
        diagnostic: AnalysisDiagnosticTail,
    },
    ChangedAfterProbe,
    ChangedDuringSampling,
}

/// Standing Level-1 result for a discovered file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AnalysisFileScan {
    Discovered,
    Scanned {
        content_key: ContentKey,
        metadata: VideoMeta,
        refresh_failure: Option<Box<AnalysisScanFailure>>,
        status: Box<AnalysisRowStatus>,
    },
    SettledOutput {
        source_content_key: ContentKey,
        output_content_key: ContentKey,
        metadata: Option<VideoMeta>,
        refresh_failure: Option<Box<AnalysisScanFailure>>,
        status: Box<AnalysisRowStatus>,
    },
    Failed {
        failure: AnalysisScanFailure,
    },
}

impl AnalysisFileScan {
    /// A failed refresh leaves the earlier metadata visible, but invalidates
    /// the earlier prediction and eligibility for display and queueing.
    pub fn standing(&self) -> Result<Option<&AnalysisRowStatus>, &AnalysisScanFailure> {
        match self {
            Self::Failed { failure } => Err(failure),
            Self::Scanned {
                refresh_failure: Some(failure),
                ..
            }
            | Self::SettledOutput {
                refresh_failure: Some(failure),
                ..
            } => Err(failure),
            Self::Discovered | Self::Scanned { .. } | Self::SettledOutput { .. } => {
                Ok(self.status())
            }
        }
    }

    #[must_use]
    pub fn metadata(&self) -> Option<&VideoMeta> {
        match self {
            Self::Scanned { metadata, .. } => Some(metadata),
            Self::SettledOutput { metadata, .. } => metadata.as_ref(),
            Self::Discovered | Self::Failed { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AnalysisRowEntry {
    Folder {
        failure: Option<AnalysisDirectoryFailure>,
    },
    File {
        scan: AnalysisFileScan,
    },
}

/// Generation-scoped row facts. Mutually exclusive folder and file state is
/// represented by a tagged enum rather than nullable cross-variant fields.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AnalysisRow {
    pub id: AnalysisRowId,
    pub parent: Option<AnalysisRowId>,
    pub entry: AnalysisRowEntry,
    pub display_name: AnalysisDisplayText,
    pub display_path: AnalysisDisplayText,
}

impl AnalysisRow {
    pub(crate) fn with_scan(&self, scan: AnalysisFileScan) -> Self {
        Self {
            id: self.id,
            parent: self.parent,
            entry: AnalysisRowEntry::File { scan },
            display_name: self.display_name.clone(),
            display_path: self.display_path.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AnalysisActivity {
    Discovering,
    Discovered,
    BasicScanning,
    Ready,
    Cancelled,
    Failed { detail: String },
}

impl AnalysisActivity {
    /// Whether the generation still accepts row updates. A cancelled or
    /// failed generation is left exactly as it ended.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(
            self,
            Self::Discovering | Self::Discovered | Self::BasicScanning | Self::Ready
        )
    }
}

/// One generation's standing public state. Native paths and execution
/// handles deliberately live in the engine's generation registry instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisGeneration {
    pub id: AnalysisGenerationId,
    pub roots: Vec<AnalysisDisplayText>,
    pub activity: AnalysisActivity,
    pub rows: BTreeMap<AnalysisRowId, AnalysisRow>,
}

/// Reducer-owned Analysis state scoped to the current process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnalysisSnapshot {
    pub current: Option<AnalysisGeneration>,
}

impl AnalysisSnapshot {
    pub(crate) fn generation(
        &self,
        generation: AnalysisGenerationId,
    ) -> Result<&AnalysisGeneration, &'static str> {
        let current = self
            .current
            .as_ref()
            .ok_or("no Analysis generation exists")?;
        if current.id != generation {
            return Err("command names a stale Analysis generation");
        }
        Ok(current)
    }
}

/// Live Analysis updates, folded with [`fold_analysis`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalysisDelta {
    Reset {
        snapshot: Box<AnalysisSnapshot>,
    },
    RowsUpserted {
        generation: AnalysisGenerationId,
        rows: Vec<AnalysisRow>,
    },
    ActivityChanged {
        generation: AnalysisGenerationId,
        activity: AnalysisActivity,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalysisCommand {
    Enqueue {
        request: crate::AnalysisQueueRequest,
        files: Vec<crate::AnalysisQueueFile>,
    },
    Begin {
        roots: Vec<AnalysisDisplayText>,
    },
    DiscoverEntries {
        generation: AnalysisGenerationId,
        entries: Vec<DiscoveredEntry>,
    },
    FailDirectory {
        generation: AnalysisGenerationId,
        row_id: AnalysisRowId,
        failure: AnalysisDirectoryFailure,
    },
    FinishDiscovery {
        generation: AnalysisGenerationId,
    },
    FailDiscovery {
        generation: AnalysisGenerationId,
        detail: String,
    },
    BeginBasicScan {
        generation: AnalysisGenerationId,
    },
    InspectFile {
        generation: AnalysisGenerationId,
        row_id: AnalysisRowId,
        path_hash: PathHash,
        current: CurrentFileIdentity,
        timestamp_reliability: TimestampReliability,
    },
    ObserveFile {
        generation: AnalysisGenerationId,
        row_id: AnalysisRowId,
        observation: Box<MediaObservation>,
    },
    FailFile {
        generation: AnalysisGenerationId,
        row_id: AnalysisRowId,
        failure: AnalysisScanFailure,
    },
    FinishBasicScan {
        generation: AnalysisGenerationId,
    },
    FailBasicScan {
        generation: AnalysisGenerationId,
        detail: String,
    },
    Cancel {
        generation: AnalysisGenerationId,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BasicScanDisposition {
    Complete,
    Observe,
    Missing,
    Unavailable,
}

/// Allocate and install the next process-local generation. The discovery
/// command path calls this reducer primitive; callers never
/// supply their own generation id.
pub(crate) fn begin_analysis_generation(
    state: &AnalysisSnapshot,
    roots: Vec<AnalysisDisplayText>,
) -> Result<(AnalysisGenerationId, AnalysisDelta), &'static str> {
    if roots.is_empty() {
        return Err("Analysis discovery requires at least one root");
    }
    let next = state
        .current
        .as_ref()
        .map_or(Some(1), |current| current.id.0.checked_add(1));
    let id = AnalysisGenerationId(next.ok_or("Analysis generation id space is exhausted")?);
    let delta = AnalysisDelta::Reset {
        snapshot: Box::new(AnalysisSnapshot {
            current: Some(AnalysisGeneration {
                id,
                roots,
                activity: AnalysisActivity::Discovering,
                rows: BTreeMap::new(),
            }),
        }),
    };
    Ok((id, delta))
}

impl AnalysisGeneration {
    pub(crate) fn discover_entries(
        &self,
        entries: Vec<DiscoveredEntry>,
    ) -> Result<AnalysisDelta, &'static str> {
        let mut previous = self
            .rows
            .last_key_value()
            .map_or(AnalysisRowId(0), |(id, _)| *id);
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.id <= previous {
                return Err("Analysis discovery row IDs must increase");
            }
            previous = entry.id;
            let parent = match entry.origin {
                DiscoveryOrigin::Root => None,
                DiscoveryOrigin::Child { parent, .. } => {
                    let Some(folder) = self.rows.get(&parent) else {
                        return Err("Analysis discovery parent does not exist");
                    };
                    match &folder.entry {
                        AnalysisRowEntry::Folder { failure: None } => {}
                        AnalysisRowEntry::Folder { failure: Some(_) } => {
                            return Err("Analysis discovery parent has already failed");
                        }
                        AnalysisRowEntry::File { .. } => {
                            return Err("Analysis discovery parent is not a folder");
                        }
                    }
                    Some(parent)
                }
            };
            rows.push(AnalysisRow {
                id: entry.id,
                parent,
                entry: match entry.origin.kind() {
                    DiscoveredKind::Folder => AnalysisRowEntry::Folder { failure: None },
                    DiscoveredKind::File => AnalysisRowEntry::File {
                        scan: AnalysisFileScan::Discovered,
                    },
                },
                display_name: entry.display_name,
                display_path: entry.display_path,
            });
        }
        Ok(AnalysisDelta::RowsUpserted {
            generation: self.id,
            rows,
        })
    }

    pub(crate) fn fail_directory(
        &self,
        row_id: AnalysisRowId,
        failure: AnalysisDirectoryFailure,
    ) -> Result<AnalysisDelta, &'static str> {
        let row = self
            .rows
            .get(&row_id)
            .ok_or("Analysis directory row does not exist")?;
        let AnalysisRowEntry::Folder { failure: prior } = &row.entry else {
            return Err("Analysis directory failure requires a folder row");
        };
        if prior.is_some() {
            return Err("Analysis directory failure is already recorded");
        }
        let mut row = row.clone();
        row.entry = AnalysisRowEntry::Folder {
            failure: Some(failure),
        };
        Ok(AnalysisDelta::RowsUpserted {
            generation: self.id,
            rows: vec![row],
        })
    }
}

/// Structural Analysis fold shared by the reducer and shell mirror. A stale
/// live delta is ignored defensively; the reducer remains the authoritative
/// generation-validation boundary before such a delta is produced.
pub fn fold_analysis(state: &mut AnalysisSnapshot, delta: &AnalysisDelta) {
    match delta {
        AnalysisDelta::Reset { snapshot } => *state = (**snapshot).clone(),
        AnalysisDelta::RowsUpserted { generation, rows } => {
            let Some(current) = state
                .current
                .as_mut()
                .filter(|current| current.id == *generation)
            else {
                return;
            };
            for row in rows {
                current.rows.insert(row.id, row.clone());
            }
        }
        AnalysisDelta::ActivityChanged {
            generation,
            activity,
        } => {
            let Some(current) = state
                .current
                .as_mut()
                .filter(|current| current.id == *generation)
            else {
                return;
            };
            current.activity = activity.clone();
        }
    }
}

/// Engine-supplied judgment about whether an mtime is safe for the metadata
/// fast path. Core has no clock or filesystem knowledge and never infers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimestampReliability {
    Reliable,
    Unknown,
    CoarseOrRecent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentFileIdentity {
    Missing,
    Unavailable,
    Present(DestructiveIdentity),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreshnessReason {
    NoBinding,
    FileIdentityChanged,
    SizeChanged,
    ModifiedTimeChanged,
    UnknownTimestamp,
    CoarseOrRecentTimestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FreshnessDecision {
    RecognizeSettledOutput,
    ReuseObservation,
    Reobserve(FreshnessReason),
    Missing,
    Unavailable,
}

/// Decide the metadata fast path before ordinary path rebinding. Exact full
/// settled-output identity deliberately outranks a stale source binding.
/// Unknown/coarse/recent timestamps never become size-only cache hits.
#[must_use]
pub(crate) fn decide_freshness(
    current: &CurrentFileIdentity,
    cached: Option<&DestructiveIdentity>,
    settled_output: Option<&DestructiveIdentity>,
    timestamp_reliability: TimestampReliability,
) -> FreshnessDecision {
    let current = match current {
        CurrentFileIdentity::Missing => return FreshnessDecision::Missing,
        CurrentFileIdentity::Unavailable => return FreshnessDecision::Unavailable,
        CurrentFileIdentity::Present(identity) => identity,
    };
    let current_timestamp_reason = match timestamp_reliability {
        TimestampReliability::Reliable if current.modified_ns.is_some() => None,
        TimestampReliability::Reliable | TimestampReliability::Unknown => {
            Some(FreshnessReason::UnknownTimestamp)
        }
        TimestampReliability::CoarseOrRecent => Some(FreshnessReason::CoarseOrRecentTimestamp),
    };
    if let Some(reason) = current_timestamp_reason {
        return FreshnessDecision::Reobserve(reason);
    }
    // A completed replace-mode transaction carries a full destructive
    // identity captured after settlement. It wins before the stale source
    // binding, but only after timestamp reliability has admitted a metadata
    // shortcut (ADR-017).
    if settled_output == Some(current) {
        return FreshnessDecision::RecognizeSettledOutput;
    }
    let Some(cached) = cached else {
        return FreshnessDecision::Reobserve(FreshnessReason::NoBinding);
    };
    if current.file_id != cached.file_id {
        return FreshnessDecision::Reobserve(FreshnessReason::FileIdentityChanged);
    }
    if current.size != cached.size {
        return FreshnessDecision::Reobserve(FreshnessReason::SizeChanged);
    }
    if cached.modified_ns.is_none() {
        return FreshnessDecision::Reobserve(FreshnessReason::UnknownTimestamp);
    }
    if current.modified_ns != cached.modified_ns {
        return FreshnessDecision::Reobserve(FreshnessReason::ModifiedTimeChanged);
    }
    FreshnessDecision::ReuseObservation
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::{FileSystemId, FileTimeNs};

    use super::*;

    fn identity(file: u64, size: u64, modified_ns: Option<u64>) -> DestructiveIdentity {
        DestructiveIdentity {
            file_id: FileSystemId::Unix {
                device: 1,
                inode: file,
            },
            size,
            modified_ns: modified_ns.map(FileTimeNs),
        }
    }

    fn row(id: u64, text: &str) -> AnalysisRow {
        let display = AnalysisDisplayText {
            text: text.to_owned(),
            lossy: false,
        };
        AnalysisRow {
            id: AnalysisRowId(id),
            parent: None,
            entry: AnalysisRowEntry::Folder { failure: None },
            display_name: display.clone(),
            display_path: display,
        }
    }

    fn snapshot(generation: u64) -> AnalysisSnapshot {
        AnalysisSnapshot {
            current: Some(AnalysisGeneration {
                id: AnalysisGenerationId(generation),
                roots: vec![AnalysisDisplayText {
                    text: "root".to_owned(),
                    lossy: false,
                }],
                activity: AnalysisActivity::Discovering,
                rows: BTreeMap::new(),
            }),
        }
    }

    #[test]
    fn reset_replaces_the_complete_standing_generation() {
        let mut state = snapshot(1);
        let replacement = snapshot(2);
        fold_analysis(
            &mut state,
            &AnalysisDelta::Reset {
                snapshot: Box::new(replacement.clone()),
            },
        );
        assert_eq!(state, replacement);
    }

    #[test]
    fn a_new_generation_requires_roots_and_an_available_id() {
        assert_eq!(
            begin_analysis_generation(&AnalysisSnapshot::default(), Vec::new()),
            Err("Analysis discovery requires at least one root")
        );
        assert_eq!(
            begin_analysis_generation(
                &snapshot(u64::MAX),
                vec![AnalysisDisplayText {
                    text: "exhausted".to_owned(),
                    lossy: false,
                }],
            ),
            Err("Analysis generation id space is exhausted")
        );
    }

    #[test]
    #[expect(clippy::expect_used, reason = "test assertion")]
    fn live_deltas_apply_only_to_the_current_generation() {
        let mut state = snapshot(2);
        fold_analysis(
            &mut state,
            &AnalysisDelta::RowsUpserted {
                generation: AnalysisGenerationId(1),
                rows: vec![row(1, "stale")],
            },
        );
        fold_analysis(
            &mut state,
            &AnalysisDelta::RowsUpserted {
                generation: AnalysisGenerationId(2),
                rows: vec![row(2, "current")],
            },
        );
        fold_analysis(
            &mut state,
            &AnalysisDelta::ActivityChanged {
                generation: AnalysisGenerationId(1),
                activity: AnalysisActivity::Failed {
                    detail: "stale".to_owned(),
                },
            },
        );

        let current = state.current.expect("current generation");
        assert_eq!(current.activity, AnalysisActivity::Discovering);
        assert_eq!(
            current.rows,
            BTreeMap::from([(AnalysisRowId(2), row(2, "current"))])
        );
    }

    #[test]
    fn settled_output_identity_precedes_the_cached_source_binding() {
        let source = identity(10, 100, Some(1_000));
        let output = identity(20, 60, Some(2_000));
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(output.clone()),
                Some(&source),
                Some(&output),
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::RecognizeSettledOutput
        );
    }

    #[test]
    fn settled_identity_with_unknown_mtime_requires_reobservation() {
        let source = identity(10, 100, None);
        let output = identity(20, 60, None);
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(output.clone()),
                Some(&source),
                Some(&output),
                TimestampReliability::Unknown,
            ),
            FreshnessDecision::Reobserve(FreshnessReason::UnknownTimestamp)
        );
    }

    #[test]
    fn same_stamp_with_a_different_file_id_requires_observation() {
        let cached = identity(10, 100, Some(1_000));
        let replacement = identity(20, 100, Some(1_000));
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(replacement),
                Some(&cached),
                None,
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::Reobserve(FreshnessReason::FileIdentityChanged)
        );
    }

    #[test]
    fn size_and_modified_time_changes_have_distinct_reasons() {
        let cached = identity(10, 100, Some(1_000));
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(identity(10, 101, Some(1_000))),
                Some(&cached),
                None,
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::Reobserve(FreshnessReason::SizeChanged)
        );
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(identity(10, 100, Some(2_000))),
                Some(&cached),
                None,
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::Reobserve(FreshnessReason::ModifiedTimeChanged)
        );
    }

    #[test]
    fn size_and_mtime_alone_never_recognize_a_settled_output() {
        let settled = identity(10, 100, Some(1_000));
        let replacement = identity(20, 100, Some(1_000));
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(replacement.clone()),
                Some(&replacement),
                Some(&settled),
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::ReuseObservation
        );
    }

    #[test]
    fn unknown_and_coarse_timestamps_never_reuse_by_size() {
        let unknown = identity(10, 100, None);
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(unknown.clone()),
                Some(&unknown),
                None,
                TimestampReliability::Unknown,
            ),
            FreshnessDecision::Reobserve(FreshnessReason::UnknownTimestamp)
        );
        let known = identity(10, 100, Some(1_000));
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(known.clone()),
                Some(&known),
                None,
                TimestampReliability::CoarseOrRecent,
            ),
            FreshnessDecision::Reobserve(FreshnessReason::CoarseOrRecentTimestamp)
        );
    }

    #[test]
    fn exact_reliable_destructive_identity_reuses_the_observation() {
        let known = identity(10, 100, Some(1_000));
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(known.clone()),
                Some(&known),
                None,
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::ReuseObservation
        );
    }

    #[test]
    fn unrelated_settled_output_with_unknown_mtime_does_not_poison_cache_reuse() {
        let known = identity(10, 100, Some(1_000));
        let unrelated = identity(20, 60, None);
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(known.clone()),
                Some(&known),
                Some(&unrelated),
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::ReuseObservation
        );
    }

    #[test]
    fn missing_unavailable_and_uncached_files_have_distinct_outcomes() {
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Missing,
                None,
                None,
                TimestampReliability::Unknown,
            ),
            FreshnessDecision::Missing
        );
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Unavailable,
                None,
                None,
                TimestampReliability::Unknown,
            ),
            FreshnessDecision::Unavailable
        );
        assert_eq!(
            decide_freshness(
                &CurrentFileIdentity::Present(identity(10, 100, Some(1_000))),
                None,
                None,
                TimestampReliability::Reliable,
            ),
            FreshnessDecision::Reobserve(FreshnessReason::NoBinding)
        );
    }

    #[test]
    fn moved_and_duplicated_paths_reobserve_before_probable_content_join() {
        let current = CurrentFileIdentity::Present(identity(10, 100, Some(1_000)));
        for scenario in ["moved", "duplicated"] {
            assert_eq!(
                decide_freshness(&current, None, None, TimestampReliability::Reliable),
                FreshnessDecision::Reobserve(FreshnessReason::NoBinding),
                "{scenario}"
            );
        }
    }
}
