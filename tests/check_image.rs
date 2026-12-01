use std::process::Command;

#[test]
fn checks_git_on_the_station_path_before_loading_runner_configuration() {
    let path = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_matarunner"))
        .arg("--check-image")
        .env_clear()
        .env("PATH", path.path())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(78));
    assert_eq!(output.stdout, b"{\"version\":1,\"result\":\"git\"}\n");
    assert!(output.stderr.is_empty());
}
