//! Every completed quality-search trial reaches History from a local run and
//! from a worker's report, and an interrupted search never reads as a search
//! that found no suitable CRF.

use crfty_core::{
    MAX_SEARCH_TRIALS, QualityMetric, RunTrials, SourceAssessment, VMAF_SCORE_FIXED_SCALE,
};
use crfty_engine::ab_av1::attempt::RunWorkspace;

use super::*;

const HARDWARE: DecodeMode = DecodeMode::Hardware(HardwareDecoder::H264Cuvid);

fn trial(crf: u32, score: u16, percent: u32) -> Option<SearchMeasurement> {
    Some(SearchMeasurement {
        crf: Crf(crf),
        score: QualityScore(score),
        predicted_size: 4096,
        predicted_percent_basis_points: percent,
        predicted_duration_ms: 5_000,
        background_cores: None,
        from_cache: false,
    })
}

fn interrupted_trials() -> Vec<Option<SearchMeasurement>> {
    vec![trial(37_500, 9_100, 4_000), trial(30_000, 9_400, 5_000)]
}

fn interrupted(decode: DecodeMode) -> AttemptTrials {
    AttemptTrials {
        target: DEFAULT_VMAF_TARGET,
        decode,
        trials: interrupted_trials(),
        terminal: AttemptTerminal::NoTerminal,
    }
}

/// What [`Search::Ladder`] completes, whichever machine runs it.
fn ladder() -> Vec<AttemptTrials> {
    vec![
        interrupted(HARDWARE),
        AttemptTrials {
            target: DEFAULT_VMAF_TARGET,
            decode: DecodeMode::Software,
            trials: vec![trial(37_500, 9_100, 4_000), trial(26_000, 9_450, 8_500)],
            terminal: AttemptTerminal::NoSuitableCrf,
        },
        AttemptTrials {
            target: QualityTarget(DEFAULT_VMAF_TARGET.0 - VMAF_FALLBACK_STEP),
            decode: DecodeMode::Software,
            trials: vec![
                trial(37_500, 9_100, 4_000),
                None,
                trial(30_000, 9_425, 5_000),
                trial(33_000, 9_350, 4_500),
            ],
            terminal: AttemptTerminal::Selected { trial: Some(2) },
        },
    ]
}

fn recorded(directory: &Path, run: RunId) -> TestResult<Option<RunTrials>> {
    Ok(HistoryStore::open(directory)?.trials(&ObservationId::Native(run))?)
}

fn assert_recorded(directory: &Path, run: RunId, attempts: Vec<AttemptTrials>) -> TestResult<()> {
    assert_eq!(
        recorded(directory, run)?,
        Some(RunTrials {
            metric: QualityMetric::Vmaf,
            attempts,
        })
    );
    Ok(())
}

fn searching(path: &Path, search: Search) -> TestResult<()> {
    scenario::set(
        path,
        &MediaScenario {
            search,
            ..MediaScenario::default()
        },
    )?;
    Ok(())
}

#[test]
fn a_local_ladder_records_every_trial_in_order() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let source = media(fixture.path(), "source.mkv", 1)?;
    searching(&source, Search::Ladder)?;
    let mut trace = Trace::start_decoding(
        fixture.path(),
        EngineOptions::default(),
        [HardwareDecoder::H264Cuvid],
    )?;
    trace.add(&[(&source, Operation::Analyze)])?;
    trace.command(SessionCommand::Start)?;
    let job = trace.prepared(&source)?;
    assert_eq!(trace.finished(job.run_id)?, ItemOutcome::Analyzed);
    trace.idle()?;
    let analysis = trace
        .state
        .conversion_runs
        .get(&job.run_id)
        .and_then(|run| run.analysis.as_ref())
        .ok_or("the ladder recorded no analysis")?;
    assert_eq!(analysis.measurement.crf, Crf(30_000));
    assert_eq!(
        analysis.failed_attempts,
        [AnalysisAttempt {
            target: DEFAULT_VMAF_TARGET,
            last_measurement: trial(26_000, 9_450, 8_500),
        }],
        "the verdict keeps only the attempts of the final decode mode"
    );
    trace.engine.shutdown()?;
    assert_recorded(fixture.path(), job.run_id, ladder())
}

