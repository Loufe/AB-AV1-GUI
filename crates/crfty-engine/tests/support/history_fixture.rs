use std::{
    error::Error,
    io::{self, BufRead, Write},
    path::Path,
    process,
};

use crfty_core::{
    Command, ExecutionSlotId, ImportCandidate, ItemOutcome, LocatedTool, LocatedTools,
    OutputTarget, SessionCommand, SessionState, TerminalSkipReason, ToolAvailability,
    ToolRevisions, ToolSource, ToolVerification, UnixMillis, WorkerCommand,
};
use crfty_engine::history_store::HistoryStore;

pub mod fixtures;
pub mod journal;

fn availability() -> ToolAvailability {
    let tool = |name: &str| LocatedTool {
        path: name.into(),
        source: ToolSource::SearchPath,
    };
    ToolAvailability::Located {
        tools: LocatedTools {
            ab_av1: tool("synthetic-ab-av1"),
            ffmpeg: tool("synthetic-ffmpeg"),
            ffprobe: tool("synthetic-ffprobe"),
        },
        verification: ToolVerification::Verified {
            revisions: ToolRevisions {
                ab_av1: "synthetic-ab-av1".to_owned(),
                ffmpeg: "synthetic-ffmpeg".to_owned(),
                encoder: "synthetic-encoder".to_owned(),
            },
            hardware_decoders: Default::default(),
        },
    }
}

fn prepare_run(journal: &mut journal::RunJournal) -> Result<crfty_core::JobSpec, Box<dyn Error>> {
    let reserved = journal::reserve(|command| journal.submit(command))?;
    journal::prepare(
        |command| journal.submit(command),
        &reserved,
        journal::Placement::Local {
            slot: ExecutionSlotId::LOCAL,
            observation: None,
        },
    )
}

fn stop_run(
    journal: &mut journal::RunJournal,
    job: &crfty_core::JobSpec,
) -> Result<(), Box<dyn Error>> {
    journal.submit(Command::Session(SessionCommand::CancelRun {
        run_id: job.run_id,
    }))?;
    journal.submit(journal::terminal(job, ItemOutcome::Stopped, None))?;
    Ok(())
}

fn boundary(cut: &str) {
    if cut == "before" {
        abort_at("before");
    }
}

fn abort_at(label: &str) -> ! {
    println!("{label}");
    if let Err(error) = io::stdout().flush() {
        eprintln!("flush crash boundary: {error}");
        process::exit(1);
    }
    process::abort()
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut arguments = std::env::args().skip(1);
    let directory = arguments.next().ok_or("missing synthetic data directory")?;
    let action = arguments.next().ok_or("missing crash action")?;
    let cut = arguments.next().ok_or("missing crash boundary")?;
    if action == "upgrade" {
        crfty_engine::history_store::workload::upgrade::migrate(Path::new(&directory), |label| {
            if cut == label {
                abort_at(label);
            }
        })?;
        return Err("unknown upgrade boundary".into());
    }
    let mut store = HistoryStore::open(Path::new(&directory))?;
    match action.as_str() {
        "lock" => {
            println!("locked");
            io::stdout().flush()?;
            let mut line = String::new();
            io::stdin().lock().read_line(&mut line)?;
            abort_at("released");
        }
        "reset" => {
            store.reset_unavailable_journal_with_commit_hook(UnixMillis(300), || boundary(&cut))?;
        }
        "terminal" => {
            let mut journal = journal::RunJournal::default();
            journal::begin_session(
                |command| journal.submit(command),
                ["synthetic.mkv", "skip-one.mkv", "skip-two.mkv"]
                    .map(|path| fixtures::conversion(path.into(), OutputTarget::Replace))
                    .into(),
                availability(),
            )?;
            let job = prepare_run(&mut journal)?;
            store.append_operations(&std::mem::take(&mut journal.operations), true)?;
            stop_run(&mut journal, &job)?;
            for _ in 0..2 {
                let job = prepare_run(&mut journal)?;
                journal.submit(journal::terminal(
                    &job,
                    ItemOutcome::Skipped {
                        reason: TerminalSkipReason::OutputExists,
                    },
                    None,
                ))?;
            }
            store
                .append_operations_with_commit_hook(&journal.operations, true, || boundary(&cut))?;
        }
        "import" => {
            let observation: crfty_core::TranslatedObservation = serde_json::from_str(
                include_str!(
                    "../../../crfty-core/tests/fixtures/observations/translated/valid/converted_without_sizes.json"
                ),
            )?;
            let mut second = observation.clone();
            second.record_key = crfty_core::RecordKey::new("000000000000abcd".to_owned())?;
            store
                .import_with_commit_hook(
                    vec![
                        ImportCandidate {
                            observation,
                            path: Some("synthetic-import.mkv".into()),
                        },
                        ImportCandidate {
                            observation: second,
                            path: Some("synthetic-import.mkv".into()),
                        },
                    ],
                    true,
                    || boundary(&cut),
                )
                .map_err(|error| format!("synthetic import failed: {error:?}"))?;
        }
        "compact" => {
            let mut journal = journal::RunJournal::default();
            journal::begin_session(
                |command| journal.submit(command),
                vec![fixtures::conversion(
                    "first.mkv".into(),
                    OutputTarget::Replace,
                )],
                availability(),
            )?;
            let first = prepare_run(&mut journal)?;
            store.append_operations(&std::mem::take(&mut journal.operations), true)?;
            stop_run(&mut journal, &first)?;
            store.append_operations(&std::mem::take(&mut journal.operations), true)?;

            journal.submit(Command::AddToQueue {
                requests: vec![fixtures::conversion(
                    "second.mkv".into(),
                    OutputTarget::Replace,
                )],
            })?;
            let second = prepare_run(&mut journal)?;
            stop_run(&mut journal, &second)?;
            store.append_operations(&std::mem::take(&mut journal.operations), true)?;

            journal.submit(Command::AddToQueue {
                requests: vec![fixtures::conversion(
                    "third.mkv".into(),
                    OutputTarget::Replace,
                )],
            })?;
            let third = journal::reserve(|command| journal.submit(command))?;
            journal.submit(Command::Worker(WorkerCommand::ReleaseReservation {
                item_id: third.item_id,
                claim_id: third.claim_id,
                run_id: third.run_id,
            }))?;
            store.append_operations(&journal.operations, true)?;
            store.compact_operations_with_commit_hook(
                SessionState::Idle,
                UnixMillis(200),
                || boundary(&cut),
            )?;
        }
        _ => return Err("unknown crash action".into()),
    }
    abort_at("after")
}

fn main() {
    if let Err(error) = run() {
        eprintln!("History crash fixture failed: {error}");
        process::exit(1);
    }
}
