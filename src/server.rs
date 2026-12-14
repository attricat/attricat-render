//! The HTTP service: protocol v1 under `/v1`, and `/health`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::{Body, HttpBody};
use axum::extract::{DefaultBodyLimit, Path, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};

use crate::config::Config;
use crate::job::Job;
use crate::render::RenderError;
use crate::runner::{Output, Runner};
use crate::store::{Admission, Meta, Status, Store, valid_key};
use crate::worker::ChildLimits;

/// Writes one log line: `key=value` pairs after a timestamp.
pub fn log(fields: &[(&str, String)]) {
    let mut line = format!("ts={}", crate::store::now());
    for (name, value) in fields {
        line.push(' ');
        line.push_str(name);
        line.push('=');
        line.push_str(value);
    }
    eprintln!("{line}");
}

/// Work for the render queue.
enum Work {
    /// A job stored under a key.
    Stored(String),
    /// A job from POST /v1/render, answered when done.
    Immediate(Vec<u8>, oneshot::Sender<Result<Output, RenderError>>),
}

struct App {
    store: Store,
    runner: Runner,
    queue: mpsc::UnboundedSender<Work>,
    token_digest: [u8; 32],
    max_request_bytes: usize,
}

impl App {
    async fn work(self: Arc<Self>, work: Work) {
        match work {
            Work::Stored(key) => self.run_stored(key).await,
            Work::Immediate(body, reply) => {
                let started = Instant::now();
                let result = self.runner.run(&body).await;
                log_render("-", &result, started);
                let _ = reply.send(result);
            }
        }
    }

    async fn run_stored(self: Arc<Self>, key: String) {
        let started = Instant::now();
        let app = self.clone();
        let job_key = key.clone();
        let body = tokio::task::spawn_blocking(move || {
            app.store.set_running(&job_key)?;
            app.store.request(&job_key)
        })
        .await;
        let result = match body {
            Ok(Ok(body)) => self.runner.run(&body).await,
            Ok(Err(error)) => Err(RenderError::internal(format!(
                "the job could not be read: {error}"
            ))),
            Err(error) => Err(RenderError::internal(error.to_string())),
        };
        log_render(&key, &result, started);
        let app = self.clone();
        let saved = tokio::task::spawn_blocking(move || {
            let media_type = media_type_of(&result);
            app.store.finish(
                &key,
                result
                    .as_ref()
                    .map(|output| (output.bytes.as_slice(), output.pages, media_type))
                    .map_err(Clone::clone),
            )
        })
        .await;
        if let Ok(Err(error)) | Err(error) = saved.map_err(std::io::Error::other) {
            log(&[
                ("event", "store_error".into()),
                ("message", format!("{error:?}")),
            ]);
        }
    }
}

/// The media type of a render's output, from its bytes.
fn media_type_of(result: &Result<Output, RenderError>) -> &'static str {
    match result {
        Ok(output) if output.bytes.starts_with(b"\x89PNG") => "image/png",
        _ => "application/pdf",
    }
}

fn log_render(key: &str, result: &Result<Output, RenderError>, started: Instant) {
    let mut fields = vec![
        ("event", "render".to_owned()),
        ("key", key.to_owned()),
        ("duration_ms", started.elapsed().as_millis().to_string()),
    ];
    match result {
        Ok(output) => {
            fields.push(("status", "done".into()));
            fields.push(("pages", output.pages.to_string()));
            fields.push(("bytes", output.bytes.len().to_string()));
        }
        Err(error) => {
            fields.push(("status", "failed".into()));
            fields.push(("code", error.code.as_str().into()));
        }
    }
    log(&fields);
}

/// A running service.
pub struct Server {
    pub addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    serve: JoinHandle<()>,
    background: Vec<JoinHandle<()>>,
}

impl Server {
    /// Stops accepting requests and stops the queue; running renders are
    /// killed and stay queued for the next start.
    pub async fn shutdown(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        for task in &self.background {
            task.abort();
        }
        for task in self.background.drain(..) {
            let _ = task.await;
        }
        let _ = (&mut self.serve).await;
    }

    /// Waits until the server stops.
    pub async fn wait(&mut self) {
        let _ = (&mut self.serve).await;
    }
}

