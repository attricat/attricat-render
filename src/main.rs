use std::process::ExitCode;

use attricat_render::config::Config;
use attricat_render::server::{self, log};
use attricat_render::worker;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(worker::SUBCOMMAND) {
        return worker::main(&args[2..]);
    }
    if args.len() > 1 {
        eprintln!("attricat-render takes no arguments; it is configured by RENDER_* variables");
        return ExitCode::from(2);
    }
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("attricat-render: {message}");
            return ExitCode::FAILURE;
        }
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("attricat-render: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        log(&[
            ("event", "start".into()),
            ("data_dir", config.data_dir.display().to_string()),
            ("concurrency", config.concurrency.to_string()),
        ]);
        let server = match server::start(config).await {
            Ok(server) => server,
            Err(error) => {
                eprintln!("attricat-render: {error}");
                return ExitCode::FAILURE;
            }
        };
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
        log(&[("event", "stop".into())]);
        server.shutdown().await;
        ExitCode::SUCCESS
    })
}
