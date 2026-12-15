use std::time::{Duration, Instant};

use super::*;
use crate::test_support::{analysis_display, discovered_entry};
use crate::{DiscoveredKind, DiscoveryOrigin, TimestampReliability};

const GENERATION: AnalysisGenerationId = AnalysisGenerationId(1);

fn fixture(count: u64) -> (AppState, Vec<MediaObservation>) {
    let mut state = AppState {
        tools: verified_tools(),
        ..AppState::default()
    };
    let (_, output, _) = install_settled_output(&mut state);
    apply_ok(
        &mut state,
        Command::BeginAnalysis {
            roots: vec![analysis_display("root"), analysis_display("root/sub")],
        },
    );
    let mut publish = |entries| {
        apply_ok(
            &mut state,
            Command::Analysis(AnalysisCommand::DiscoverEntries {
                generation: GENERATION,
                entries,
            }),
        );
    };
    publish(vec![
        discovered_entry(1, DiscoveryOrigin::Root, "root", "root"),
        discovered_entry(2, DiscoveryOrigin::Root, "sub", "root/sub"),
    ]);
    let child = |parent, kind| DiscoveryOrigin::Child {
        parent: AnalysisRowId(parent),
        kind,
    };
    publish(vec![discovered_entry(
        3,
        child(1, DiscoveredKind::Folder),
        "sub",
        "root/sub",
    )]);
    let mut entries = Vec::new();
    let mut observations = Vec::new();
    for i in 0..count {
        // Two paths share content and one path occurs under both roots.
        let file = if i == 2 { 1 } else { i };
        let name = format!("{file}.mkv");
        entries.push(discovered_entry(
            i + 4,
            child(if i == 2 { 3 } else { 2 }, DiscoveredKind::File),
            &name,
            &format!("root/sub/{name}"),
        ));
        let mut observation = media_observation(&format!("{:064x}", if i == 3 { 1 } else { file }));
        observation.path_hash = PathHash(format!("path-{file}"));
        observation.binding.identity.file_id = crate::FileSystemId::Unix {
            device: 1,
            inode: file + 1,
        };
        if i == 0 {
            observation.binding.content_key = output.content_key.clone();
            observation.binding.identity = output.destructive.clone();
            observation.metadata.size_bytes = output.destructive.size;
            observation.metadata.codec = VideoCodec::Av1;
        }
        observations.push(observation);
    }
    publish(entries);
    for command in [
        AnalysisCommand::FinishDiscovery {
            generation: GENERATION,
        },
        AnalysisCommand::BeginBasicScan {
            generation: GENERATION,
        },
    ] {
        apply_ok(&mut state, Command::Analysis(command));
    }
    (state, observations)
}

fn measure(state: &mut AppState, label: &str, inputs: &[MediaObservation], cached: bool) {
    let mut elapsed = Vec::with_capacity(inputs.len());
    let mut writes = 0;
    for (id, input) in (4..).zip(inputs) {
        let row_id = AnalysisRowId(id);
        let command = if cached {
            Command::InspectAnalysisFile {
                generation: GENERATION,
                row_id,
                path_hash: input.path_hash.clone(),
                current: CurrentFileIdentity::Present(input.binding.identity.clone()),
                timestamp_reliability: TimestampReliability::Reliable,
            }
        } else {
            Command::Analysis(AnalysisCommand::ObserveFile {
                generation: GENERATION,
                row_id,
                observation: Box::new(input.clone()),
            })
        };
        let start = Instant::now();
        let applied = apply_ok(state, command);
        elapsed.push(start.elapsed());
        writes += usize::from(applied.durable.is_some());
        assert_eq!(applied.ephemeral.len(), 1);
        if cached {
            assert_eq!(
                applied.reply,
                SuccessReply::BasicScan(BasicScanDisposition::Complete)
            );
        }
    }
    elapsed.sort_unstable();
    println!(
        "{label} rows={} writes={writes} total={:?} p99={:?}",
        inputs.len(),
        elapsed.iter().sum::<Duration>(),
        elapsed.get(elapsed.len() * 99 / 100)
    );
}

#[test]
#[ignore = "release reducer benchmark"]
fn basic_scan_cost() {
    for count in [1_000, 10_000, 50_000] {
        let (mut state, mut inputs) = fixture(count);
        measure(&mut state, "cold", &inputs, false);
        measure(&mut state, "unchanged", &inputs, false);
        measure(&mut state, "cached", &inputs, true);
        for (index, input) in inputs.iter_mut().enumerate() {
            input.metadata.duration_ms += 1 + u64::from(index == 2);
        }
        let (selected, _) = inputs.split_at(500);
        measure(&mut state, "selected", selected, false);
        for input in &mut inputs {
            input.metadata.duration_ms += 10;
        }
        measure(&mut state, "full refresh", &inputs, false);
    }
}