/// Opens the store, queues its unfinished jobs and starts serving.
pub async fn start(config: Config) -> std::io::Result<Server> {
    let retention = config.retention.as_secs();
    let data_dir = config.data_dir.clone();
    let (store, pending) =
        tokio::task::spawn_blocking(move || Store::open(&data_dir, retention)).await??;
    let (queue, mut receiver) = mpsc::unbounded_channel();
    for key in pending {
        log(&[("event", "requeue".into()), ("key", key.clone())]);
        let _ = queue.send(Work::Stored(key));
    }
    let app = Arc::new(App {
        store,
        runner: Runner {
            program: config.program.clone(),
            limits: ChildLimits {
                memory_bytes: config.memory_bytes,
                cpu_seconds: config.cpu_seconds,
                max_pages: config.max_pages,
                max_output_bytes: config.max_output_bytes,
            },
            timeout: config.timeout,
        },
        queue,
        token_digest: Sha256::digest(config.token.as_bytes()).into(),
        max_request_bytes: config.max_request_bytes,
    });

    // The queue: jobs start in the order they came, at most `concurrency`
    // at once. Dropping the task drops its renders, which kills them.
    let semaphore = Arc::new(Semaphore::new(config.concurrency));
    let dispatcher = {
        let app = app.clone();
        tokio::spawn(async move {
            let mut running = JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = running.join_next(), if !running.is_empty() => {}
                    work = receiver.recv() => {
                        let Some(work) = work else { break };
                        let permit = semaphore.clone().acquire_owned().await.expect("open semaphore");
                        let app = app.clone();
                        running.spawn(async move {
                            app.work(work).await;
                            drop(permit);
                        });
                    }
                }
            }
            while running.join_next().await.is_some() {}
        })
    };
    let sweeper = {
        let app = app.clone();
        let interval = config.sweep_interval;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                let app = app.clone();
                if let Ok(swept) = tokio::task::spawn_blocking(move || app.store.sweep()).await
                    && swept > 0
                {
                    log(&[("event", "sweep".into()), ("deleted", swept.to_string())]);
                }
            }
        })
    };

    let v1 = Router::new()
        .route("/renders/{key}", put(put_render).get(get_render))
        .route("/renders/{key}/output", get(get_output))
        .route("/render", post(post_render))
        .route_layer(middleware::from_fn_with_state(app.clone(), authorize));
    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .nest("/v1", v1)
        .fallback(|| async { error_json(StatusCode::NOT_FOUND, json!({ "error": "not_found" })) })
        .layer(DefaultBodyLimit::disable())
        .layer(middleware::from_fn(log_request))
        .with_state(app);

    let listener = tokio::net::TcpListener::bind(config.bind).await?;
    let addr = listener.local_addr()?;
    let (shutdown, stopped) = oneshot::channel::<()>();
    let serve = tokio::spawn(async move {
        let result = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await;
        if let Err(error) = result {
            log(&[
                ("event", "serve_error".into()),
                ("message", error.to_string()),
            ]);
        }
    });
    log(&[("event", "listening".into()), ("addr", addr.to_string())]);
    Ok(Server {
        addr,
        shutdown: Some(shutdown),
        serve,
        background: vec![dispatcher, sweeper],
    })
}

fn error_json(status: StatusCode, body: serde_json::Value) -> Response {
    (status, axum::Json(body)).into_response()
}

fn invalid(message: impl Into<String>) -> Response {
    error_json(
        StatusCode::BAD_REQUEST,
        json!({ "error": "invalid_request", "message": message.into() }),
    )
}

fn internal(message: impl std::fmt::Display) -> Response {
    error_json(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!({ "error": "internal", "message": message.to_string() }),
    )
}

/// Compares two digests in time independent of where they differ.
fn same_digest(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let difference = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(difference) == 0
}

async fn authorize(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("");
    // Hashing first makes the comparison independent of the token's length.
    let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
    if presented.is_empty() || !same_digest(&digest, &app.token_digest) {
        let mut response = error_json(StatusCode::UNAUTHORIZED, json!({ "error": "unauthorized" }));
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        return response;
    }
    next.run(request).await
}

async fn log_request(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    let key = path
        .strip_prefix("/v1/renders/")
        .map(|rest| rest.split('/').next().unwrap_or_default().to_owned())
        .unwrap_or_else(|| "-".into());
    let response = next.run(request).await;
    let bytes = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .or_else(|| response.body().size_hint().exact().map(|n| n.to_string()))
        .unwrap_or_else(|| "-".into());
    log(&[
        ("event", "request".into()),
        ("method", method),
        ("path", path),
        ("key", key),
        ("status", response.status().as_u16().to_string()),
        ("duration_ms", started.elapsed().as_millis().to_string()),
        ("bytes", bytes),
    ]);
    response
}

/// The request body, or the 413 for one over the limit.
async fn read_body(app: &App, request: Request) -> Result<Vec<u8>, Response> {
    let too_large = || {
        error_json(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({
                "error": "too_large",
                "message": format!("the request is larger than {} bytes", app.max_request_bytes),
            }),
        )
    };
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > app.max_request_bytes as u64) {
        return Err(too_large());
    }
    axum::body::to_bytes(request.into_body(), app.max_request_bytes)
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|_| too_large())
}

