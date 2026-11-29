use std::process::ExitCode;

use test_driver::{Options, Record, router, serve_stdio};

#[tokio::main]
async fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--stdio")
        || std::env::var("TEST_DRIVER_STDIO").is_ok_and(|v| v == "1")
    {
        // A spawned harness: ACP on stdin and stdout, events to TEST_DRIVER_RECORD.
        let mut options = Options::new(String::new());
        options.mcp_over_acp = false;
        options.mcp_http = true;
        options.fail_turns = fail_turns();
        let record = match std::env::var("TEST_DRIVER_RECORD") {
            Ok(p) if !p.is_empty() => Record::to_file(p),
            _ => Record::default(),
        };
        let served = serve_stdio(options, record).await;
        // TEST_DRIVER_LINGER=1: a harness that does not let go when its client has hung up:
        // stdout stays open and the process does not exit.
        if std::env::var("TEST_DRIVER_LINGER").is_ok_and(|v| v == "1") {
            std::future::pending::<()>().await;
        }
        return match served {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("error: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let secret = match std::env::var("TEST_DRIVER_SECRET") {
        Ok(s) if !s.is_empty() => s,
        _ => {
            eprintln!("error: TEST_DRIVER_SECRET is required: the secret runners present");
            return ExitCode::FAILURE;
        }
    };
    let listen = std::env::var("TEST_DRIVER_LISTEN").unwrap_or_else(|_| "0.0.0.0:7070".into());
    let mut options = Options::new(secret);
    if let Ok(c) = std::env::var("TEST_DRIVER_COST_PER_TURN") {
        match c.parse() {
            Ok(c) => options.cost_per_turn = Some(c),
            Err(_) => {
                eprintln!("error: TEST_DRIVER_COST_PER_TURN must be a number of dollars");
                return ExitCode::FAILURE;
            }
        }
    }
    let listener = match tokio::net::TcpListener::bind(&listen).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: cannot listen on {listen}: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("driver: listening on {listen}, ACP at /acp");
    match axum::serve(listener, router(options, Record::default())).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `TEST_DRIVER_FAIL_TURNS`: a JSON array of error texts the first prompts fail with.
fn fail_turns() -> Vec<String> {
    std::env::var("TEST_DRIVER_FAIL_TURNS")
        .ok()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}
