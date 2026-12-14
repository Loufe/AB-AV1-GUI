//! Transport owns framing. Only the engine can grant a source handle, open a
//! stage, or accept a complete upload for verification.
use super::super::{Reply, authorize, full};
use super::*;
use crfty_engine::worker::WorkerPool;
use hyper::{Response, body::Incoming, header::CACHE_CONTROL};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const CONFLICT: StatusCode = StatusCode::CONFLICT;

pub(in crate::http) async fn serve(
    request: Request<Incoming>,
    credential: &HeaderValue,
    workers: &WorkerPool,
    progress: Arc<AtomicU64>,
    stop: Cancellation,
) -> Result<Reply, StatusCode> {
    authorize(&request, credential, request.uri().path())?;
    let mut assignments = request.headers().get_all("crfty-assignment").iter();
    let assignment: Assignment =
        serde_json::from_slice(assignments.next().ok_or(BAD)?.as_bytes()).map_err(|_| BAD)?;
    if assignments.next().is_some() {
        return Err(BAD);
    }
    let mut reply = if request.uri().path() == "/worker/v1/input" {
        if !request.body().is_end_stream() {
            return Err(BAD);
        }
        input(workers.clone(), assignment, progress, stop)?
    } else {
        candidate(request, workers, assignment, progress, stop).await?
    };
    reply
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(reply)
}

fn input(
    workers: WorkerPool,
    Assignment { session, step }: Assignment,
    progress: Arc<AtomicU64>,
    stop: Cancellation,
) -> Result<Reply, StatusCode> {
    let mut source = workers.open_input(session, step).map_err(|_| CONFLICT)?;
    let authorized = move || !stop.is_cancelled() && workers.authorized_input(session, step);
    let bytes = source.bytes;
    let media = Media {
        bytes,
        extension: source.extension,
        blake2b: file_digest(&mut source.file, bytes, &authorized).map_err(|_| CONFLICT)?,
    };
    Response::builder()
        .header(CONTENT_TYPE, BINARY)
        .header(CONTENT_LENGTH, bytes)
        .header(MEDIA, serde_json::to_string(&media).map_err(|_| BAD)?)
        .body(
            FileBody {
                file: source.file.take(bytes),
                progress,
                authorized: Box::new(authorized),
            }
            .boxed(),
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn candidate(
    request: Request<Incoming>,
    workers: &WorkerPool,
    Assignment { session, step }: Assignment,
    progress: Arc<AtomicU64>,
    stop: Cancellation,
) -> Result<Reply, StatusCode> {
    let media = Media::read(request.headers()).map_err(|_| BAD)?;
    if media.extension != VideoExtension::Mkv
        || request
            .headers()
            .get(CONTENT_TYPE)
            .is_none_or(|value| value != BINARY)
        || request.body().size_hint().exact() != Some(media.bytes)
    {
        return Err(BAD);
    }
    let mut digest = [0; 64];
    for (byte, pair) in digest
        .iter_mut()
        .zip(media.blake2b.as_bytes().as_chunks::<2>().0)
    {
        *byte =
            u8::from_str_radix(std::str::from_utf8(pair).map_err(|_| BAD)?, 16).map_err(|_| BAD)?;
    }
    let mut upload = workers
        .begin_upload(session, step, media.bytes, digest)
        .map_err(|_| CONFLICT)?;
    progress.store(1, Ordering::Relaxed);
    let mut body = request.into_body();
    loop {
        if stop.is_cancelled() || !upload.is_authorized() {
            return Err(CONFLICT);
        }
        let Ok(frame) = timeout(STOP_POLL, body.frame()).await else {
            continue;
        };
        let Some(frame) = frame else { break };
        let bytes = frame.map_err(|_| BAD)?.into_data().map_err(|_| BAD)?;
        upload.write_chunk(&bytes).map_err(|_| CONFLICT)?;
        progress.fetch_add(bytes.len() as u64, Ordering::Relaxed);
    }
    upload.accept().map_err(|_| CONFLICT)?;
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(MEDIA, serde_json::to_string(&media).map_err(|_| BAD)?)
        .body(full(Bytes::new()))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}
