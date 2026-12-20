use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener as Listener, TcpStream as Stream},
    thread,
};

use crfty_engine::history_store::{Direction, Order};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn local_server() -> io::Result<(Listener, u16)> {
    let listener = Listener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

#[test]
fn authenticate_and_bound_requests_before_dispatch() -> TestResult {
    let (listener, port) = local_server()?;
    let token = "ba".repeat(32);
    let profile = Profile::new(port, token.clone())?;
    let stop = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let server = {
        let stop = Arc::clone(&stop);
        let calls = Arc::clone(&calls);
        thread::spawn(move || -> io::Result<()> {
            runtime().map_err(io::Error::other)?.block_on(async {
                let listener = TcpListener::from_std(listener)?;
                listen(
                    listener,
                    profile,
                    || stop.load(Ordering::Relaxed) != 0,
                    move |request| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        match request {
                            wire::Request::Drain => wire::Response::Accepted,
                            _ => wire::Response::Rejected,
                        }
                    },
                )
                .await
                .map_err(io::Error::other)
            })
        })
    };

    // A half-open connection must neither starve a real command nor delay shutdown.
    let _idle = Stream::connect((Ipv4Addr::LOCALHOST, port))?;
    let bad = Client::new(Profile::new(port, "ff".repeat(32))?)?;
    assert_eq!(
        bad.request(wire::Request::Start),
        Err(RequestError::Unauthorized)
    );
    let body = "\"drain\"";
    for (path, body, expected) in [
        ("/controller/v2", body, 404),
        (
            CONTROLLER_PATH,
            r#"{"view":{"offset":0,"unrecognized":true}}"#,
            400,
        ),
        (CONTROLLER_PATH, r#""unsupported""#, 400),
        (CONTROLLER_PATH, &" ".repeat(MAX_REQUEST_BYTES + 1), 413),
    ] {
        let mut stream = Stream::connect((Ipv4Addr::LOCALHOST, port))?;
        stream.set_read_timeout(Some(CLIENT_DEADLINE))?;
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        assert!(response.starts_with(&format!("HTTP/1.1 {expected} ")));
        assert!(!response.contains(&token));
    }
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let client = Client::new(Profile::new(port, token)?)?;
    assert_eq!(
        client.request(wire::Request::Drain)?,
        wire::Response::Accepted
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    stop.store(1, Ordering::Relaxed);
    server.join().map_err(|_| "test server panicked")??;
    Ok(())
}

fn committed_view() -> wire::Response {
    wire::Response::View(wire::QueueView {
        namespace: "host".into(),
        revisions: Default::default(),
        queue: crfty_core::queue_projection::queue_page(
            &crfty_core::DurableState::default(),
            &crfty_core::SessionState::Running,
            &crfty_core::ToolAvailability::default(),
            &std::collections::BTreeMap::new(),
            std::time::Instant::now(),
            0,
        ),
        health: wire::Health::Ready,
        add: None,
    })
}

#[test]
fn a_lost_reply_after_commit_does_not_replay_start() -> TestResult {
    let (listener, port) = local_server()?;
    let token = "de".repeat(32);
    let profile = Profile::new(port, token.clone())?;
    let starts = Arc::new(AtomicUsize::new(0));
    let server = {
        let starts = Arc::clone(&starts);
        thread::spawn(move || -> io::Result<()> {
            runtime().map_err(io::Error::other)?.block_on(async {
                let listener = TcpListener::from_std(listener)?;
                for _ in 0..2 {
                    let (socket, _) = timeout(CLIENT_DEADLINE, listener.accept())
                        .await
                        .map_err(io::Error::other)??;
                    let service = service_fn(|request| async {
                        let response =
                            match decode(request, &profile.authorization, CONTROLLER_PATH).await {
                                Ok(wire::Request::Start) => {
                                    starts.fetch_add(1, Ordering::SeqCst);
                                    return Err(io::Error::other("drop the reply after commit"));
                                }
                                Ok(wire::Request::View { .. })
                                    if starts.load(Ordering::SeqCst) == 1 =>
                                {
                                    committed_view()
                                }
                                _ => return Err(io::Error::other("unexpected command")),
                            };
                        let payload = serde_json::to_vec(&response)?;
                        let mut reply = Response::new(Full::new(Bytes::from(payload)));
                        reply
                            .headers_mut()
                            .insert(CONTENT_TYPE, HeaderValue::from_static(JSON));
                        Ok(reply)
                    });
                    let connection = hyper::server::conn::http1::Builder::new()
                        .keep_alive(false)
                        .serve_connection(TokioIo::new(socket), service);
                    if let Err(error) = connection.await {
                        assert!(error.is_user());
                    }
                }
                Ok(())
            })
        })
    };
    let client = Client::new(Profile::new(port, token)?)?;
    assert_eq!(
        client.request(wire::Request::Start),
        Err(RequestError::Unavailable)
    );
    assert_eq!(
        client.request(wire::Request::View { offset: 0 })?,
        committed_view()
    );
    server.join().map_err(|_| "test server panicked")??;
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn client_rejects_incompatible_or_excessive_responses_without_exposing_their_contents() -> TestResult
{
    let (listener, port) = local_server()?;
    let server = thread::spawn(move || -> io::Result<()> {
        listener.set_nonblocking(false)?;
        for body in ["\"secret value\"", "\"accepted\"", ""] {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(CLIENT_DEADLINE))?;
            let mut reader = BufReader::new(&stream);
            let mut header = String::new();
            while !header.ends_with("\r\n\r\n") {
                if reader.read_line(&mut header)? == 0 {
                    return Err(io::Error::other("missing controller request"));
                }
            }
            let view = serde_json::to_vec(&wire::Request::View { offset: 0 })?;
            let mut request = vec![0; view.len()];
            reader.read_exact(&mut request)?;
            assert_eq!(request, view);
            let size = if body.is_empty() {
                MAX_RESPONSE_BYTES + 1
            } else {
                body.len()
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {size}\r\n\r\n{body}"
            )?;
        }
        Ok(())
    });
    let client = Client::new(Profile::new(port, "aa".repeat(32))?)?;
    for _ in 0..3 {
        assert_eq!(
            client.request(wire::Request::View { offset: 0 }),
            Err(RequestError::Incompatible)
        );
    }
    server.join().map_err(|_| "test server panicked")??;
    Ok(())
}

fn history(search: String) -> wire::Request {
    wire::Request::History {
        cursor: None,
        filter: wire::HistoryFilter {
            search,
            outcome: None,
            order: Order::Date,
            direction: Direction::Descending,
        },
    }
}

#[test]
fn an_oversized_request_is_reported_as_rejected() -> TestResult {
    let (listener, port) = local_server()?;
    let server = thread::spawn(move || -> io::Result<()> {
        listener.set_nonblocking(false)?;
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(CLIENT_DEADLINE))?;
        let mut reader = BufReader::new(&stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Err(io::Error::other("missing controller request"));
            }
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = value.trim().parse().map_err(io::Error::other)?;
            }
        }
        reader.read_exact(&mut vec![0; length])?;
        write!(
            stream,
            "HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\n\r\n"
        )
    });
    let client = Client::new(Profile::new(port, "ab".repeat(32))?)?;
    assert_eq!(
        client.request(history("short".into()))?,
        wire::Response::Rejected
    );
    server.join().map_err(|_| "test server panicked")??;
    // The listener is gone, so only a request that is never sent can be answered.
    assert_eq!(
        client.request(history("a".repeat(MAX_REQUEST_BYTES)))?,
        wire::Response::Rejected
    );
    Ok(())
}