#[test]
fn a_run_that_reuses_an_analysis_records_no_trials() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let source = media(fixture.path(), "source.mkv", 1)?;
    let mut trace = Trace::start_with(fixture.path(), EngineOptions::default())?;
    let mut runs = Vec::new();
    for operation in [Operation::Analyze, Operation::Convert] {
        trace.add_with_target(
            &[(&source, operation)],
            separate(fixture.path().join("output")),
        )?;
        trace.command(SessionCommand::Start)?;
        let job = trace.prepared(&source)?;
        assert_eq!(
            job.action.selected_analysis().is_some(),
            operation == Operation::Convert
        );
        assert!(matches!(
            trace.finished(job.run_id)?,
            ItemOutcome::Analyzed | ItemOutcome::Converted(_)
        ));
        trace.idle()?;
        runs.push(job.run_id);
    }
    trace.engine.shutdown()?;
    let recorded = runs
        .into_iter()
        .map(|run| Ok(recorded(fixture.path(), run)?.is_some()))
        .collect::<TestResult<Vec<_>>>()?;
    assert_eq!(recorded, [true, false]);
    Ok(())
}

#[test]
fn an_interrupted_local_search_keeps_its_completed_trials() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let stopped = media(fixture.path(), "stopped.mkv", 1)?;
    searching(&stopped, Search::HangAfterTrials)?;
    let failed = media(fixture.path(), "failed.mkv", 2)?;
    searching(&failed, Search::FailAfterTrials)?;
    let mut trace = Trace::start_with(fixture.path(), EngineOptions::default())?;
    trace.add(&[
        (&stopped, Operation::Analyze),
        (&failed, Operation::Analyze),
    ])?;
    trace.command(SessionCommand::Start)?;
    let stopped = trace.prepared(&stopped)?;
    trace.until("second completed trial", |event| {
        matches!(event, DriverEvent::Ephemeral(EphemeralDelta::Telemetry(update))
            if matches!(&update.progress, JobProgress::Search { last_trial: Some(trial), .. }
                if trial.completed == 2))
        .then_some(())
    })?;
    trace.command(SessionCommand::CancelRun {
        run_id: stopped.run_id,
    })?;
    assert_eq!(trace.finished(stopped.run_id)?, ItemOutcome::Stopped);
    let failed = trace.prepared(&failed)?;
    assert!(matches!(
        trace.finished(failed.run_id)?,
        ItemOutcome::Failed(failure) if failure.kind == FailureKind::SearchRun
    ));
    trace.idle()?;
    trace.engine.shutdown()?;
    for run in [stopped.run_id, failed.run_id] {
        assert_recorded(fixture.path(), run, vec![interrupted(DecodeMode::Software)])?;
    }
    Ok(())
}

/// One remote conversion whose worker holds its own copy of the input. A
/// local analysis occupies the only local slot until the remote run ends.
struct RemoteSearch {
    peer: Peer,
    trace: Trace,
    local: Box<JobSpec>,
    held: PathBuf,
    source: PathBuf,
    job: Box<JobSpec>,
    tools: MediaTools,
    runtime: AbAv1Runtime,
    // The workspace leaves before the scratch root that contains it.
    workspace: RunWorkspace,
    _scratch: Scratch,
    _machine: tempfile::TempDir,
}