fn status_body(key: &str, status: Status) -> Response {
    let code = if status.finished() {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    (
        code,
        axum::Json(json!({ "key": key, "status": status.as_str() })),
    )
        .into_response()
}

async fn put_render(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    request: Request,
) -> Response {
    if !valid_key(&key) {
        return invalid("the key must match ^[A-Za-z0-9._-]{1,128}$");
    }
    let body = match read_body(&app, request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Err(message) = Job::parse(&body) {
        return invalid(message);
    }
    let stored = {
        let app = app.clone();
        let key = key.clone();
        tokio::task::spawn_blocking(move || app.store.put(&key, &body)).await
    };
    match stored {
        Ok(Ok(Admission::New)) => {
            let _ = app.queue.send(Work::Stored(key.clone()));
            status_body(&key, Status::Queued)
        }
        Ok(Ok(Admission::Same(status))) => status_body(&key, status),
        Ok(Ok(Admission::Conflict)) => {
            error_json(StatusCode::CONFLICT, json!({ "error": "key_reused" }))
        }
        Ok(Err(error)) => internal(format!("the job could not be stored: {error}")),
        Err(error) => internal(error),
    }
}

fn not_found() -> Response {
    error_json(StatusCode::NOT_FOUND, json!({ "error": "not_found" }))
}

fn meta_json(meta: &Meta) -> serde_json::Value {
    json!({
        "key": meta.key,
        "status": meta.status.as_str(),
        "pages": meta.pages,
        "bytes": meta.bytes,
        "sha256": meta.sha256,
        "media_type": meta.media_type,
        "error": meta.error,
    })
}

async fn get_render(State(app): State<Arc<App>>, Path(key): Path<String>) -> Response {
    match app.store.get(&key) {
        Some(meta) => (StatusCode::OK, axum::Json(meta_json(&meta))).into_response(),
        None => not_found(),
    }
}

/// What a `Range` header asks for, of a body of a known length.
#[derive(Debug, PartialEq, Eq)]
pub enum RangeRequest {
    /// No usable range: send everything.
    Full,
    /// Bytes `start..=end`.
    Partial { start: u64, end: u64 },
    /// A range wholly past the end: 416.
    Unsatisfiable,
}

/// Reads a `Range` header for a body of `length` bytes. Only a single
/// `bytes=a-b`, `bytes=a-` or `bytes=-n` is honoured; anything else is
/// answered with the whole body.
pub fn parse_range(value: &str, length: u64) -> RangeRequest {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeRequest::Full;
    };
    if spec.contains(',') {
        return RangeRequest::Full;
    }
    let Some((first, last)) = spec.trim().split_once('-') else {
        return RangeRequest::Full;
    };
    let (first, last) = (first.trim(), last.trim());
    let number = |text: &str| -> Option<u64> {
        (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    };
    match (first, last) {
        ("", "") => RangeRequest::Full,
        ("", suffix) => match number(suffix) {
            None => RangeRequest::Full,
            Some(0) => RangeRequest::Unsatisfiable,
            Some(_) if length == 0 => RangeRequest::Unsatisfiable,
            Some(suffix) => RangeRequest::Partial {
                start: length - suffix.min(length),
                end: length - 1,
            },
        },
        (first, "") => match number(first) {
            None => RangeRequest::Full,
            Some(start) if start >= length => RangeRequest::Unsatisfiable,
            Some(start) => RangeRequest::Partial {
                start,
                end: length - 1,
            },
        },
        (first, last) => match (number(first), number(last)) {
            (Some(start), Some(end)) if start <= end => {
                if start >= length {
                    RangeRequest::Unsatisfiable
                } else {
                    RangeRequest::Partial {
                        start,
                        end: end.min(length - 1),
                    }
                }
            }
            _ => RangeRequest::Full,
        },
    }
}

/// Whether an `If-Match` value lets a request on `etag` through.
pub fn if_match(value: &str, etag: &str) -> bool {
    value.trim() == "*" || value.split(',').any(|tag| tag.trim() == etag)
}

fn output_headers(headers: &mut HeaderMap, media_type: &'static str, etag: &str, length: u64) {
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(media_type));
    if let Ok(etag) = HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, etag);
    }
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
}

fn media_type(name: Option<&str>) -> &'static str {
    match name {
        Some("image/png") => "image/png",
        _ => "application/pdf",
    }
}

