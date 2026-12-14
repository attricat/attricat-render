//! The service over HTTP, started in-process on an ephemeral port. Renders
//! run in child processes of the built binary, as in production.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use attricat_render::config::Config;
use attricat_render::merge::page_count;
use attricat_render::server::{self, Server};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const TOKEN: &str = "test-token";

fn data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "attricat-render-test-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn config(data_dir: PathBuf) -> Config {
    Config {
        token: TOKEN.into(),
        bind: "127.0.0.1:0".parse().unwrap(),
        data_dir,
        concurrency: 2,
        max_request_bytes: 1 << 20,
        max_output_bytes: 64 << 20,
        max_pages: 500,
        memory_bytes: 512 << 20,
        cpu_seconds: 30,
        timeout: Duration::from_secs(60),
        retention: Duration::from_secs(3600),
        sweep_interval: Duration::from_secs(60),
        program: PathBuf::from(env!("CARGO_BIN_EXE_attricat-render")),
    }
}

struct Service {
    server: Server,
    base: String,
    client: Client,
}

impl Service {
    async fn start(config: Config) -> Self {
        let server = server::start(config).await.unwrap();
        let base = format!("http://{}", server.addr);
        Service {
            server,
            base,
            client: Client::new(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn put(&self, key: &str, body: &Value) -> (StatusCode, Value) {
        let response = self
            .client
            .put(self.url(&format!("/v1/renders/{key}")))
            .bearer_auth(TOKEN)
            .body(serde_json::to_vec(body).unwrap())
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn status(&self, key: &str) -> (StatusCode, Value) {
        let response = self
            .client
            .get(self.url(&format!("/v1/renders/{key}")))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    /// Polls until the job is done or failed.
    async fn finished(&self, key: &str, within: Duration) -> Value {
        let started = Instant::now();
        loop {
            let (code, body) = self.status(key).await;
            assert_eq!(code, StatusCode::OK, "{body}");
            if body["status"] == "done" || body["status"] == "failed" {
                return body;
            }
            assert!(started.elapsed() < within, "still {body} after {within:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn output(&self, key: &str) -> reqwest::Response {
        self.client
            .get(self.url(&format!("/v1/renders/{key}/output")))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
    }
}

fn job(sources: &[&str], output: Value) -> Value {
    let documents: Vec<Value> = sources
        .iter()
        .map(|source| json!({ "source": { "main": "main.typ", "files": { "main.typ": source } } }))
        .collect();
    json!({ "documents": documents, "output": output })
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

const ONE_PAGE: &str = "#set document(title: \"One\")\n#set text(font: \"IBM Plex Sans\")\n= Datasheet\nHello from *attricat-render*.";

#[tokio::test]
async fn a_pdf_is_queued_polled_and_fetched_in_ranges() {
    let service = Service::start(config(data_dir("pdf"))).await;
    let body = job(&[ONE_PAGE], json!({ "format": "pdf", "title": "One" }));
    let (code, answer) = service.put("one", &body).await;
    assert_eq!(code, StatusCode::ACCEPTED);
    assert_eq!(answer, json!({ "key": "one", "status": "queued" }));

    let status = service.finished("one", Duration::from_secs(30)).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["pages"], 1);
    assert_eq!(status["media_type"], "application/pdf");
    assert_eq!(status["error"], Value::Null);

    let response = service.output("one").await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    let bytes = response.bytes().await.unwrap();
    assert!(bytes.starts_with(b"%PDF"));
    let sha = sha256_hex(&bytes);
    assert_eq!(status["sha256"], sha);
    assert_eq!(status["bytes"], bytes.len());
    assert_eq!(headers["etag"], format!("\"{sha}\""));
    assert_eq!(headers["content-type"], "application/pdf");
    assert_eq!(headers["accept-ranges"], "bytes");
    assert_eq!(headers["content-length"], bytes.len().to_string());

    // A slice, and the rest from an offset, guarded by the ETag.
    let response = service
        .client
        .get(service.url("/v1/renders/one/output"))
        .bearer_auth(TOKEN)
        .header("Range", "bytes=10-99")
        .header("If-Range", format!("\"{sha}\""))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers()["content-range"],
        format!("bytes 10-99/{}", bytes.len())
    );
    assert_eq!(response.bytes().await.unwrap(), bytes[10..100]);
    let response = service
        .client
        .get(service.url("/v1/renders/one/output"))
        .bearer_auth(TOKEN)
        .header("Range", "bytes=100-")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.bytes().await.unwrap(), bytes[100..]);

    // A stale ETag is refused.
    for name in ["If-Range", "If-Match"] {
        let response = service
            .client
            .get(service.url("/v1/renders/one/output"))
            .bearer_auth(TOKEN)
            .header("Range", "bytes=0-9")
            .header(name, "\"0000\"")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::PRECONDITION_FAILED, "{name}");
    }

    // The same key and body again: the status, not a second job.
    let (code, answer) = service.put("one", &body).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(answer, json!({ "key": "one", "status": "done" }));

    // Unknown keys.
    assert_eq!(service.status("nope").await.0, StatusCode::NOT_FOUND);
    assert_eq!(service.output("nope").await.status(), StatusCode::NOT_FOUND);
    service.server.shutdown().await;
}

#[tokio::test]
async fn several_documents_merge_into_one_pdf() {
    let service = Service::start(config(data_dir("merge"))).await;
    let long = "#set text(font: \"IBM Plex Sans\")\n".to_owned()
        + &"A paragraph that repeats.\n\n".repeat(120);
    let short = "Short.";
    // Each on its own, to know their page counts.
    let mut expected = 0;
    for (index, source) in [long.as_str(), short].iter().enumerate() {
        let key = format!("part-{index}");
        service
            .put(&key, &job(&[source], json!({ "format": "pdf" })))
            .await;
        let status = service.finished(&key, Duration::from_secs(30)).await;
        expected += status["pages"].as_u64().unwrap();
    }
    assert!(expected >= 3);

    let body = job(
        &[&long, short],
        json!({ "format": "pdf", "title": "Datasheets" }),
    );
    service.put("merged", &body).await;
    let status = service.finished("merged", Duration::from_secs(30)).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["pages"], expected);
    let bytes = service.output("merged").await.bytes().await.unwrap();
    assert!(bytes.starts_with(b"%PDF"));
    assert_eq!(page_count(&bytes).unwrap() as u64, expected);
    service.server.shutdown().await;
}

#[tokio::test]
async fn a_png_is_rendered() {
    let service = Service::start(config(data_dir("png"))).await;
    let mut body = job(
        &["#set page(width: 100pt, height: 50pt)\nHi #pagebreak() There"],
        json!({ "format": "png" }),
    );
    body["png"] = json!({ "page": 2, "ppi": 72 });
    service.put("png", &body).await;
    let status = service.finished("png", Duration::from_secs(30)).await;
    assert_eq!(status["status"], "done", "{status}");
    assert_eq!(status["media_type"], "image/png");
    let response = service.output("png").await;
    assert_eq!(response.headers()["content-type"], "image/png");
    let bytes = response.bytes().await.unwrap();
    assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    // 100pt by 50pt at 72 ppi.
    assert_eq!(&bytes[16..24], &[0, 0, 0, 100, 0, 0, 0, 50]);
    service.server.shutdown().await;
}

#[tokio::test]
async fn source_errors_say_where() {
    let service = Service::start(config(data_dir("errors"))).await;
    let body = job(
        &["Fine.", "Line one\n\nLine three #let x = ("],
        json!({ "format": "pdf" }),
    );
    service.put("syntax", &body).await;
    let status = service.finished("syntax", Duration::from_secs(30)).await;
    assert_eq!(status["status"], "failed");
    let error = &status["error"];
    assert_eq!(error["code"], "source_error", "{error}");
    assert_eq!(error["document"], 1);
    assert_eq!(error["line"], 3);
    assert!(error["column"].as_u64().unwrap() >= 1, "{error}");
    assert!(!error["message"].as_str().unwrap().is_empty());

    let response = service.output("syntax").await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let answer: Value = response.json().await.unwrap();
    assert_eq!(answer, json!({ "error": "not_ready", "status": "failed" }));

    let body = job(
        &["#import \"@preview/x:0.1.0\": *\nHi"],
        json!({ "format": "pdf" }),
    );
    service.put("package", &body).await;
    let status = service.finished("package", Duration::from_secs(30)).await;
    assert_eq!(status["error"]["code"], "source_error", "{status}");
    assert_eq!(status["error"]["line"], 1);
    service.server.shutdown().await;
}

#[tokio::test]
async fn an_endless_render_is_killed() {
    let mut config = config(data_dir("loop"));
    config.cpu_seconds = 2;
    config.timeout = Duration::from_secs(4);
    let service = Service::start(config).await;
    let endless = "#let n = 0\n#for i in range(100000) { for j in range(100000) { n += 1 } }\n#n";
    service
        .put("loop", &job(&[endless], json!({ "format": "pdf" })))
        .await;
    let started = Instant::now();
    let status = service.finished("loop", Duration::from_secs(10)).await;
    assert_eq!(status["status"], "failed");
    assert_eq!(status["error"]["code"], "limit_exceeded", "{status}");
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "{:?}",
        started.elapsed()
    );

    // Wall time alone ends it too.
    let mut config = self::config(data_dir("wall"));
    config.cpu_seconds = 30;
    config.timeout = Duration::from_secs(1);
    let wall = Service::start(config).await;
    let response = wall
        .client
        .post(wall.url("/v1/render"))
        .bearer_auth(TOKEN)
        .json(&job(&[endless], json!({ "format": "pdf" })))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["code"], "limit_exceeded", "{error}");
    wall.server.shutdown().await;
    service.server.shutdown().await;
}

#[tokio::test]
async fn memory_is_limited() {
    let mut config = config(data_dir("memory"));
    config.memory_bytes = 256 << 20;
    let service = Service::start(config).await;
    let hungry = "#let a = range(100000000)\n#a.len()";
    let response = service
        .client
        .post(service.url("/v1/render"))
        .bearer_auth(TOKEN)
        .json(&job(&[hungry], json!({ "format": "pdf" })))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["code"], "limit_exceeded", "{error}");
    service.server.shutdown().await;
}