impl RemoteSearch {
    fn start(directory: &Path, search: Search) -> TestResult<Self> {
        let held = media(directory, "held.mkv", 1)?;
        searching(&held, Search::WaitForRelease)?;
        let source = media(directory, "remote.mkv", 2)?;
        let machine = tempfile::tempdir()?;
        let tools = MediaTools {
            ab_av1: support::install_contract_tool(machine.path(), "ab-av1")?,
            ffmpeg: support::install_contract_tool(machine.path(), "ffmpeg")?,
            ffprobe: support::install_contract_tool(machine.path(), "ffprobe")?,
        };
        let peer = Peer::register_with(
            WorkerPool::default(),
            executor::capabilities(&tools, &CancellationSource::new().token())?,
        )?;
        let mut trace = Trace::start_with(
            directory,
            EngineOptions {
                workers: peer.pool.clone(),
                ..Default::default()
            },
        )?;
        trace.add(&[(&held, Operation::Analyze)])?;
        trace.command(SessionCommand::Start)?;
        let local = trace.prepared(&held)?;
        support::wait::file(&held.with_extension("search-started"), EVENT_TIMEOUT)?;
        trace.add_with_target(
            &[(&source, Operation::Convert)],
            separate(directory.join("output")),
        )?;
        let job = trace.prepared(&source)?;
        let (first, _, _) = peer.attempt(job.run_id)?;
        let mut input = peer.pool.open_input(peer.session, first)?;
        let scratch = Scratch::open(machine.path())?;
        let workspace = scratch.create(input.extension, input.bytes)?;
        io::copy(
            &mut input.file,
            &mut fs::File::options().write(true).open(workspace.input())?,
        )?;
        searching(workspace.input(), search)?;
        Ok(Self {
            peer,
            trace,
            local,
            held,
            source,
            job,
            tools,
            runtime: AbAv1Runtime::start()?,
            workspace,
            _scratch: scratch,
            _machine: machine,
        })
    }

    fn search(&self, cancel_after: Option<usize>) -> TestResult<(Step, Settled)> {
        let (step, operation, profile) = self.peer.attempt(self.job.run_id)?;
        let cancel = CancellationSource::new();
        let settled = executor::execute(
            &self.runtime,
            &self.tools,
            &self.workspace,
            operation,
            &profile,
            &cancel.token(),
            |progress| {
                if let executor::AttemptProgress::Search(search) = progress
                    && Some(search.completed_trials) == cancel_after
                {
                    cancel.cancel();
                }
            },
        )?;
        Ok((step, settled))
    }

    fn close(mut self) -> TestResult<()> {
        fs::write(self.held.with_extension("search-release"), b"continue")?;
        assert_eq!(
            self.trace.finished(self.local.run_id)?,
            ItemOutcome::Analyzed
        );
        self.trace.idle()?;
        self.trace.engine.shutdown()?;
        self.workspace.close()?;
        self.runtime.shutdown()?;
        Ok(())
    }
}

#[test]
fn a_worker_ladder_records_the_trials_a_local_ladder_records() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let mut remote = RemoteSearch::start(fixture.path(), Search::Ladder)?;
    for attempt in ladder() {
        let (step, settled) = remote.search(None)?;
        assert_eq!(settled.trials, attempt.trials);

        // A selected search is encoded next, so only its predecessors have a
        // later step to prove that a repeated report changed nothing.
        assert!(remote.peer.report(step, settled.clone()) == Response::Accepted);
        assert!(remote.peer.report(step, settled.clone()) == Response::Accepted);
        let mut altered = settled;
        altered.trials.pop();
        assert!(remote.peer.report(step, altered) == Response::Rejected);
    }
    let encode = remote.peer.step(remote.job.run_id, false)?;
    let mut settled = Settled::from(Outcome::Failed);
    settled.trials = interrupted_trials();
    assert!(remote.peer.report(encode, settled) == Response::Rejected);
    assert!(remote.peer.report(encode, Outcome::Failed) == Response::Accepted);
    assert!(matches!(
        remote.trace.finished(remote.job.run_id)?,
        ItemOutcome::Failed(failure) if failure.kind == FailureKind::EncodeRun
    ));
    let run = remote.job.run_id;
    remote.close()?;
    assert_recorded(fixture.path(), run, ladder())
}

