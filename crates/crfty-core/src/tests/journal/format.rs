//! Frozen examples for one journal schema. Replace the fixtures and version
//! together. Compare JSON values so key order can change while absent and
//! explicitly null fields stay distinct.

use std::collections::BTreeSet;

use crate::{
    DurableDelta, JOURNAL_SCHEMA_VERSION, JournalEnvelope, JournalReplay, JournalRow, OutputDelta,
    UnixMillis, encode_record, encode_snapshot,
};
use serde::Deserialize;
use serde_json::Value;

const DELTAS: &str = include_str!("../../../tests/fixtures/journal/v37-deltas.jsonl");
const SNAPSHOT: &str = include_str!("../../../tests/fixtures/journal/v37-snapshot.json");

// The match makes a new variant a compile error until it has a pattern.
// Comparing sets then requires a real fixture record for each pattern.
macro_rules! assert_coverage {
    ($deltas:expr, $($pattern:pat),+ $(,)?) => {
        let seen = $deltas.iter().map(|delta| match delta {
            $($pattern => stringify!($pattern),)+
        }).collect::<BTreeSet<_>>();
        assert_eq!(seen, BTreeSet::from([$(stringify!($pattern)),+]));
    };
}

#[test]
fn every_delta_replays_and_preserves_its_fields() -> Result<(), Box<dyn std::error::Error>> {
    use DurableDelta::*;
    use OutputDelta::*;

    assert_eq!(JOURNAL_SCHEMA_VERSION, 37);
    let mut replay = JournalReplay::empty();
    let mut deltas = Vec::new();
    for line in DELTAS.lines() {
        let expected: Value = serde_json::from_str(line)?;
        let envelope: JournalEnvelope = JournalEnvelope::deserialize(
            expected.pointer("/record/Delta").ok_or("missing delta")?,
        )?;
        let bytes = encode_record(&envelope)?;
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes)?,
            expected,
            "sequence {:?}",
            envelope.sequence
        );
        replay.push_row(JournalRow::Delta(envelope.sequence), &bytes)?;
        deltas.push(envelope.delta);
    }
    assert_coverage!(
        deltas,
        QueueAdded { .. },
        QueueItemsRemoved { .. },
        QueueReordered { .. },
        QueueRetried { .. },
        QueueEdited { .. },
        ItemReserved { .. },
        ReservationReleased { .. },
        MediaObserved { .. },
        ItemPrepared { .. },
        RemoteSettled { .. },
        ItemRunning { .. },
        AnalysisRecorded { .. },
        ItemFinished { .. },
        Output(OutputStarted { .. }),
        Output(StagingCreated { .. }),
        Output(OutputReady { .. }),
        Output(OutputCommitted { .. }),
        Output(RetireOriginalIntent { .. }),
        Output(OriginalRetired { .. }),
        Output(AbandonStagingIntent { .. }),
        Output(RetryStaging { .. }),
        Output(StagingDiscarded { .. }),
        Output(Abandoned { .. }),
        Output(Retained { .. }),
        Output(Conflict { .. }),
    );
    Ok(())
}

#[test]
fn snapshot_replaces_the_prefix_without_changing_replay() -> Result<(), Box<dyn std::error::Error>>
{
    let mut compacted = JournalReplay::empty();
    compacted.push_row(JournalRow::Snapshot, SNAPSHOT.as_bytes())?;
    let cut = compacted.next_sequence;
    assert!(cut.0 > 0);
    let mut full = JournalReplay::empty();
    for line in DELTAS.split_inclusive('\n') {
        let row = JournalRow::Delta(full.next_sequence);
        full.push_row(row, line.as_bytes())?;
        if full.next_sequence == cut {
            assert_eq!(full.state, compacted.state);
            let encoded = encode_snapshot("fixture", UnixMillis(490), cut, &full.state)?;
            assert_eq!(
                serde_json::from_slice::<Value>(&encoded)?,
                serde_json::from_str::<Value>(SNAPSHOT)?
            );
        } else if full.next_sequence > cut {
            compacted.push_row(row, line.as_bytes())?;
        }
    }
    assert!(full.next_sequence > cut);
    assert_eq!(full.state, compacted.state);
    assert_eq!(full.next_sequence, compacted.next_sequence);
    Ok(())
}
