//! A media exchange gets its own current-thread runtime. Disk I/O and HTTP
//! backpressure can stall this transfer without blocking lease renewal.

use std::{
    fmt,
    fs::File,
    io::{self, Read, Seek, Write},
    pin::{Pin, pin},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Duration,
};

use blake2::{Blake2b512, Digest};
use crfty_core::VideoExtension;
use crfty_engine::{
    ab_av1::{Scratch, attempt::RunWorkspace},
    job::Cancellation,
    worker::{Session, Step},
};
use http_body_util::{BodyExt, Empty};
use hyper::{
    Request, StatusCode,
    body::{Body, Bytes, Frame},
    header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue},
};
use serde::{Deserialize, Serialize};
use tokio::time::{Instant, timeout};

use super::{Profile, RequestError, STOP_POLL, TransportError, exchange, runtime};

const CHUNK: usize = 64 * 1024;
const STALL: Duration = Duration::from_secs(30);
const MEDIA: &str = "crfty-media";
const BINARY: &str = "application/octet-stream";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransferError {
    Transport(TransportError),
    InvalidMetadata,
    Interrupted,
    Cancelled,
    Stalled,
    IntegrityMismatch,
    InputRefused,
    ReserveScratch,
    OpenInput,
    WriteInput,
    SyncInput,
    OpenCandidate,
    VerifyCandidate,
    ReceiptUnconfirmed,
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Transport(error) => return error.fmt(f),
            Self::InvalidMetadata => "Invalid media transfer metadata.",
            Self::Interrupted => "Media connection interrupted.",
            Self::Cancelled => "Media transfer cancelled.",
            Self::Stalled => "Media transfer stalled.",
            Self::IntegrityMismatch => "Media length or digest mismatch.",
            Self::InputRefused => "The coordinator refused the input transfer.",
            Self::ReserveScratch => "Cannot reserve worker scratch space.",
            Self::OpenInput => "Cannot open the reserved worker input.",
            Self::WriteInput => "Cannot write worker input.",
            Self::SyncInput => "Cannot sync worker input.",
            Self::OpenCandidate => "Cannot open worker candidate.",
            Self::VerifyCandidate => "Cannot verify worker candidate.",
            Self::ReceiptUnconfirmed => "Candidate receipt unconfirmed.",
        })
    }
}

impl std::error::Error for TransferError {}

impl From<RequestError> for TransferError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Unavailable => Self::Interrupted,
            RequestError::Incompatible => Self::InvalidMetadata,
            RequestError::Unauthorized | RequestError::TooLarge => Self::InputRefused,
        }
    }
}

impl TransferError {
    fn local(self, error: io::Error) -> Self {
        tracing::debug!(kind = ?error.kind(), failure = ?self, "Worker transfer file operation failed");
        self
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    session: Session,
    step: Step,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Media {
    extension: VideoExtension,
    bytes: u64,
    blake2b: String,
}

impl Media {
    // A trailer can disappear at an intermediary. Require the integrity
    // metadata in a single header before reserving any space.
    fn read(headers: &hyper::HeaderMap) -> Result<Self, TransferError> {
        use TransferError::InvalidMetadata;
        let mut headers = headers.get_all(MEDIA).iter();
        let value = headers.next().ok_or(InvalidMetadata)?;
        let media: Self = serde_json::from_slice(value.as_bytes()).map_err(|_| InvalidMetadata)?;
        if headers.next().is_some()
            || media.bytes == 0
            || media.blake2b.len() != 128
            || !media
                .blake2b
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(InvalidMetadata);
        }
        Ok(media)
    }
}

fn request(
    session: Session,
    step: Step,
    path: &str,
) -> Result<hyper::http::request::Builder, TransferError> {
    use TransferError::InvalidMetadata;
    let payload = serde_json::to_vec(&Assignment { session, step }).map_err(|_| InvalidMetadata)?;
    let mut assignment = HeaderValue::from_bytes(&payload).map_err(|_| InvalidMetadata)?;
    assignment.set_sensitive(true);
    Ok(Request::post(path).header("crfty-assignment", assignment))
}

// The coordinator hashes the whole input before it can send the digest
// header. A large library file can take longer than a body stall interval.
const INPUT_HEADER_DEADLINE: Duration = Duration::from_secs(30 * 60);

pub(super) async fn bounded<T>(
    cancel: &Cancellation,
    progress: impl Fn() -> (bool, u64),
    initial: Duration,
    work: impl Future<Output = T>,
) -> Result<T, TransferError> {
    let mut work = pin!(work);
    let mut previous = (false, 0);
    let mut last = Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Err(TransferError::Cancelled);
        }
        if let Ok(result) = timeout(STOP_POLL, &mut work).await {
            return Ok(result);
        }
        let current = progress();
        if current != previous {
            previous = current;
            last = Instant::now();
        } else if last.elapsed() >= if current.0 { STALL } else { initial } {
            return Err(TransferError::Stalled);
        }
    }
}

