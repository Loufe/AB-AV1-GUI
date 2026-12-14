//! Each HTTP/1 connection carries one exchange. There is no
//! connection pool, environment proxy, redirect or automatic request retry.

use crfty_engine::job::{Cancellation, CancellationSource};
use std::{
    convert::Infallible,
    fmt,
    sync::{Arc, atomic::AtomicU64},
    time::Duration,
};

use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Request, Response, StatusCode,
    body::{Body, Bytes, Incoming},
    header::{
        ALLOW, AUTHORIZATION, CACHE_CONTROL, CONNECTION, CONTENT_TYPE, HOST, HeaderValue,
        WWW_AUTHENTICATE,
    },
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use subtle::ConstantTimeEq;
use tokio::{
    net::{TcpListener, TcpStream},
    runtime::{Builder, Runtime},
    task::JoinSet,
    time::{Instant, timeout, timeout_at},
};

use crate::{Profile, wire};

mod media;
mod worker;
pub(super) use worker::run_worker;
pub use worker::{
    WorkerFailure, WorkerLifecycle, WorkerPhase, WorkerProgress, WorkerShutdown, WorkerSnapshot,
};

const CONTROLLER_PATH: &str = "/controller/v1";
const JSON: &str = "application/json";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_REQUEST_BYTES: usize = 4096;
/// JSON escapes a control character as six bytes.
const MAX_ESCAPED_CHAR_BYTES: usize = 6;
/// Covers every History request field except the search text.
const HISTORY_REQUEST_RESERVE: usize = 512;
/// The longest History search that fits in one controller request.
pub const MAX_SEARCH_CHARS: usize =
    (MAX_REQUEST_BYTES - HISTORY_REQUEST_RESERVE) / MAX_ESCAPED_CHAR_BYTES;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_CONNECTIONS: usize = 8;
const SERVER_DEADLINE: Duration = Duration::from_secs(4);
const CLIENT_DEADLINE: Duration = Duration::from_secs(5);
const STOP_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    Unavailable,
    Unauthorized,
    Incompatible,
    /// The request exceeds the coordinator's size limit.
    TooLarge,
}

impl fmt::Display for RequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => {
                "No response from the coordinator. Check the server and the tunnel."
            }
            Self::Unauthorized => "Connection refused. Check the profile token.",
            Self::Incompatible => {
                "Incompatible coordinator response. Check the port and CRFty versions."
            }
            Self::TooLarge => "The coordinator declined an oversized request.",
        })
    }
}

impl std::error::Error for RequestError {}

fn runtime() -> Result<Runtime, String> {
    Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| "Cannot start the HTTP transport.".into())
}

pub struct Client {
    profile: Profile,
    runtime: Runtime,
}

impl Client {
    pub fn new(profile: Profile) -> Result<Self, String> {
        Ok(Self {
            profile,
            runtime: runtime()?,
        })
    }

    pub(crate) fn accepts_worker(&self, worker: &Profile) -> bool {
        self.profile.accepts_worker(worker)
    }

    /// Perform exactly one blocking exchange on a desktop worker. After a
    /// missing mutation reply, read a fresh view before offering another action.
    /// An oversized request is declined like any other rejected action, and
    /// one the server would refuse is never sent.
    pub fn request(&self, request: wire::Request) -> Result<wire::Response, RequestError> {
        match self.json(CONTROLLER_PATH, &request) {
            Ok(reply) => validate_response(&request, reply),
            Err(RequestError::TooLarge) => {
                tracing::debug!("Controller request exceeds the size limit");
                Ok(wire::Response::Rejected)
            }
            Err(error) => Err(error),
        }
    }

    fn json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        request: &impl serde::Serialize,
    ) -> Result<T, RequestError> {
        let payload = serde_json::to_vec(request).map_err(|_| RequestError::Incompatible)?;
        if payload.len() > MAX_REQUEST_BYTES {
            return Err(RequestError::TooLarge);
        }
        self.runtime.block_on(self.exchange(path, payload))
    }

    async fn exchange<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        payload: Vec<u8>,
    ) -> Result<T, RequestError> {
        use RequestError::{Incompatible, Unavailable};

        let message = Request::post(path)
            .header(HOST, self.profile.address.to_string())
            .header(AUTHORIZATION, self.profile.authorization.clone())
            .header(CONTENT_TYPE, JSON)
            .header(CONNECTION, "close")
            .body(Full::new(Bytes::from(payload)))
            .map_err(|_| Incompatible)?;
        let deadline = Instant::now() + CLIENT_DEADLINE;
        let (mut sender, connection) = timeout_at(deadline, async {
            let stream = TcpStream::connect(self.profile.address)
                .await
                .map_err(|_| Unavailable)?;
            hyper::client::conn::http1::Builder::new()
                .max_buf_size(MAX_HEADER_BYTES)
                .handshake(TokioIo::new(stream))
                .await
                .map_err(|_| Unavailable)
        })
        .await
        .map_err(|_| Unavailable)??;
        let driver = tokio::spawn(connection);
        let result = timeout_at(deadline, async {
            let response = sender
                .send_request(message)
                .await
                .map_err(|_| Unavailable)?;
            read_response(response).await
        })
        .await;
        driver.abort();
        result.map_err(|_| Unavailable)?
    }
}

