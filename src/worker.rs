//! The render child: the service's own binary run as
//! `attricat-render __render <memory> <cpu> <max-pages> <max-output>`.
//!
//! It limits its own address space and CPU time, reads a job body on stdin
//! and writes, on stdout, either
//! - exit status 0: a JSON line `{"pages":N}` and then the output bytes, or
//! - exit status [`FAILED`]: the error as JSON.
//!
//! Anything else (a signal, a panic) is the parent's to make sense of.

use std::io::{Read, Write};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use crate::job::Job;
use crate::render::{self, Limits, RenderError};

/// The hidden subcommand that runs a render.
pub const SUBCOMMAND: &str = "__render";

/// The exit status of a render that failed and said why on stdout.
pub const FAILED: i32 = 3;

/// The line before a successful render's bytes.
#[derive(Debug, Deserialize, Serialize)]
pub struct Header {
    pub pages: usize,
}

/// The limits the parent passes as arguments.
#[derive(Clone, Copy, Debug)]
pub struct ChildLimits {
    pub memory_bytes: u64,
    pub cpu_seconds: u64,
    pub max_pages: usize,
    pub max_output_bytes: usize,
}

impl ChildLimits {
    pub fn to_args(self) -> [String; 4] {
        [
            self.memory_bytes.to_string(),
            self.cpu_seconds.to_string(),
            self.max_pages.to_string(),
            self.max_output_bytes.to_string(),
        ]
    }

    fn from_args(args: &[String]) -> Option<Self> {
        match args {
            [memory, cpu, pages, output] => Some(Self {
                memory_bytes: memory.parse().ok()?,
                cpu_seconds: cpu.parse().ok()?,
                max_pages: pages.parse().ok()?,
                max_output_bytes: output.parse().ok()?,
            }),
            _ => None,
        }
    }
}

fn set_limit(resource: libc::__rlimit_resource_t, soft: u64, hard: u64) -> std::io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: setrlimit reads the struct it is given and nothing else.
    if unsafe { libc::setrlimit(resource, &limit) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Limits this process: no core dumps, `memory` bytes of address space and
/// `cpu` seconds of CPU (SIGXCPU then, SIGKILL a second later).
fn limit_self(limits: ChildLimits) -> std::io::Result<()> {
    set_limit(libc::RLIMIT_CORE, 0, 0)?;
    // A piped core_pattern (systemd-coredump) is invoked whatever
    // RLIMIT_CORE says; a process that is not dumpable is never dumped.
    // SAFETY: PR_SET_DUMPABLE takes an integer and touches no memory.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    set_limit(libc::RLIMIT_AS, limits.memory_bytes, limits.memory_bytes)?;
    set_limit(
        libc::RLIMIT_CPU,
        limits.cpu_seconds,
        limits.cpu_seconds.saturating_add(1),
    )?;
    Ok(())
}

fn fail(error: &RenderError) -> ExitCode {
    let mut stdout = std::io::stdout().lock();
    let _ = serde_json::to_writer(&mut stdout, error);
    let _ = stdout.flush();
    ExitCode::from(FAILED as u8)
}

/// Runs a render; `args` are what follows the subcommand.
pub fn main(args: &[String]) -> ExitCode {
    let Some(limits) = ChildLimits::from_args(args) else {
        eprintln!("usage: attricat-render {SUBCOMMAND} <memory> <cpu> <max-pages> <max-output>");
        return ExitCode::from(2);
    };
    if let Err(error) = limit_self(limits) {
        return fail(&RenderError::internal(format!(
            "the render could not be limited: {error}"
        )));
    }
    let mut body = Vec::new();
    if let Err(error) = std::io::stdin().lock().read_to_end(&mut body) {
        return fail(&RenderError::internal(format!(
            "the job could not be read: {error}"
        )));
    }
    let job = match Job::parse(&body) {
        Ok(job) => job,
        Err(message) => return fail(&RenderError::internal(message)),
    };
    drop(body);
    let rendered = match render::run(
        &job,
        Limits {
            max_pages: limits.max_pages,
            max_output_bytes: limits.max_output_bytes,
        },
    ) {
        Ok(rendered) => rendered,
        Err(error) => return fail(&error),
    };
    let mut stdout = std::io::stdout().lock();
    let header = Header {
        pages: rendered.pages,
    };
    let written = serde_json::to_writer(&mut stdout, &header)
        .map_err(std::io::Error::other)
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.write_all(&rendered.bytes))
        .and_then(|()| stdout.flush());
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::from(1),
    }
}
