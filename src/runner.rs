//! Running a render in a child process and reading what it says.

use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::render::RenderError;
use crate::worker::{ChildLimits, FAILED, Header, SUBCOMMAND};

/// How to run a render child.
#[derive(Clone, Debug)]
pub struct Runner {
    /// The binary to run: this service's own.
    pub program: PathBuf,
    pub limits: ChildLimits,
    /// Wall time before the child is killed.
    pub timeout: Duration,
}

/// A render's result, as the child gave it.
#[derive(Debug)]
pub struct Output {
    pub bytes: Vec<u8>,
    pub pages: usize,
}

/// How much of the child's stderr is kept, to tell why it died.
const STDERR_KEPT: u64 = 64 * 1024;

impl Runner {
    /// Renders a job body in a child process.
    pub async fn run(&self, body: &[u8]) -> Result<Output, RenderError> {
        let mut child = Command::new(&self.program)
            .arg(SUBCOMMAND)
            .args(self.limits.to_args())
            // Nothing of the server's environment (its token least of all)
            // reaches the child. One thread, few malloc arenas: address
            // space is limited, and every thread's arena reserves some.
            .env_clear()
            .env("RAYON_NUM_THREADS", "1")
            .env("MALLOC_ARENA_MAX", "2")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                RenderError::internal(format!("the renderer could not start: {error}"))
            })?;

        let mut stdin = child.stdin.take().expect("piped stdin");
        let body = body.to_vec();
        let writer = tokio::spawn(async move {
            // A child that dies early closes the pipe; its status says why.
            let _ = stdin.write_all(&body).await;
        });
        let stdout = child.stdout.take().expect("piped stdout");
        let stdout_limit = self.limits.max_output_bytes as u64 + 4096;
        let reader = tokio::spawn(async move {
            let mut out = Vec::new();
            let result = stdout.take(stdout_limit).read_to_end(&mut out).await;
            result.map(|_| out)
        });
        let stderr = child.stderr.take().expect("piped stderr");
        let errors = tokio::spawn(async move {
            let mut out = Vec::new();
            let _ = stderr.take(STDERR_KEPT).read_to_end(&mut out).await;
            String::from_utf8_lossy(&out).into_owned()
        });

        let status = match tokio::time::timeout(self.timeout, child.wait()).await {
            Ok(status) => status.map_err(|error| {
                RenderError::internal(format!("the renderer could not be awaited: {error}"))
            })?,
            Err(_) => {
                let _ = child.kill().await;
                writer.abort();
                reader.abort();
                errors.abort();
                return Err(RenderError::limit(format!(
                    "the render took longer than {} seconds",
                    self.timeout.as_secs_f64()
                )));
            }
        };
        let _ = writer.await;
        let stdout = reader
            .await
            .map_err(|error| RenderError::internal(error.to_string()))?
            .map_err(|error| RenderError::internal(format!("the render's output: {error}")))?;
        let stderr = errors.await.unwrap_or_default();

        match (status.code(), status.signal()) {
            (Some(0), _) => {
                let newline = stdout
                    .iter()
                    .position(|&byte| byte == b'\n')
                    .ok_or_else(|| RenderError::internal("the renderer said nothing"))?;
                let header: Header = serde_json::from_slice(&stdout[..newline])
                    .map_err(|error| RenderError::internal(format!("the renderer: {error}")))?;
                Ok(Output {
                    bytes: stdout[newline + 1..].to_vec(),
                    pages: header.pages,
                })
            }
            (Some(FAILED), _) => Err(serde_json::from_slice(&stdout).unwrap_or_else(|error| {
                RenderError::internal(format!("the renderer's error could not be read: {error}"))
            })),
            (_, Some(libc::SIGXCPU)) | (_, Some(libc::SIGKILL)) => {
                Err(RenderError::limit(format!(
                    "the render used more than {} seconds of CPU time or was killed",
                    self.limits.cpu_seconds
                )))
            }
            _ if stderr.contains("memory allocation of") || stderr.contains("out of memory") => {
                Err(RenderError::limit(format!(
                    "the render used more than {} bytes of memory",
                    self.limits.memory_bytes
                )))
            }
            _ if stderr.contains("has overflowed its stack") => Err(RenderError::limit(
                "the render nested too deeply and overflowed its stack",
            )),
            (code, signal) => {
                // The first line of a panic says enough; it holds no
                // document contents beyond what Typst put in a message.
                let first = stderr.lines().find(|line| !line.trim().is_empty());
                Err(RenderError::internal(match (code, signal, first) {
                    (_, _, Some(line)) => format!("the renderer failed: {line}"),
                    (Some(code), _, None) => format!("the renderer exited with status {code}"),
                    (_, Some(signal), None) => format!("the renderer died of signal {signal}"),
                    _ => "the renderer failed".to_owned(),
                }))
            }
        }
    }
}