async fn read_response<T: serde::de::DeserializeOwned>(
    response: Response<Incoming>,
) -> Result<T, RequestError> {
    use RequestError::{Incompatible, Unauthorized, Unavailable};
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Unauthorized),
        StatusCode::PAYLOAD_TOO_LARGE => return Err(RequestError::TooLarge),
        StatusCode::OK => {}
        status if status.is_server_error() => return Err(Unavailable),
        _ => return Err(Incompatible),
    }
    if response
        .headers()
        .get(CONTENT_TYPE)
        .is_none_or(|value| value != JSON)
    {
        return Err(Incompatible);
    }
    if response
        .body()
        .size_hint()
        .exact()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(Incompatible);
    }
    let bytes = Limited::new(response.into_body(), MAX_RESPONSE_BYTES)
        .collect()
        .await
        .map_err(|error| {
            if error.is::<http_body_util::LengthLimitError>() {
                Incompatible
            } else {
                Unavailable
            }
        })?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(|_| Incompatible)
}

fn validate_response(
    request: &wire::Request,
    reply: wire::Response,
) -> Result<wire::Response, RequestError> {
    use RequestError::Incompatible;
    use wire::{Request as Query, Response as Answer};
    match (request, &reply) {
        (Query::View { .. }, Answer::View(_))
        | (Query::Browse { .. }, Answer::Listing(_))
        | (Query::Enqueue { .. }, Answer::Added(_))
        | (Query::Analysis { .. }, Answer::Analysis(_))
        | (Query::History { .. }, Answer::History(_))
        | (Query::Statistics { .. }, Answer::Statistics { .. })
        | (Query::Settings, Answer::Settings(_))
        | (
            Query::Discover { .. }
            | Query::BasicScan { .. }
            | Query::CancelScan { .. }
            | Query::Add { .. }
            | Query::Edit(_)
            | Query::SaveSettings(_),
            Answer::Accepted,
        )
        | (
            Query::Browse { .. }
            | Query::Add { .. }
            | Query::Enqueue { .. }
            | Query::Discover { .. },
            Answer::FileError(_),
        )
        | (Query::Start | Query::Drain | Query::CancelRun { .. }, Answer::Accepted)
        | (
            Query::History { .. }
            | Query::Statistics { .. }
            | Query::Settings
            | Query::SaveSettings(_),
            Answer::Unavailable,
        )
        | (_, Answer::Rejected | Answer::Unknown) => Ok(reply),
        _ => Err(Incompatible),
    }
}

/// Run until a shutdown signal arrives. Only the callback can operate on
/// engine state. The runtime joins blocking callbacks before releasing it.
pub fn serve(
    profile: Profile,
    stop: impl Fn() -> bool,
    handle: impl Fn(wire::Request) -> wire::Response + Send + Sync + 'static,
) -> Result<(), String> {
    runtime()?.block_on(async {
        let listener = TcpListener::bind(profile.address)
            .await
            .map_err(|_| "Cannot bind the coordinator's loopback port.")?;
        listen(listener, profile, stop, handle).await
    })
}

async fn listen(
    listener: TcpListener,
    profile: Profile,
    stop: impl Fn() -> bool,
    handle: impl Fn(wire::Request) -> wire::Response + Send + Sync + 'static,
) -> Result<(), String> {
    let profile = Arc::new(profile);
    let handle = Arc::new(handle);
    let mut connections = JoinSet::new();
    let shutdown = CancellationSource::new();
    while !stop() {
        while let Some(result) = connections.try_join_next() {
            if result.is_err() {
                tracing::warn!("Controller connection task failed");
            }
        }
        if connections.len() >= MAX_CONNECTIONS {
            tokio::time::sleep(STOP_POLL).await;
            continue;
        }
        let Ok(accepted) = timeout(STOP_POLL, listener.accept()).await else {
            continue;
        };
        let Ok((stream, _)) = accepted else {
            shutdown.cancel();
            return Err("Coordinator failed to accept a connection.".into());
        };
        let profile = Arc::clone(&profile);
        let handle = Arc::clone(&handle);
        // A file read, digest or stage write must never hold up the listener
        // or a lease renewal. The connection budget bounds blocking workers.
        let stop = shutdown.token();
        let runtime = tokio::runtime::Handle::current();
        connections.spawn_blocking(move || {
            runtime.block_on(async move {
                let progress = Arc::new(AtomicU64::new(0));
                let activity = progress.clone();
                let cancel = stop.clone();
                let service = service_fn(move |request| {
                    respond(
                        request,
                        Arc::clone(&profile),
                        Arc::clone(&handle),
                        activity.clone(),
                        cancel.clone(),
                    )
                });
                let connection = hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .max_buf_size(MAX_HEADER_BYTES)
                    .serve_connection(TokioIo::new(stream), service);
                if !matches!(
                    media::bounded(
                        &stop,
                        || {
                            let bytes = progress.load(std::sync::atomic::Ordering::Relaxed);
                            (bytes != 0, bytes)
                        },
                        SERVER_DEADLINE,
                        connection
                    )
                    .await,
                    Ok(Ok(()))
                ) {
                    // Hyper errors can include bytes supplied by the peer.
                    tracing::debug!("Exchange ended before a complete reply");
                }
            })
        });
    }
    shutdown.cancel();
    connections.shutdown().await;
    Ok(())
}

