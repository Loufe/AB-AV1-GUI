use std::{sync::mpsc, time::Instant};

use egui_kittest::{Harness, kittest::Queryable};

use super::*;

#[test]
fn idle_reason_uses_known_server_queue_facts() {
    use crfty_core::queue_projection::{QueuePage, QueueRow, Tools};

    let mut page = QueueView {
        namespace: "host".into(),
        revisions: Default::default(),
        queue: QueuePage {
            offset: 0,
            total: 1,
            pending: 1,
            rows: vec![QueueRow {
                blocked_by: None,
                id: 1,
                name: "Synthetic.mkv".into(),
                operation: Operation::Analyze,
                status: Status::Queued,
                actions: Default::default(),
            }],
            active: Vec::new(),
            session: SessionState::Idle,
            tools: Tools::Verified,
            actions: crfty_core::queue_actions(
                &crfty_core::DurableState::default(),
                &crfty_core::SessionState::Idle,
                &crfty_core::ToolAvailability::default(),
            ),
        },
        health: Health::Ready,
        add: None,
    };
    assert!(idle_reason(&page, true).contains("status is unavailable"));
    assert!(idle_reason(&page, false).contains("Start the server queue"));
    page.queue.session = SessionState::Running;
    assert!(idle_reason(&page, false).contains("runs on the server"));
    page.queue.offset = 50;
    assert!(idle_reason(&page, false).contains("Waiting for an eligible conversion"));
}

#[test]
fn keyboard_close_waits_for_worker_settlement() -> Result<(), Box<dyn std::error::Error>> {
    for stop in [false, true] {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(780., 520.))
            .build_ui_state(
                |ui, contribution: &mut Contribution| {
                    contribution.poll(ui.ctx());
                    contribution.request_close(ui.ctx(), false);
                    contribution.close_dialog(ui.ctx());
                },
                Contribution::new("home".into()),
            );
        let ctx = harness.ctx.clone();
        let (release, settle) = mpsc::channel();
        harness.state_mut().spawn(&ctx, move |_| {
            settle
                .recv_timeout(Duration::from_secs(4))
                .map_err(|error| error.to_string())
        });
        let lifecycle = harness
            .state()
            .worker
            .as_ref()
            .ok_or("Could not start test worker")?
            .lifecycle
            .clone();
        if stop {
            harness
                .input_mut()
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .events
                .push(egui::ViewportEvent::Close);
            harness.step();
            let root = harness
                .output()
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .ok_or("Missing viewport")?;
            assert!(root.commands.contains(&egui::ViewportCommand::CancelClose));
        } else {
            harness.state_mut().request_close(&ctx, true);
        }
        harness.run_steps(2);
        harness.get_by_label("Finish and close");
        assert_eq!(lifecycle.snapshot().shutdown, WorkerShutdown::Running);
        if stop {
            harness.key_press(egui::Key::Tab);
            harness.step();
        }
        harness.key_press(egui::Key::Enter);
        harness.run_steps(2);
        assert_eq!(
            lifecycle.snapshot().shutdown,
            if stop {
                WorkerShutdown::Stop
            } else {
                WorkerShutdown::Drain
            }
        );
        assert!(harness.state().close == Close::AfterSettlement);
        assert!(harness.state().worker.is_some());
        let root = harness
            .output()
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .ok_or("Missing viewport")?;
        assert!(!root.commands.contains(&egui::ViewportCommand::Close));
        release.send(())?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while harness.state().close != Close::Ready && Instant::now() < deadline {
            std::thread::yield_now();
            harness.step();
        }
        assert!(harness.state().worker.is_none());
        assert!(harness.state().close == Close::Ready);
        let root = harness
            .output()
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .ok_or("Missing viewport")?;
        assert!(root.commands.contains(&egui::ViewportCommand::Close));
    }
    Ok(())
}

#[test]
fn retry_keeps_the_previous_failed_phase_and_progress() -> Result<(), Box<dyn std::error::Error>> {
    let ctx = egui::Context::default();
    let mut contribution = Contribution::new("home".into());
    let failure = WorkerFailure {
        run: Some(crfty_core::RunId(42)),
        phase: WorkerPhase::Uploading,
        progress: Some(WorkerProgress::Transfer {
            bytes: 10,
            total_bytes: 50,
        }),
        message: "Output transfer failed.".into(),
    };
    contribution.failure = Some(failure.clone());
    // Keep the next activation alive until the previous evidence has been read.
    let (release, settle) = mpsc::channel();
    contribution.spawn(&ctx, move |_| {
        settle
            .recv_timeout(Duration::from_secs(4))
            .map_err(|error| error.to_string())
    });
    contribution.poll(&ctx);
    assert!(contribution.worker.is_some());
    assert_eq!(contribution.failure, Some(failure));
    release.send(())?;
    Ok(())
}