#[test]
fn the_longest_history_search_reaches_the_server() -> TestResult {
    let (listener, port) = local_server()?;
    let token = "cd".repeat(32);
    let profile = Profile::new(port, token.clone())?;
    let stop = Arc::new(AtomicUsize::new(0));
    let searches = Arc::new(AtomicUsize::new(0));
    let server = {
        let stop = Arc::clone(&stop);
        let searches = Arc::clone(&searches);
        thread::spawn(move || -> io::Result<()> {
            runtime().map_err(io::Error::other)?.block_on(async {
                let listener = TcpListener::from_std(listener)?;
                listen(
                    listener,
                    profile,
                    || stop.load(Ordering::Relaxed) != 0,
                    move |request| {
                        if let wire::Request::History { filter, .. } = request {
                            searches.fetch_add(filter.search.chars().count(), Ordering::Relaxed);
                        }
                        wire::Response::Rejected
                    },
                )
                .await
                .map_err(io::Error::other)
            })
        })
    };
    let client = Client::new(Profile::new(port, token)?)?;
    // A control character has the longest JSON escape. Server cursors are
    // 32 hexadecimal digits.
    let longest = wire::Request::History {
        cursor: Some("f".repeat(32)),
        filter: wire::HistoryFilter {
            search: "\u{1}".repeat(MAX_SEARCH_CHARS),
            outcome: Some(crfty_core::HistoryOutcome::NotWorthwhile),
            order: Order::Recorded,
            direction: Direction::Ascending,
        },
    };
    assert_eq!(client.request(longest)?, wire::Response::Rejected);
    assert_eq!(searches.load(Ordering::Relaxed), MAX_SEARCH_CHARS);
    stop.store(1, Ordering::Relaxed);
    server.join().map_err(|_| "test server panicked")??;
    Ok(())
}

#[test]
fn only_reads_of_stored_data_can_report_them_unavailable() {
    for read in [
        wire::Request::Settings,
        wire::Request::Statistics {
            utc_offset_minutes: 0,
        },
    ] {
        assert_eq!(
            validate_response(&read, wire::Response::Unavailable),
            Ok(wire::Response::Unavailable)
        );
    }
    assert_eq!(
        validate_response(&wire::Request::Start, wire::Response::Unavailable),
        Err(RequestError::Incompatible)
    );
}

#[cfg(target_os = "linux")]
mod worker;
