use std::process::{Command, ExitCode, Stdio};

pub fn run() -> ExitCode {
    let result = if !succeeds(Command::new("/bin/sh").args(["-c", "exit 0"])) {
        "shell"
    } else if !succeeds(Command::new("git").arg("--version")) {
        "git"
    } else if !succeeds(Command::new("/opt/matara/v1/runtime/node").arg("--version")) {
        "abi"
    } else if tempfile::NamedTempFile::new_in("/tmp")
        .and_then(tempfile::NamedTempFile::close)
        .is_err()
    {
        "tmp"
    } else {
        "ok"
    };
    println!(r#"{{"version":1,"result":"{result}"}}"#);
    ExitCode::from(if result == "ok" { 0 } else { 78 })
}

fn succeeds(command: &mut Command) -> bool {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