#[test]
fn an_interrupted_worker_search_keeps_its_completed_trials() -> TestResult<()> {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Interruption {
        Cancelled,
        ToolFailed,
        SourceChanged,
    }
    let _gate = support::lock_engine();
    for interruption in [
        Interruption::Cancelled,
        Interruption::ToolFailed,
        Interruption::SourceChanged,
    ] {
        let fixture = tempfile::tempdir()?;
        let search = match interruption {
            Interruption::Cancelled => Search::HangAfterTrials,
            Interruption::ToolFailed | Interruption::SourceChanged => Search::FailAfterTrials,
        };
        let mut remote = RemoteSearch::start(fixture.path(), search)?;
        let run = remote.job.run_id;
        let mut attempts = vec![interrupted(HARDWARE)];
        let (step, settled) =
            remote.search((interruption == Interruption::Cancelled).then_some(2))?;
        assert_eq!(settled.trials, interrupted_trials());
        let outcome = match interruption {
            Interruption::Cancelled => {
                assert_eq!(settled.outcome, Outcome::Cancelled);
                remote
                    .trace
                    .command(SessionCommand::CancelRun { run_id: run })?;
                let deadline = Instant::now() + EVENT_TIMEOUT;
                while remote.peer.poll() != (Response::Cancel { step }) {
                    if Instant::now() >= deadline {
                        return Err("the worker was never told to stop".into());
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(remote.peer.report(step, settled) == Response::Accepted);
                remote.trace.finished(run)?
            }
            Interruption::ToolFailed => {
                assert!(remote.peer.report(step, settled) == Response::Accepted);
                let (step, settled) = remote.search(None)?;
                assert!(remote.peer.report(step, settled) == Response::Accepted);
                attempts.push(interrupted(DecodeMode::Software));
                remote.trace.finished(run)?
            }
            Interruption::SourceChanged => {
                fs::write(&remote.source, b"replacement source contents")?;
                // The worker's own conclusion cannot outlive the changed source.
                let mut settled = settled;
                settled.outcome = Outcome::NoMatch;
                assert!(remote.peer.report(step, settled) == Response::Accepted);
                remote.trace.finished(run)?
            }
        };
        match interruption {
            Interruption::Cancelled => assert_eq!(outcome, ItemOutcome::Stopped),
            Interruption::ToolFailed => assert!(matches!(
                outcome,
                ItemOutcome::Failed(failure) if failure.kind == FailureKind::SearchRun
            )),
            Interruption::SourceChanged => assert!(matches!(
                outcome,
                ItemOutcome::Failed(failure) if failure.kind == FailureKind::SourceConflict {
                    assessment: SourceAssessment::PropertiesChanged,
                }
            )),
        }
        remote.close()?;
        assert_recorded(fixture.path(), run, attempts)
            .map_err(|error| format!("{interruption:?}: {error}"))?;
    }
    Ok(())
}

#[test]
fn invalid_worker_trials_are_rejected_and_the_longest_search_is_not() -> TestResult<()> {
    let _gate = support::lock_engine();
    let fixture = tempfile::tempdir()?;
    let mut remote = RemoteSearch::start(fixture.path(), Search::FailAfterTrials)?;
    let run = remote.job.run_id;
    let step = remote.peer.step(run, true)?;
    let report = |trials| {
        remote.peer.report(
            step,
            Settled {
                outcome: Outcome::InvalidMeasurement,
                trials,
            },
        )
    };
    let altered = |change: fn(&mut SearchMeasurement)| {
        let mut trials = interrupted_trials();
        trials.iter_mut().flatten().take(1).for_each(change);
        trials
    };
    let longest = vec![trial(30_000, 9_400, 5_000); MAX_SEARCH_TRIALS];
    let mut oversized = longest.clone();
    oversized.push(None);
    for trials in [
        oversized,
        altered(|trial| trial.crf = Crf(70_001)),
        altered(|trial| trial.score = QualityScore(100 * VMAF_SCORE_FIXED_SCALE + 1)),
        altered(|trial| trial.background_cores = std::num::NonZeroU16::new(1)),
    ] {
        assert!(report(trials) == Response::Rejected);
    }
    assert!(report(longest.clone()) == Response::Accepted);
    assert!(matches!(
        remote.trace.finished(run)?,
        ItemOutcome::Failed(failure) if failure.kind == FailureKind::SearchRun
    ));
    remote.close()?;
    assert_recorded(
        fixture.path(),
        run,
        vec![AttemptTrials {
            trials: longest,
            ..interrupted(HARDWARE)
        }],
    )
}