#[tokio::test]
async fn requests_need_the_token() {
    let service = Service::start(config(data_dir("auth"))).await;
    let health = service
        .client
        .get(service.url("/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(health.text().await.unwrap(), "ok");
    for token in [Some("wrong"), Some(""), None] {
        let mut request = service.client.get(service.url("/v1/renders/x"));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{token:?}");
    }
    let response = service
        .client
        .put(service.url("/v1/renders/x"))
        .header("Authorization", format!("Basic {TOKEN}"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    service.server.shutdown().await;
}

#[tokio::test]
async fn bad_requests_are_refused() {
    let service = Service::start(config(data_dir("bad"))).await;
    let mut body = job(&["x"], json!({ "format": "pdf" }));
    body["extra"] = json!(true);
    let (code, answer) = service.put("bad", &body).await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
    assert_eq!(answer["error"], "invalid_request");
    assert!(answer["message"].as_str().unwrap().contains("extra"));

    let (code, _) = service
        .put("bad", &job(&["x"], json!({ "format": "pdf" })))
        .await;
    assert_eq!(code, StatusCode::ACCEPTED);
    let (code, _) = service
        .put("bad%2F..", &job(&["x"], json!({ "format": "pdf" })))
        .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);

    let huge = "x".repeat(2 << 20);
    let response = service
        .client
        .put(service.url("/v1/renders/huge"))
        .bearer_auth(TOKEN)
        .body(huge)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    service.server.shutdown().await;
}

#[tokio::test]
async fn a_key_with_another_body_is_a_conflict() {
    let service = Service::start(config(data_dir("conflict"))).await;
    let first = job(&["First"], json!({ "format": "pdf" }));
    assert_eq!(service.put("k", &first).await.0, StatusCode::ACCEPTED);
    let (code, answer) = service
        .put("k", &job(&["Second"], json!({ "format": "pdf" })))
        .await;
    assert_eq!(code, StatusCode::CONFLICT);
    assert_eq!(answer, json!({ "error": "key_reused" }));
    // An Idempotency-Key header changes nothing.
    let response = service
        .client
        .put(service.url("/v1/renders/k"))
        .bearer_auth(TOKEN)
        .header("Idempotency-Key", "whatever")
        .body(serde_json::to_vec(&first).unwrap())
        .send()
        .await
        .unwrap();
    assert!(
        [StatusCode::OK, StatusCode::ACCEPTED].contains(&response.status()),
        "{}",
        response.status()
    );
    service.server.shutdown().await;
}

#[tokio::test]
async fn post_render_answers_with_the_bytes() {
    let service = Service::start(config(data_dir("post"))).await;
    let body = job(&[ONE_PAGE], json!({ "format": "pdf" }));
    let response = service
        .client
        .post(service.url("/v1/render"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/pdf");
    let etag = response.headers()["etag"].to_str().unwrap().to_owned();
    let bytes = response.bytes().await.unwrap();
    assert!(bytes.starts_with(b"%PDF"));
    assert_eq!(etag, format!("\"{}\"", sha256_hex(&bytes)));

    // The same body twice gives the same bytes.
    let again = service
        .client
        .post(service.url("/v1/render"))
        .bearer_auth(TOKEN)
        .json(&body)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(again, bytes);

    let response = service
        .client
        .post(service.url("/v1/render"))
        .bearer_auth(TOKEN)
        .json(&job(&["#let = "], json!({ "format": "pdf" })))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let error: Value = response.json().await.unwrap();
    assert_eq!(error["code"], "source_error", "{error}");
    assert_eq!(error["line"], 1);
    service.server.shutdown().await;
}

#[tokio::test]
async fn a_restart_keeps_finished_results_and_queued_jobs() {
    let dir = data_dir("restart");
    let service = Service::start(config(dir.clone())).await;
    service
        .put("kept", &job(&[ONE_PAGE], json!({ "format": "pdf" })))
        .await;
    let before = service.finished("kept", Duration::from_secs(30)).await;
    assert_eq!(before["status"], "done");
    service.server.shutdown().await;

    let service = Service::start(config(dir.clone())).await;
    let (code, after) = service.status("kept").await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(after, before);
    let bytes = service.output("kept").await.bytes().await.unwrap();
    assert_eq!(sha256_hex(&bytes), before["sha256"]);
    service.server.shutdown().await;

    // A job stopped while queued runs after the next start. A long render
    // and one slot keep the second job waiting.
    let mut slow = config(dir.clone());
    slow.concurrency = 1;
    slow.cpu_seconds = 3;
    slow.timeout = Duration::from_secs(3);
    let service = Service::start(slow).await;
    let endless = "#let n = 0\n#for i in range(100000) { for j in range(100000) { n += 1 } }";
    service
        .put("slow", &job(&[endless], json!({ "format": "pdf" })))
        .await;
    service
        .put("waiting", &job(&[ONE_PAGE], json!({ "format": "pdf" })))
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(service.status("waiting").await.1["status"], "queued");
    service.server.shutdown().await;

    let service = Service::start(config(dir)).await;
    let status = service.finished("waiting", Duration::from_secs(30)).await;
    assert_eq!(status["status"], "done");
    service.server.shutdown().await;
}