#[derive(Default)]
pub(super) struct TransferProgress {
    bytes: Arc<AtomicU64>,
    total: AtomicU64,
}

impl TransferProgress {
    pub(super) fn latest(&self) -> Option<(u64, u64)> {
        let total = self.total.load(Ordering::Acquire);
        (total > 0).then(|| (self.bytes.load(Ordering::Relaxed), total))
    }

    fn observation(&self) -> (bool, u64) {
        self.latest().map_or((false, 0), |(bytes, _)| (true, bytes))
    }
}

pub(crate) fn download(
    profile: &Profile,
    session: Session,
    step: Step,
    scratch: &Scratch,
    cancel: &Cancellation,
    progress: &TransferProgress,
) -> Result<RunWorkspace, TransferError> {
    use TransferError::*;
    let message = request(session, step, "/worker/v1/input")?
        .body(Empty::<Bytes>::new())
        .map_err(|_| InvalidMetadata)?;
    runtime().map_err(Transport)?.block_on(bounded(
        cancel,
        || progress.observation(),
        INPUT_HEADER_DEADLINE,
        exchange(profile, message, async |response| {
            if response.status() != StatusCode::OK
                || response
                    .headers()
                    .get(CONTENT_TYPE)
                    .is_none_or(|value| value != BINARY)
            {
                return Err(InputRefused);
            }
            let media = Media::read(response.headers())?;
            progress.total.store(media.bytes, Ordering::Release);
            let mut body = response.into_body();
            if body
                .size_hint()
                .exact()
                .is_some_and(|length| length != media.bytes)
            {
                return Err(IntegrityMismatch);
            }
            let workspace = scratch
                .create(media.extension, media.bytes)
                .map_err(|error| ReserveScratch.local(error))?;
            let mut input = File::options()
                .write(true)
                .open(workspace.input())
                .map_err(|error| OpenInput.local(error))?;
            let mut digest = Blake2b512::new();
            let mut remaining = media.bytes;
            while let Some(frame) = body.frame().await {
                if cancel.is_cancelled() {
                    return Err(Cancelled);
                }
                let data = frame
                    .map_err(|_| Interrupted)?
                    .into_data()
                    .map_err(|_| InvalidMetadata)?;
                remaining = remaining
                    .checked_sub(data.len() as u64)
                    .ok_or(IntegrityMismatch)?;
                input
                    .write_all(&data)
                    .map_err(|error| WriteInput.local(error))?;
                digest.update(&data);
                progress
                    .bytes
                    .store(media.bytes - remaining, Ordering::Relaxed);
            }
            if remaining != 0 || format!("{:x}", digest.finalize()) != media.blake2b {
                return Err(IntegrityMismatch);
            }
            input.sync_all().map_err(|error| SyncInput.local(error))?;
            if cancel.is_cancelled() {
                return Err(Cancelled);
            }
            Ok(workspace)
        }),
    ))?
}

struct FileBody {
    file: io::Take<File>,
    progress: Arc<AtomicU64>,
    authorized: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Body for FileBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        if !(self.authorized)() {
            return Poll::Ready(Some(Err(io::ErrorKind::Interrupted.into())));
        }
        let mut chunk = vec![0; CHUNK];
        let count = self.file.read(&mut chunk)?;
        if count == 0 {
            return Poll::Ready(None);
        }
        chunk.truncate(count);
        self.progress.fetch_add(count as u64, Ordering::Relaxed);
        Poll::Ready(Some(Ok(Frame::data(Bytes::from(chunk)))))
    }
}