async fn get_output(
    State(app): State<Arc<App>>,
    Path(key): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(meta) = app.store.get(&key) else {
        return not_found();
    };
    if meta.status != Status::Done {
        return error_json(
            StatusCode::CONFLICT,
            json!({ "error": "not_ready", "status": meta.status.as_str() }),
        );
    }
    let etag = format!("\"{}\"", meta.sha256.as_deref().unwrap_or_default());
    let header_text = |name| {
        headers
            .get(name)
            .and_then(|value: &HeaderValue| value.to_str().ok())
    };
    let precondition_failed = || {
        error_json(
            StatusCode::PRECONDITION_FAILED,
            json!({ "error": "precondition_failed", "etag": etag }),
        )
    };
    if let Some(value) = header_text(header::IF_MATCH)
        && !if_match(value, &etag)
    {
        return precondition_failed();
    }
    if let Some(value) = header_text(header::IF_RANGE)
        && value.trim() != etag
    {
        return precondition_failed();
    }

    let mut file = match tokio::fs::File::open(app.store.output_path(&key)).await {
        Ok(file) => file,
        // Swept between the status and the open.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return not_found(),
        Err(error) => return internal(error),
    };
    let length = match file.metadata().await {
        Ok(metadata) => metadata.len(),
        Err(error) => return internal(error),
    };
    let media_type = media_type(meta.media_type.as_deref());
    let range =
        header_text(header::RANGE).map_or(RangeRequest::Full, |value| parse_range(value, length));
    match range {
        RangeRequest::Full => {
            let mut response =
                Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(file)));
            output_headers(response.headers_mut(), media_type, &etag, length);
            response
        }
        RangeRequest::Partial { start, end } => {
            if let Err(error) = file.seek(std::io::SeekFrom::Start(start)).await {
                return internal(error);
            }
            let count = end - start + 1;
            let mut response = Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(
                file.take(count),
            )));
            *response.status_mut() = StatusCode::PARTIAL_CONTENT;
            output_headers(response.headers_mut(), media_type, &etag, count);
            if let Ok(value) = HeaderValue::from_str(&format!("bytes {start}-{end}/{length}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            response
        }
        RangeRequest::Unsatisfiable => {
            let mut response = (
                StatusCode::RANGE_NOT_SATISFIABLE,
                axum::Json(json!({ "error": "range_not_satisfiable" })),
            )
                .into_response();
            if let Ok(value) = HeaderValue::from_str(&format!("bytes */{length}")) {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
            response
        }
    }
}

async fn post_render(State(app): State<Arc<App>>, request: Request) -> Response {
    let body = match read_body(&app, request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Err(message) = Job::parse(&body) {
        return invalid(message);
    }
    let (reply, answer) = oneshot::channel();
    if app.queue.send(Work::Immediate(body, reply)).is_err() {
        return internal("the render queue is closed");
    }
    let result = match answer.await {
        Ok(result) => result,
        Err(_) => return internal("the render was dropped"),
    };
    let media_type = media_type_of(&result);
    match result {
        Ok(output) => {
            let etag = format!("\"{}\"", crate::store::sha256_hex(&output.bytes));
            let length = output.bytes.len() as u64;
            let mut response = Response::new(Body::from(output.bytes));
            output_headers(response.headers_mut(), media_type, &etag, length);
            response
        }
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, axum::Json(error)).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_parsed() {
        use RangeRequest::*;
        let p = |value| parse_range(value, 100);
        assert_eq!(p("bytes=0-9"), Partial { start: 0, end: 9 });
        assert_eq!(p("bytes=10-"), Partial { start: 10, end: 99 });
        assert_eq!(p("bytes=90-200"), Partial { start: 90, end: 99 });
        assert_eq!(p("bytes=-5"), Partial { start: 95, end: 99 });
        assert_eq!(p("bytes=-500"), Partial { start: 0, end: 99 });
        assert_eq!(p("bytes=99-99"), Partial { start: 99, end: 99 });
        assert_eq!(p(" bytes=1-2 "), Partial { start: 1, end: 2 });
        assert_eq!(p("bytes=100-"), Unsatisfiable);
        assert_eq!(p("bytes=100-200"), Unsatisfiable);
        assert_eq!(p("bytes=-0"), Unsatisfiable);
        assert_eq!(p("bytes=5-1"), Full);
        assert_eq!(p("bytes=0-1,5-9"), Full);
        assert_eq!(p("items=0-1"), Full);
        assert_eq!(p("bytes=a-b"), Full);
        assert_eq!(p("bytes=-"), Full);
        assert_eq!(p("bytes=+1-2"), Full);
        assert_eq!(parse_range("bytes=0-", 0), Unsatisfiable);
        assert_eq!(parse_range("bytes=-1", 0), Unsatisfiable);
    }

    #[test]
    fn if_match_takes_the_etag_or_a_star() {
        assert!(if_match("\"ab\"", "\"ab\""));
        assert!(if_match("\"x\", \"ab\"", "\"ab\""));
        assert!(if_match("*", "\"ab\""));
        assert!(!if_match("\"x\"", "\"ab\""));
        assert!(!if_match("W/\"ab\"", "\"ab\""));
    }

    #[test]
    fn digests_compare_whole() {
        let a = [7u8; 32];
        let mut b = a;
        assert!(same_digest(&a, &b));
        b[31] = 0;
        assert!(!same_digest(&a, &b));
    }
}
