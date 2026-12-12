use super::*;
use crate::{ResourceFacts, ResourceIdentity, apply_with_resources};

pub(super) fn resource(name: &str, inode: Option<u64>) -> ResourceIdentity {
    ResourceIdentity {
        parent: FileSystemId::Unix {
            device: 1,
            inode: 7,
        },
        name: name.into(),
        object: inode.map(|inode| FileSystemId::Unix { device: 1, inode }),
    }
}

fn start(transaction: &OutputTransaction) -> Command {
    Command::Worker(WorkerCommand::Output(OutputDelta::OutputStarted {
        transaction: Box::new(transaction.clone()),
    }))
}

fn pending_output() -> OutputTransaction {
    let mut output = transaction(OutputState::Started, Replacement::KeepOriginal);
    output.run_id = RunId(2);
    output
}

#[test]
fn later_add_cannot_claim_an_output_until_settlement() {
    let mut state = active_state();
    let output = pending_output();
    apply_ok(&mut state, start(&output));
    let mut facts = ResourceFacts::from([
        (output.final_path.clone(), resource("output.mkv", None)),
        (output.staging.clone(), resource(".stage", None)),
        ("other.mkv".into(), resource("other.mkv", Some(10))),
    ]);
    let command = Command::Queue(QueueCommand::AddMany {
        requests: vec![add_request("other.mkv"), add_request("alias/output.mkv")],
    });
    let before = state.clone();
    assert!(apply_with_resources(&mut state, command.clone(), &facts).is_err());
    facts.insert("alias/output.mkv".into(), resource("output.mkv", None));
    assert!(apply_with_resources(&mut state, command.clone(), &facts).is_err());
    assert_eq!(state, before);
    apply_ok(
        &mut state,
        Command::Worker(WorkerCommand::Output(OutputDelta::Abandoned {
            run_id: output.run_id,
        })),
    );
    assert_eq!(apply_ok(&mut state, command).reply, added_without_skips(2));
}

#[test]
fn native_alias_of_queued_input_blocks_destructive_intent() {
    let mut state = active_state();
    apply_ok(&mut state, add_command("elsewhere.mkv"));
    let output = pending_output();
    let mut facts = ResourceFacts::from([
        (output.final_path.clone(), resource("output.mkv", Some(10))),
        (output.staging.clone(), resource(".stage", None)),
        ("elsewhere.mkv".into(), resource("elsewhere.mkv", Some(10))),
    ]);
    assert!(apply_with_resources(&mut state, start(&output), &facts).is_err());
    assert!(state.durable.outputs.is_empty());
    facts.insert("elsewhere.mkv".into(), resource("elsewhere.mkv", Some(11)));
    assert!(apply_with_resources(&mut state, start(&output), &facts).is_ok());
}

#[test]
fn two_runs_cannot_reserve_the_same_absent_target_through_different_parents() {
    let mut state = active_state();
    let mut other = pending_output();
    other.run_id = RunId(4);
    other.final_path = "link/output.mkv".into();
    other.staging = "link/.second".into();
    state.durable.outputs.insert(other.run_id, other.clone());
    let output = pending_output();
    let facts = ResourceFacts::from([
        (output.final_path.clone(), resource("output.mkv", None)),
        (output.staging.clone(), resource(".first", None)),
        (other.final_path.clone(), resource("output.mkv", None)),
        (other.staging.clone(), resource(".second", None)),
    ]);
    let delta = DurableDelta::Output(OutputDelta::OutputStarted {
        transaction: Box::new(output),
    });
    assert_eq!(
        crate::resources::admit(&state.durable, &delta, &facts),
        Err("output is reserved by another active write")
    );
}