fn file_digest(file: &mut File, bytes: u64, authorized: impl Fn() -> bool) -> io::Result<String> {
    if bytes == 0 || file.metadata()?.len() != bytes {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut digest = Blake2b512::new();
    let mut buffer = vec![0; CHUNK];
    let mut input = file.take(bytes);
    while authorized() {
        let count = input.read(&mut buffer)?;
        if count == 0 {
            if input.limit() != 0 || file.metadata()?.len() != bytes {
                return Err(io::ErrorKind::InvalidData.into());
            }
            file.rewind()?;
            return Ok(format!("{:x}", digest.finalize()));
        }
        digest.update(buffer.get(..count).ok_or(io::ErrorKind::InvalidData)?);
    }
    Err(io::ErrorKind::Interrupted.into())
}

pub(crate) fn upload(
    profile: &Profile,
    session: Session,
    step: Step,
    workspace: &RunWorkspace,
    bytes: u64,
    cancel: &Cancellation,
    progress: &TransferProgress,
) -> Result<(), TransferError> {
    use TransferError::*;
    progress.total.store(bytes, Ordering::Release);
    let mut file = File::open(workspace.candidate()).map_err(|error| OpenCandidate.local(error))?;
    let media = Media {
        extension: VideoExtension::Mkv,
        bytes,
        blake2b: file_digest(&mut file, bytes, || !cancel.is_cancelled())
            .map_err(|error| VerifyCandidate.local(error))?,
    };
    let message = request(session, step, "/worker/v1/candidate")?
        .header(CONTENT_TYPE, BINARY)
        .header(CONTENT_LENGTH, bytes)
        .header(
            MEDIA,
            serde_json::to_string(&media).map_err(|_| InvalidMetadata)?,
        )
        .body(FileBody {
            file: file.take(bytes),
            progress: Arc::clone(&progress.bytes),
            authorized: Box::new({
                let token = cancel.clone();
                move || !token.is_cancelled()
            }),
        })
        .map_err(|_| InvalidMetadata)?;
    runtime().map_err(Transport)?.block_on(bounded(
        cancel,
        || progress.observation(),
        STALL,
        exchange(profile, message, async |response| {
            if response.status() != StatusCode::NO_CONTENT
                || progress.bytes.load(Ordering::Relaxed) != bytes
                || Media::read(response.headers())? != media
            {
                return Err(ReceiptUnconfirmed);
            }
            Ok(())
        }),
    ))?
}

#[cfg(target_os = "linux")]
mod server;
#[cfg(target_os = "linux")]
pub(super) use server::serve;

#[cfg(test)]
mod tests {
    use super::super::{CLIENT_DEADLINE, MAX_RESPONSE_BYTES};
    use super::*;
    use TransferError::{Cancelled, IntegrityMismatch, Interrupted, InvalidMetadata};
    use crfty_core::{ClaimId, ExecutionSlotId, RunId};
    use crfty_engine::job::CancellationSource;
    use std::{
        fs,
        io::{BufRead, BufReader},
        net::{Ipv4Addr, TcpListener, TcpStream},
        thread,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    const STEP: Step = Step {
        slot: ExecutionSlotId(1),
        claim: ClaimId(2),
        run: RunId(3),
        number: 1,
    };

    fn session() -> serde_json::Result<Session> {
        serde_json::from_value(serde_json::to_value([0_u8; 32])?)
    }

    fn header(data: &[u8]) -> serde_json::Result<String> {
        serde_json::to_string(&Media {
            extension: VideoExtension::Mkv,
            bytes: data.len() as u64,
            blake2b: format!("{:x}", Blake2b512::digest(data)),
        })
    }

    fn exchange(
        reply: impl FnOnce(&mut BufReader<TcpStream>, &str) -> io::Result<()> + Send,
        client: impl FnOnce(&Profile) -> TestResult,
    ) -> TestResult {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let profile = Profile::new(listener.local_addr()?.port(), "a".repeat(64))?;
        thread::scope(|scope| {
            let server = scope.spawn(move || -> io::Result<()> {
                let started = Instant::now();
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                && started.elapsed() < CLIENT_DEADLINE =>
                        {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(e) => return Err(e),
                    }
                };
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(CLIENT_DEADLINE))?;
                stream.set_write_timeout(Some(CLIENT_DEADLINE))?;
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut headers)? == 0 {
                        return Err(io::Error::other("Missing media request"));
                    }
                }
                assert!(headers.contains(&format!("authorization: Bearer {}", "a".repeat(64))));
                let authority = serde_json::to_string(&Assignment {
                    session: session()?,
                    step: STEP,
                })?;
                assert!(headers.contains(&format!("crfty-assignment: {authority}\r\n")));
                reply(&mut reader, &headers)
            });
            let result = client(&profile);
            server
                .join()
                .map_err(|_| "Media test receiver panicked")??;
            result
        })
    }

    #[test]
    fn rejects_invalid_input_before_exposing_workspace() -> TestResult {
        let root = tempfile::tempdir()?;
        let scratch = Scratch::open(root.path())?;
        let cancel = CancellationSource::new().token();
        let media = header(b"abc")?;
        for (suffix, expected) in [
            ("Content-Length: 3\r\n\r\nabc".to_owned(), InvalidMetadata),
            (
                "crfty-media: {\"extension\":\"mkv\",\"bytes\":3}\r\nContent-Length: 3\r\n\r\nabc"
                    .to_owned(),
                InvalidMetadata,
            ),
            (
                format!(
                    "crfty-media: {media}\r\ncrfty-media: {media}\r\nContent-Length: 3\r\n\r\nabc"
                ),
                InvalidMetadata,
            ),
            (
                format!(
                    "Transfer-Encoding: chunked\r\nTrailer: crfty-media\r\n\r\n3\r\nabc\r\n0\r\ncrfty-media: {media}\r\n\r\n"
                ),
                InvalidMetadata,
            ),
            (
                format!("crfty-media: {media}\r\nContent-Length: 3\r\n\r\nab"),
                Interrupted,
            ),
            (
                format!("crfty-media: {media}\r\nContent-Length: 3\r\n\r\nbad"),
                IntegrityMismatch,
            ),
            (
                format!("crfty-media: {media}\r\nContent-Length: 4\r\n\r\nabcd"),
                IntegrityMismatch,
            ),
            (
                format!(
                    "crfty-media: {media}\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n1\r\nd\r\n0\r\n\r\n"
                ),
                IntegrityMismatch,
            ),
        ] {
            exchange(
                |reader, _| {
                    write!(
                        reader.get_mut(),
                        "HTTP/1.1 200 OK\r\nContent-Type: {BINARY}\r\n{suffix}"
                    )
                },
                |profile| {
                    let result = download(
                        profile,
                        session()?,
                        STEP,
                        &scratch,
                        &cancel,
                        &TransferProgress::default(),
                    );
                    assert_eq!(result.err(), Some(expected));
                    Ok(())
                },
            )?;
        }
        Ok(())
    }

    #[test]
    fn stalled_body_observes_cancellation_without_another_frame() -> TestResult {
        let root = tempfile::tempdir()?;
        let scratch = Scratch::open(root.path())?;
        let cancel = CancellationSource::new();
        exchange(
            |reader, _| {
                let media = header(b"abc")?;
                write!(
                    reader.get_mut(),
                    "HTTP/1.1 200 OK\r\nContent-Type: {BINARY}\r\ncrfty-media: {media}\r\nContent-Length: 3\r\n\r\na"
                )?;
                cancel.cancel();
                match reader.read(&mut [0]) {
                    Ok(0) => (),
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => (),
                    result => panic!("Expected the cancelled client to disconnect, got {result:?}"),
                }
                Ok(())
            },
            |profile| {
                let result = download(
                    profile,
                    session()?,
                    STEP,
                    &scratch,
                    &cancel.token(),
                    &TransferProgress::default(),
                );
                assert_eq!(result.err(), Some(Cancelled));
                Ok(())
            },
        )
    }

    #[test]
    fn media_exceeds_json_limit_and_receipt_must_match_candidate() -> TestResult {
        let root = tempfile::tempdir()?;
        let scratch = Scratch::open(root.path())?;
        let cancel = CancellationSource::new().token();
        let payload = vec![7; MAX_RESPONSE_BYTES + 1];
        let media = header(&payload)?;
        exchange(
            |reader, headers| {
                assert!(headers.starts_with("POST /worker/v1/input "));
                let stream = reader.get_mut();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {BINARY}\r\ncrfty-media: {media}\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                )?;
                stream.write_all(&payload)
            },
            |profile| {
                let progress = TransferProgress::default();
                let workspace = download(profile, session()?, STEP, &scratch, &cancel, &progress)?;
                assert_eq!(
                    progress.latest(),
                    Some((payload.len() as u64, payload.len() as u64))
                );
                assert_eq!(fs::read(workspace.input())?, payload);
                fs::write(workspace.candidate(), &payload)?;
                for valid in [false, true] {
                    exchange(
                        |reader, headers| {
                            assert!(headers.starts_with("POST /worker/v1/candidate "));
                            assert!(headers.contains(&format!("crfty-media: {media}\r\n")));
                            assert!(
                                headers.contains(&format!("content-length: {}\r\n", payload.len()))
                            );
                            let mut body = vec![0; payload.len()];
                            reader.read_exact(&mut body)?;
                            assert_eq!(body, payload);
                            let receipt = if valid {
                                media.clone()
                            } else {
                                header(b"different")?
                            };
                            write!(
                                reader.get_mut(),
                                "HTTP/1.1 204 No Content\r\ncrfty-media: {receipt}\r\n\r\n"
                            )
                        },
                        |profile| {
                            let progress = TransferProgress::default();
                            let result = upload(
                                profile,
                                session()?,
                                STEP,
                                &workspace,
                                payload.len() as u64,
                                &cancel,
                                &progress,
                            );
                            assert_eq!(result.is_ok(), valid);
                            assert_eq!(
                                progress.latest(),
                                Some((payload.len() as u64, payload.len() as u64))
                            );
                            Ok(())
                        },
                    )?;
                }
                workspace.close()?;
                Ok(())
            },
        )
    }
}