type Reply = Response<http_body_util::combinators::BoxBody<Bytes, std::io::Error>>;

fn full(bytes: Bytes) -> http_body_util::combinators::BoxBody<Bytes, std::io::Error> {
    Full::new(bytes).map_err(|never| match never {}).boxed()
}

async fn respond(
    request: Request<Incoming>,
    profile: Arc<Profile>,
    handle: Arc<impl Fn(wire::Request) -> wire::Response + Send + Sync + 'static>,
    progress: Arc<AtomicU64>,
    stop: Cancellation,
) -> Result<Reply, Infallible> {
    let result = dispatch(request, &profile, handle, progress, stop).await;
    Ok(result.unwrap_or_else(error_response))
}

async fn dispatch(
    request: Request<Incoming>,
    profile: &Profile,
    handle: Arc<impl Fn(wire::Request) -> wire::Response + Send + Sync + 'static>,
    progress: Arc<AtomicU64>,
    stop: Cancellation,
) -> Result<Reply, StatusCode> {
    #[cfg(target_os = "linux")]
    if matches!(
        request.uri().path(),
        "/worker/v1/input" | "/worker/v1/candidate"
    ) {
        let (credential, workers) = profile.workers.as_ref().ok_or(StatusCode::UNAUTHORIZED)?;
        return media::serve(request, credential, workers, progress, stop).await;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (progress, stop);
    #[cfg(target_os = "linux")]
    if request.uri() == "/worker/v1" {
        let (credential, workers) = profile.workers.as_ref().ok_or(StatusCode::UNAUTHORIZED)?;
        let message = decode(request, credential, "/worker/v1").await?;
        let response = workers.handle(message);
        if matches!(response, crfty_engine::worker::Response::Registered { .. }) {
            tracing::info!("Worker registered");
        }
        return encode(&response);
    }
    let command = decode(request, &profile.authorization, CONTROLLER_PATH).await?;
    // Dropping the HTTP reply cannot cancel a submission that may have committed.
    let reply = tokio::task::spawn_blocking(move || handle(command))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    encode(&reply)
}

fn encode(reply: &impl serde::Serialize) -> Result<Reply, StatusCode> {
    let payload = serde_json::to_vec(reply).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if payload.len() > MAX_RESPONSE_BYTES {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut response = Response::new(full(Bytes::from(payload)));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(JSON));
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn decode<T: serde::de::DeserializeOwned>(
    request: Request<Incoming>,
    authorization: &HeaderValue,
    path: &str,
) -> Result<T, StatusCode> {
    authorize(&request, authorization, path)?;
    if request
        .headers()
        .get(CONTENT_TYPE)
        .is_none_or(|value| value != JSON)
    {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let bytes = Limited::new(request.into_body(), MAX_REQUEST_BYTES)
        .collect()
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?
        .to_bytes();
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)
}

fn authorize(
    request: &Request<Incoming>,
    authorization: &HeaderValue,
    path: &str,
) -> Result<(), StatusCode> {
    let mut values = request.headers().get_all(AUTHORIZATION).iter();
    if !values
        .next()
        .is_some_and(|value| bool::from(value.as_bytes().ct_eq(authorization.as_bytes())))
        || values.next().is_some()
    {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if request.uri() != path {
        return Err(StatusCode::NOT_FOUND);
    }
    if request.method() != hyper::Method::POST {
        return Err(StatusCode::METHOD_NOT_ALLOWED);
    }
    Ok(())
}

fn error_response(status: StatusCode) -> Reply {
    // A status code gives diagnostics without recording any peer-supplied bytes.
    tracing::debug!(
        code = status.as_u16(),
        "Loopback listener rejected exchange"
    );
    let mut reply = Response::new(full(Bytes::new()));
    *reply.status_mut() = status;
    if status == StatusCode::METHOD_NOT_ALLOWED {
        reply
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static("POST"));
    }
    if status == StatusCode::UNAUTHORIZED {
        reply
            .headers_mut()
            .insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    }
    reply
}

#[cfg(test)]
mod tests;
