mod check_image;
mod config;
mod harness;
mod heartbeat;
mod matara;
mod prompt;
mod ready;
mod relay;
mod retry;
mod runner;
mod session;
mod skills;
mod spend;
mod transcript;

use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--check-image")
    {
        return check_image::run();
    }
    let config = match config::from_vars(|k| std::env::var(k).ok()) {
        Ok(c) => c,
        Err(errors) => {
            for e in errors {
                eprintln!("error: {e}");
            }
            return ExitCode::FAILURE;
        }
    };
    for name in config::CREDENTIALS {
        unsafe { std::env::remove_var(name) };
    }
    let filter = EnvFilter::try_from_env("MATARUNNER_LOG")
        .unwrap_or_else(|_| EnvFilter::new("info,agent_client_protocol=warn"));
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    if config.log_format == "json" {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt()
            .with_ansi(ansi)
            .with_writer(std::io::stderr)
            .with_env_filter(filter)
            .init();
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = rt.block_on(runner::run(config, terminated()));
    rt.shutdown_timeout(std::time::Duration::from_secs(5));
    match result {
        Ok(()) => {
            tracing::info!("finished");
            ExitCode::SUCCESS
        }
        Err(e) => {
            // the first line is the reason; the rest of the error is in the transcript
            tracing::error!(reason = %e.lines().next().unwrap_or_default(), "stopped early");
            ExitCode::FAILURE
        }
    }
}

async fn terminated() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = term => {}
    }
}
