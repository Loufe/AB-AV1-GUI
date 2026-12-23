//! Actions chosen while a routine queue poll is outstanding.

use std::sync::mpsc::{Receiver, Sender, channel};

use super::*;

type Reply = Result<Response, RequestError>;
type Polling = (Harness<'static, Window>, Receiver<Request>, Sender<Reply>);

/// The server holds each reply until the test supplies one.
fn polling() -> Result<Polling, String> {
    let (record, sent) = channel();
    let (reply, replies) = channel::<Reply>();
    let mut client = controller()?;
    client.requests = Requests::start(move |request| {
        let _ = record.send(request);
        replies.recv().unwrap_or(Err(RequestError::Unavailable))
    })?;
    client.refresh_at = Some(Instant::now());
    let mut harness = Harness::builder()
        .with_size(egui::vec2(1100., 520.))
        .build_ui_state(
            |ui, window: &mut Window| window.render(ui),
            Window::new(&egui::Context::default(), client, "home".into(), false),
        );
    poll(&mut harness);
    assert_eq!(next(&sent)?, Request::View { offset: 0 });
    assert!(harness.state().controller.requests.busy());
    harness.run_steps(3);
    Ok((harness, sent, reply))
}

fn poll(harness: &mut Harness<'_, Window>) {
    let ctx = harness.ctx.clone();
    harness.state_mut().controller.poll(&ctx);
}

fn next(sent: &Receiver<Request>) -> Result<Request, String> {
    sent.recv_timeout(Duration::from_secs(5))
        .map_err(|error| error.to_string())
}

/// Waits for the outstanding exchange to be consumed.
fn finish(harness: &mut Harness<'_, Window>) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while harness.state().controller.polling && harness.state().controller.requests.busy() {
        if Instant::now() >= deadline {
            return Err("the poll did not finish".into());
        }
        poll(harness);
        std::thread::yield_now();
    }
    harness.run_steps(3);
    Ok(())
}

fn send(reply: &Sender<Reply>, response: Reply) -> Result<(), String> {
    reply.send(response).map_err(|error| error.to_string())
}

#[test]
fn a_click_during_a_poll_is_sent_once_when_the_poll_returns() -> Result<(), String> {
    let (mut harness, sent, reply) = polling()?;
    harness.get_by_label("Start queue").click();
    harness.run_steps(3);
    assert!(sent.try_recv().is_err());
    // The waiting action blocks a second one.
    harness.get_by_label("Start queue").click();
    harness.run_steps(3);

    send(&reply, Ok(Response::View(page())))?;
    finish(&mut harness)?;
    assert_eq!(next(&sent)?, Request::Start);
    assert!(harness.state().controller.blocked());
    send(&reply, Ok(Response::Accepted))?;
    assert_eq!(next(&sent)?, Request::View { offset: 0 });
    assert!(harness.state().controller.notice.is_none());
    Ok(())
}

#[test]
fn a_waiting_action_is_never_sent_to_a_changed_server() -> Result<(), String> {
    let mut restarted = page();
    restarted.namespace = "replacement".into();
    let running = served(
        &queue(&[(12, "Episode 01.mkv", QueueItemState::Queued)]),
        &SessionState::Running,
    );
    for response in [
        Ok(Response::View(restarted)),
        Ok(Response::View(running)),
        Err(RequestError::Unavailable),
    ] {
        let (mut harness, sent, reply) = polling()?;
        harness.get_by_label("Start queue").click();
        harness.run_steps(3);
        send(&reply, response)?;
        finish(&mut harness)?;
        assert!(harness.state().controller.waiting.is_none());
        assert!(sent.try_recv().is_err());
        harness.get_by_label(UNSENT);
    }
    Ok(())
}
