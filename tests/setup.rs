mod support;

use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::{
    ITEM, STATION, TOKEN, driver, exit, home, log, spawn, start_as, until, work_item_json,
};
use test_driver::Options;

const SECRET: &str = "driver-secret-5b1c";
const SKILL_MD: &[u8] = b"---\nname: deploy\ndescription: Ships it\n---\nRun scripts/ship.sh.\n";
const SHIP: &[u8] = b"#!/bin/sh\necho shipped\n";

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A tar.gz of `(path, content, mode)` regular files.
fn targz(files: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, data, mode) in files {
        let mut h = tar::Header::new_gnu();
        let g = h.as_gnu_mut().unwrap();
        g.name[..path.len()].copy_from_slice(path.as_bytes());
        h.set_entry_type(tar::EntryType::Regular);
        h.set_size(data.len() as u64);
        h.set_mode(*mode);
        h.set_cksum();
        b.append(&h, *data).unwrap();
    }
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut gz, &b.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

fn deploy_skill() -> Vec<u8> {
    targz(&[
        ("SKILL.md", SKILL_MD, 0o644),
        ("scripts/ship.sh", SHIP, 0o755),
    ])
}

fn with_skill(fake: &support::Fake, name: &str, archive: Vec<u8>, load_on_start: Value) {
    let mut f = fake.floor.lock().unwrap();
    f.setup = json!({
        "station_id": STATION, "floor_revision_id": "rev-1", "load_on_start": load_on_start,
        "skills": [{"name": name, "sha256": sha(&archive), "size": archive.len()}],
    });
    f.archives.insert(name.into(), archive);
}

fn free_port() -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().to_string()
}

async fn readyz(listen: &str) -> Option<(u16, Value)> {
    let r = reqwest::get(format!("http://{listen}/readyz")).await.ok()?;
    Some((r.status().as_u16(), r.json().await.ok()?))
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[tokio::test]
async fn installs_the_skills_reports_ready_and_works_the_item_it_is_given() {
    let (fake, floor_url) =
        start_as(work_item_json("answer: done"), Duration::from_millis(100)).await;
    with_skill(&fake, "deploy", deploy_skill(), json!(["deploy", "loop"]));
    fake.floor.lock().unwrap().accept_on_return = true;
    let (record, remote_url) = driver(Options::new(SECRET)).await;
    let listen = free_port();
    let home = home();
    let home_s = home.display().to_string();
    let child = spawn(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_LISTEN", &listen), ("MATARUNNER_HOME", &home_s)],
        &["MATARA_WORK_ITEM_ID", "MATARA_RUN"],
    );

    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some((status, body)) = readyz(&listen).await {
                seen.push(status);
                if status == 200 {
                    assert_eq!(body, json!({"phase": "waiting_for_work_item"}));
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the runner never became ready");
    let ship = home.join("skills/deploy/scripts/ship.sh");
    assert_eq!(mode(&ship), 0o755);
    assert_eq!(
        std::fs::read(home.join("skills/deploy/SKILL.md")).unwrap(),
        SKILL_MD
    );
    let out = std::process::Command::new(&ship).output().unwrap();
    assert_eq!(out.stdout, b"shipped\n");
    assert_eq!(
        fake.floor.lock().unwrap().fetched,
        vec!["setup", "archive deploy"]
    );
    assert!(
        record.of("initialize").is_empty(),
        "no harness before the Work Item"
    );
    assert!(fake.calls().is_empty());

    let post = |body: Value| {
        let url = format!("http://{listen}/work_item");
        async move {
            reqwest::Client::new()
                .post(url)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };
    assert_eq!(post(json!({"work_item": ITEM})).await.status(), 400);
    assert_eq!(post(json!({"id": ITEM, "run": 1})).await.status(), 202);
    assert_eq!(post(json!({"id": ITEM, "run": 1})).await.status(), 409);
    assert_eq!(readyz(&listen).await.unwrap().0, 503);

    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    let prompts = record.of("prompt");
    assert_eq!(
        prompts[0]["text"],
        json!(["answer: done"]),
        "a remote agent is not told to load skills it cannot read"
    );
    assert!(
        log.contains("this harness does not read the Station's Skills"),
        "{log}"
    );
    assert!(
        log.contains("load_on_start names a skill the Station does not have"),
        "{log}"
    );
    assert!(
        log.contains("skill=deploy") && log.contains("skill=loop"),
        "{log}"
    );
}

async fn refused(archive: Vec<u8>, sha256: Option<&str>, says: &str) {
    let (fake, floor_url) =
        start_as(work_item_json("answer: done"), Duration::from_millis(100)).await;
    with_skill(&fake, "deploy", archive, json!([]));
    if let Some(s) = sha256 {
        fake.floor.lock().unwrap().setup["skills"][0]["sha256"] = json!(s);
    }
    let (record, remote_url) = driver(Options::new(SECRET)).await;
    let listen = free_port();
    let home = home();
    let home_s = home.display().to_string();
    let mut child = spawn(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_LISTEN", &listen), ("MATARUNNER_HOME", &home_s)],
        &["MATARA_WORK_ITEM_ID"],
    );
    let mut statuses = Vec::new();
    let status = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(Some(s)) = child.try_wait() {
                return s;
            }
            if let Some((s, _)) = readyz(&listen).await {
                statuses.push(s);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the runner did not stop");
    let out = exit(child, Duration::from_secs(5)).await;
    let log = log(&out);
    assert!(!status.success(), "{log}");
    assert!(log.contains(says), "{says:?} not in {log}");
    assert!(!statuses.contains(&200), "it reported ready: {statuses:?}");
    assert!(!home.join("skills/deploy").exists());
    assert!(record.of("initialize").is_empty());
}

#[tokio::test]
async fn refuses_to_start_on_an_archive_that_escapes_its_folder() {
    refused(
        targz(&[("SKILL.md", SKILL_MD, 0o644), ("../evil.sh", SHIP, 0o755)]),
        None,
        "the archive of the Skill deploy is refused: the archive entry \"../evil.sh\" leads outside the Skill's folder",
    )
    .await;
}

#[tokio::test]
async fn refuses_to_start_on_an_archive_without_skill_md() {
    refused(
        targz(&[("README.md", SKILL_MD, 0o644)]),
        None,
        "the archive needs a regular file SKILL.md at its top",
    )
    .await;
}

#[tokio::test]
async fn refuses_to_start_on_an_archive_that_is_not_the_one_named() {
    refused(deploy_skill(), Some(&"0".repeat(64)), "not to its sha256").await;
}

#[tokio::test]
async fn refuses_a_work_item_of_another_station() {
    let mut a = work_item_json("answer: done");
    a["station"]["id"] = json!("st-other");
    let (_fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;
    let out = exit(
        spawn(&floor_url, &remote_url, SECRET, &[], &[]),
        Duration::from_secs(30),
    )
    .await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(
        log.contains("not by the Station st-1 this runner was set up for"),
        "{log}"
    );
    assert!(record.of("initialize").is_empty());
}

/// The test driver's binary, built once, to be spawned as a harness over stdio.
fn driver_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let out = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "-p",
                "test-driver",
                "--bin",
                "test-driver",
                "--message-format=json",
            ])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|m| m["target"]["name"] == "test-driver")
            .find_map(|m| m["executable"].as_str().map(PathBuf::from))
            .expect("cargo named no test-driver executable")
    })
    .clone()
}

fn recorded(path: &Path, kind: &str) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["event"] == kind)
        .collect()
}

#[tokio::test]
async fn gives_claude_code_its_settings_its_skills_and_what_to_load_first() {
    let bin = tokio::task::spawn_blocking(driver_binary).await.unwrap();
    let mut a = work_item_json("answer: done");
    a["station"]["mcp_servers"] = json!([{"name": "crm"}]);
    a["profile"] = json!({
        "name": "claude", "harness": "claude_code", "model": "model-x", "effort": null,
        "harness_settings": {"settings_json": {"model": "model-x", "permissions": {"deny": ["WebFetch"]}}, "subagents": false},
    });
    let (fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
    with_skill(&fake, "deploy", deploy_skill(), json!(["loop", "deploy"]));
    let home = home();
    let record = home.join("driver.jsonl");
    let (home_s, record_s) = (home.display().to_string(), record.display().to_string());
    let command = bin.display().to_string();
    let mut child = spawn(
        &floor_url,
        "http://unused.invalid",
        SECRET,
        &[
            ("MATARUNNER_HOME", &home_s),
            ("MATARUNNER_CLAUDE_CODE_COMMAND", &command),
            ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.invalid"),
            ("MATARUNNER_MODEL_PROXY_KEY", "proxy-key-1"),
            ("TEST_DRIVER_RECORD", &record_s),
            ("TEST_DRIVER_STDIO", "1"),
        ],
        &[],
    );
    let ended = tokio::time::timeout(Duration::from_secs(30), async {
        while recorded(&record, "turn_end").is_empty() {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if ended.is_err() {
        let _ = child.start_kill();
    }
    fake.accept();
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");

    let config = home.join("claude");
    let env = &recorded(&record, "environment")[0]["vars"];
    assert_eq!(
        env["CLAUDE_CONFIG_DIR"],
        json!(config.display().to_string())
    );
    assert_eq!(env["ANTHROPIC_BASE_URL"], "http://proxy.invalid");
    let settings: Value =
        serde_json::from_str(&std::fs::read_to_string(config.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        settings,
        json!({"model": "model-x", "permissions": {"deny": ["WebFetch"], "allow": ["mcp__matara__*"]}})
    );
    assert_eq!(
        std::fs::read_link(config.join("skills")).unwrap(),
        home.join("skills")
    );
    assert_eq!(mode(&config.join("skills/deploy/scripts/ship.sh")), 0o755);

    let session = &recorded(&record, "session")[0];
    assert_eq!(
        session["meta"],
        json!({"claudeCode": {"options": {"disallowedTools": ["Agent", "Task"]}}})
    );
    let bearer = json!([{"name": "Authorization", "matches_runner_bearer": true}]);
    assert_eq!(
        session["mcp_servers"],
        json!([
            {"type": "http", "name": "matara", "url": format!("{floor_url}/worker/v1/mcp"), "headers": bearer},
            {"type": "http", "name": "crm", "url": format!("{floor_url}/work_items/{ITEM}/mcp/crm"), "headers": bearer}
        ])
    );
    let prompts = recorded(&record, "prompt");
    assert_eq!(
        prompts[0]["text"],
        json!([
            "You MUST load these skills now, before anything else: deploy.",
            "answer: done"
        ])
    );
    assert!(log.contains("skill=loop"), "{log}");
    assert!(
        !log.contains("proxy-key-1"),
        "the proxy key leaked into the log"
    );
}

#[tokio::test]
async fn gives_codex_declared_mcp_servers_in_its_item_config() {
    let bin = tokio::task::spawn_blocking(driver_binary).await.unwrap();
    let mut a = work_item_json("answer: done");
    a["station"]["mcp_servers"] = json!([{"name": "crm"}, {"name": "inventory"}]);
    a["profile"] = json!({
        "name": "codex", "harness": "codex", "model": "model-x",
        "harness_settings": {
            "mode": "permission-profile:container",
            "mcp_approvals": {
                "crm": {
                    "default_tools_approval_mode": "writes",
                    "tools": {"lookup.record": {"approval_mode": "prompt"}}
                }
            }
        }
    });
    let (fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
    let home = home();
    let record = home.join("driver.jsonl");
    let child = spawn(
        &floor_url,
        "http://unused.invalid",
        SECRET,
        &[
            ("MATARUNNER_HOME", home.to_str().unwrap()),
            ("MATARUNNER_CODEX_COMMAND", bin.to_str().unwrap()),
            ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.invalid"),
            ("MATARUNNER_MODEL_PROXY_KEY", "proxy-key-1"),
            ("TEST_DRIVER_RECORD", record.to_str().unwrap()),
            ("TEST_DRIVER_STDIO", "1"),
        ],
        &[],
    );
    until("Codex received its session", || {
        !recorded(&record, "turn_end").is_empty()
    })
    .await;
    fake.accept();
    let out = exit(child, Duration::from_secs(30)).await;
    assert!(out.status.success(), "{}", log(&out));
    assert_eq!(recorded(&record, "session")[0]["mcp_servers"], json!([]));
    assert_eq!(
        recorded(&record, "environment")[0]["vars"]["MATARA_TOKEN"],
        "set"
    );

    let config =
        std::fs::read_to_string(home.join("codex").join(ITEM).join("config.toml")).unwrap();
    let matara = format!("{floor_url}/worker/v1/mcp");
    let base = format!("{floor_url}/work_items/{ITEM}/mcp");
    for (name, url, mode) in [
        ("matara", matara, Some("approve")),
        ("crm", format!("{base}/crm"), Some("writes")),
        ("inventory", format!("{base}/inventory"), None),
    ] {
        let header = format!("[mcp_servers.\"{name}\"]\n");
        let (_, entries) = config.split_once(&header).expect("missing MCP server");
        let entries = entries.split("\n[").next().unwrap();
        let mut expected = format!("bearer_token_env_var = \"MATARA_TOKEN\"\nurl = \"{url}\"");
        if let Some(mode) = mode {
            expected.push_str(&format!("\ndefault_tools_approval_mode = \"{mode}\""));
        }
        assert_eq!(entries.trim(), expected);
    }
    assert!(
        config
            .contains("[mcp_servers.\"crm\".tools.\"lookup.record\"]\napproval_mode = \"prompt\"")
    );
    assert!(!config.contains(TOKEN));
}

#[tokio::test]
async fn refuses_harness_settings_it_does_not_know() {
    let mut a = work_item_json("answer: done");
    a["profile"]["harness_settings"] = json!({"subagents": false});
    let (_fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;
    let out = exit(
        spawn(&floor_url, &remote_url, SECRET, &[], &[]),
        Duration::from_secs(30),
    )
    .await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(
        log.contains("harness_settings for remote-acp: unknown field `subagents`"),
        "{log}"
    );
    assert!(record.of("initialize").is_empty());
}

/// A Claude Code harness (the test driver over stdio) that fails the turns named and keeps
/// running; with `accept` the item is accepted once the first prompt was seen.
async fn stdio_runner(
    fail: &[&str],
    accept: bool,
) -> (std::process::Output, PathBuf, support::Fake, Duration) {
    let bin = tokio::task::spawn_blocking(driver_binary).await.unwrap();
    let mut a = work_item_json("answer: done");
    a["profile"] =
        json!({"name": "claude", "harness": "claude_code", "model": "model-x", "effort": null});
    let (fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
    let home = home();
    let record = home.join("driver.jsonl");
    let (home_s, record_s) = (home.display().to_string(), record.display().to_string());
    let command = bin.display().to_string();
    let fail = serde_json::to_string(fail).unwrap();
    // timed from the runner's start, so building the driver and the fake does not count
    let started = std::time::Instant::now();
    let child = spawn(
        &floor_url,
        "http://unused.invalid",
        SECRET,
        &[
            ("MATARUNNER_HOME", &home_s),
            ("MATARUNNER_CLAUDE_CODE_COMMAND", &command),
            ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.invalid"),
            ("MATARUNNER_MODEL_PROXY_KEY", "proxy-key-1"),
            ("TEST_DRIVER_RECORD", &record_s),
            ("TEST_DRIVER_STDIO", "1"),
            ("TEST_DRIVER_LINGER", "1"),
            ("TEST_DRIVER_FAIL_TURNS", &fail),
            // a failed turn gives up at once
            ("MATARUNNER_TURN_RETRIES", "0"),
            ("MATARUNNER_LIMIT_RETRIES", "0"),
        ],
        &[],
    );
    if accept {
        support::until("a turn ended", || !recorded(&record, "prompt").is_empty()).await;
        fake.accept();
    }
    let out = exit(child, Duration::from_secs(40)).await;
    (out, record, fake, started.elapsed())
}

#[tokio::test]
async fn exits_non_zero_after_a_failed_turn_though_the_stdio_harness_stays_up() {
    let (out, record, fake, elapsed) =
        stdio_runner(&["API Error: Request rejected (429)"], false).await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(elapsed < Duration::from_secs(30), "{log}");
    assert_eq!(recorded(&record, "prompt").len(), 1, "{log}");
    assert!(log.contains("ERROR"), "{log}");
    assert!(log.contains("failed the turn"), "{log}");
    // the transcript was flushed first, with the turn's error
    assert!(
        fake.transcript()
            .iter()
            .any(|l| l.to_string().contains("429")),
        "{log}"
    );
}

#[tokio::test]
async fn exits_after_a_normal_end_though_the_stdio_harness_stays_up() {
    let (out, _record, _fake, _elapsed) = stdio_runner(&[], true).await;
    assert!(out.status.success(), "{}", log(&out));
}

/// A runner told its Work Item at start, with one Skill whose archive takes `delay` to arrive.
async fn slow_preparation(delay: Duration) -> (support::Fake, String, tokio::process::Child) {
    let (fake, floor_url) =
        start_as(work_item_json("answer: done"), Duration::from_millis(100)).await;
    with_skill(&fake, "deploy", deploy_skill(), json!(["deploy"]));
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.archive_delay = delay;
    }
    let (_record, remote_url) = driver(Options::new(SECRET)).await;
    let listen = free_port();
    let home = home().display().to_string();
    let child = spawn(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_LISTEN", &listen), ("MATARUNNER_HOME", &home)],
        &[],
    );
    (fake, listen, child)
}

async fn until_connected_and_preparing(fake: &support::Fake, listen: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while fake.wake_open() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the wake stream was not open while the Skills were prepared");
    // still preparing: the archive is being fetched, nothing is ready, no session yet
    assert_eq!(readyz(listen).await.unwrap().0, 503);
    assert!(fake.calls().is_empty());
    assert!(fake.floor.lock().unwrap().sessions.is_empty());
}

#[tokio::test]
async fn holds_the_wake_stream_open_while_a_slow_skill_is_prepared() {
    let (fake, listen, child) = slow_preparation(Duration::from_secs(2)).await;
    until_connected_and_preparing(&fake, &listen).await;
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    // the order: the stream opened, with no session report yet, before the Skill archive was
    // served in full (which ends preparation)
    let links = fake.links();
    let (opened, _, reports) = links.first().expect("the stream never opened");
    assert_eq!(*reports, 0, "{links:?}");
    let served = fake.floor.lock().unwrap().archive_served_at.unwrap();
    assert!(
        served - *opened >= Duration::from_secs(1),
        "the stream opened only {:?} before preparation ended",
        served - *opened
    );
}

#[tokio::test]
async fn beats_while_a_slow_skill_is_prepared_before_it_reads_the_work_item() {
    let (fake, listen, child) = slow_preparation(Duration::from_secs(3)).await;
    until_connected_and_preparing(&fake, &listen).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while fake.heartbeats().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no beats while the Skills were prepared");
    let early = fake.heartbeats();
    assert!(fake.floor.lock().unwrap().archive_served_at.is_none());
    assert!(
        early
            .iter()
            .all(|b| b.work_item_reads == 0 && b.body == json!({"run": 1})),
        "before /work-item is read, the assigned run: {early:?}"
    );
    let out = exit(child, Duration::from_secs(30)).await;
    assert!(out.status.success(), "{}", log(&out));
    assert!(
        fake.heartbeats()
            .iter()
            .any(|b| b.body == json!({"run": 1})),
        "the run once known: {:?}",
        fake.heartbeats()
    );
}

#[tokio::test]
async fn keeps_what_arrives_on_the_stream_during_preparation_for_the_session() {
    let (fake, listen, child) = slow_preparation(Duration::from_secs(2)).await;
    until_connected_and_preparing(&fake, &listen).await;
    // an inbox entry and its wake arrive while the Skill is still being fetched
    fake.leave_unread("Your budget changed from $1.00 to $2.00 (by omega).");
    fake.set_state("in_work");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(fake.calls().is_empty(), "the wake was acted on too early");
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    // not lost: the first turn read the Work Item afresh and saw the entry
    assert!(log.contains("pending=1"), "{log}");
}

#[tokio::test]
async fn connects_again_when_the_stream_drops_during_preparation() {
    let (fake, listen, child) = slow_preparation(Duration::from_secs(3)).await;
    until_connected_and_preparing(&fake, &listen).await;
    fake.cut_wakes();
    tokio::time::timeout(Duration::from_secs(2), async {
        while fake.wake_open() == 0 || fake.links().len() < 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the runner did not connect again");
    // preparation was still going on: the archive had not been served
    assert!(fake.floor.lock().unwrap().archive_served_at.is_none());
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert!(!fake.sessions().is_empty(), "{log}");
}

#[tokio::test]
async fn stops_at_once_when_cancelled_during_preparation() {
    let (fake, listen, child) = slow_preparation(Duration::from_secs(60)).await;
    until_connected_and_preparing(&fake, &listen).await;
    fake.cancel();
    let out = exit(child, Duration::from_secs(5)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert!(
        log.contains("Cancelled while the Skills were prepared"),
        "{log}"
    );
    assert!(fake.calls().is_empty());
    assert!(fake.sessions().is_empty());
    assert!(fake.usage().is_empty());
}

#[tokio::test]
async fn station_setup_runs_before_each_local_harness_with_the_assignment_environment() {
    let bin = tokio::task::spawn_blocking(driver_binary).await.unwrap();
    for (harness, command_var) in [
        ("claude-code", "MATARUNNER_CLAUDE_CODE_COMMAND"),
        ("codex", "MATARUNNER_CODEX_COMMAND"),
    ] {
        let home = home();
        let record = home.join("driver.jsonl");
        let workdir = home.join("work");
        std::fs::create_dir(&workdir).unwrap();
        let launcher = home.join("launch");
        std::fs::write(
            &launcher,
            r#"#!/bin/sh
set -eu
test "$PWD" = "$SETUP_TEST_WORKDIR"
test "$(cat setup-runs)" = ran
test "$(cat "$HOME/setup-file")" = extension-ready
test "$(curl -fsS -H "Authorization: Bearer $MATARA_TOKEN" \
  "$MATARA_URL/work_items/$MATARA_WORK_ITEM_ID/extensions/com.example.fixture/session")" = extension-ready
test -z "${SETUP_ONLY:-}"
test -z "${MATARA_ENV_FILE+x}"
test ! -e "$(cat export-path)"
test "$STATION_KEY" = '  export-private-marker=a=b  '
/bin/sh -eu -c 'test "$STATION_KEY" = "  export-private-marker=a=b  " && test "${STATION_EMPTY+x}:$STATION_EMPTY" = x:'
test "$AMBIENT_SECRET" = ambient-private-marker
if test "$SETUP_TEST_HARNESS" = codex; then
    test "$(stat -Lc %a "$CODEX_HOME/config.toml")" = 600
fi
test "$ORDINARY_AMBIENT" = present
exec "$SETUP_TEST_DRIVER"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut a = work_item_json("answer: done");
        a["profile"] = json!({"name": harness, "harness": harness, "model": "model-x"});
        let profile_home = home.join("profile-home");
        if harness == "claude-code" {
            std::fs::create_dir(&profile_home).unwrap();
            a["profile"]["harness_settings"] = json!({"settings_json": {
                "env": {"MATARA_FLOOR_ID": "profile-floor", "HOME": profile_home, "UNRELATED": "preserved", "STATION_KEY": "profile-collision"}
            }});
        }
        a["station"]["setup"] = json!(
            r#"set -eu
test -n "$MATARA_TOKEN"
printf 'ran\n' >> setup-runs
curl -fsS -H "Authorization: Bearer $MATARA_TOKEN" \
  "$MATARA_URL/work_items/$MATARA_WORK_ITEM_ID/extensions/com.example.fixture/session" > "$HOME/setup-file"
printf '%s\n' "$MATARA_URL" "$MATARA_FLOOR_NAME" "$MATARA_FLOOR_ID" "$MATARA_REVISION_ID" "$MATARA_REVISION" "$MATARA_STATION_NAME" "$MATARA_STATION_ID" "$MATARA_WORK_ORDER_ID" "$MATARA_WORK_ITEM_ID" "$MATARA_RUN" > setup-context
export SETUP_ONLY=hidden
test -f "$MATARA_ENV_FILE"
test "$(stat -c %a "$MATARA_ENV_FILE")" = 600
test ! -s "$MATARA_ENV_FILE"
printf '%s' "$MATARA_ENV_FILE" > export-path
printf '%s\n' 'STATION_KEY=old' 'STATION_EMPTY=' 'STATION_KEY=  export-private-marker=a=b  ' >> "$MATARA_ENV_FILE"
printf 'success-output-marker\n'
"#
        );
        let (fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
        let listen = free_port();
        let dynamic = harness == "codex";
        let run = if dynamic { 2 } else { 1 };
        fake.floor.lock().unwrap().run = Some(run);
        let without: &[&str] = if dynamic {
            &["MATARA_WORK_ITEM_ID", "MATARA_RUN"]
        } else {
            &[]
        };
        let child = spawn(
            &floor_url,
            "http://unused.invalid",
            SECRET,
            &[
                ("MATARUNNER_HOME", home.to_str().unwrap()),
                ("MATARUNNER_LISTEN", &listen),
                ("HOME", home.to_str().unwrap()),
                ("MATARUNNER_WORKDIR", workdir.to_str().unwrap()),
                (command_var, launcher.to_str().unwrap()),
                ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.invalid"),
                ("MATARUNNER_MODEL_PROXY_KEY", "fixture-key"),
                ("TEST_DRIVER_RECORD", record.to_str().unwrap()),
                ("TEST_DRIVER_STDIO", "1"),
                ("SETUP_TEST_DRIVER", bin.to_str().unwrap()),
                ("SETUP_TEST_WORKDIR", workdir.to_str().unwrap()),
                ("SETUP_TEST_HARNESS", harness),
                ("MATARA_FLOOR_ID", "wrong-floor"),
                ("MATARA_REVISION", "99"),
                ("AMBIENT_SECRET", "ambient-private-marker"),
                ("ORDINARY_AMBIENT", "present"),
                ("STATION_KEY", "ambient-collision"),
            ],
            without,
        );
        if dynamic {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !matches!(readyz(&listen).await, Some((200, _))) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            let response = reqwest::Client::new()
                .post(format!("http://{listen}/work_item"))
                .json(&json!({"id": ITEM, "run": run}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 202);
            assert_eq!(
                response.json::<Value>().await.unwrap()["phase"],
                "handshaking"
            );
        }
        until(
            "the local harness to see setup's files and complete a turn",
            || !recorded(&record, "turn_end").is_empty(),
        )
        .await;
        until("the first park", || !fake.parked().is_empty()).await;
        fake.leave_unread("fixture warm wake");
        fake.set_state("in_work");
        until("the warm wake's turn", || {
            recorded(&record, "turn_end").len() >= 2
        })
        .await;
        fake.accept();
        let out = exit(child, Duration::from_secs(30)).await;
        assert!(out.status.success(), "{}", log(&out));
        assert_eq!(
            std::fs::read_to_string(workdir.join("setup-runs")).unwrap(),
            "ran\n"
        );
        let env = &recorded(&record, "environment")[0]["vars"];
        let run = run.to_string();
        let expected = [
            ("MATARA_URL", floor_url.as_str()),
            ("MATARA_FLOOR_NAME", "Floor One"),
            ("MATARA_FLOOR_ID", "floor-1"),
            ("MATARA_REVISION_ID", "rev-1"),
            ("MATARA_REVISION", "12"),
            ("MATARA_STATION_NAME", "alpha"),
            ("MATARA_STATION_ID", STATION),
            ("MATARA_WORK_ORDER_ID", "order-1"),
            ("MATARA_WORK_ITEM_ID", ITEM),
            ("MATARA_RUN", &run),
        ];
        for (key, value) in expected {
            assert_eq!(env[key], value, "{harness} {key}");
        }
        assert_eq!(env["MATARA_TOKEN"], "set");
        if harness == "claude-code" {
            let config: Value =
                serde_json::from_slice(&std::fs::read(home.join("claude/settings.json")).unwrap())
                    .unwrap();
            assert_eq!(
                config["env"],
                json!({"HOME": profile_home, "UNRELATED": "preserved"})
            );
            assert!(profile_home.join("setup-file").exists());
            assert!(!config.to_string().contains("export-private-marker"));
        } else {
            let config =
                std::fs::read_to_string(home.join("codex").join(ITEM).join("config.toml")).unwrap();
            assert!(config.contains("ignore_default_excludes = false"));
            assert!(config.contains("exclude = [\"MODEL_PROXY_KEY\"]"));
            assert!(!config.contains("[shell_environment_policy.set]"));
            assert!(!config.contains("export-private-marker"));
            assert!(!config.contains(TOKEN));
        }
        assert_eq!(
            std::fs::read_to_string(workdir.join("setup-context")).unwrap(),
            expected.map(|(_, value)| value).join("\n") + "\n"
        );
        let mut visible = log(&out);
        visible += &std::fs::read_to_string(&record).unwrap();
        visible += &json!(fake.transcript()).to_string();
        assert!(!visible.contains("setup-context"));
        assert!(!visible.contains("success-output-marker"));
        assert!(!visible.contains("export-private-marker"));
    }
}

#[tokio::test]
async fn failed_station_setup_reports_only_its_bounded_tail_before_harness_or_transcript() {
    let home = home();
    let launcher = home.join("launch");
    std::fs::write(&launcher, "#!/bin/sh\ntouch harness-started\n").unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut a = work_item_json("answer: done");
    a["profile"] = json!({"name": "codex", "harness": "codex", "model": "model-x"});
    a["station"]["setup"] = json!(
        "# private-script-marker\nyes 🦀 | head -n 10000\nprintf 'stdout-tail\\n'\nprintf 'stderr-tail\\000\\377\\n' >&2\nexit 7\n"
    );
    let (fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
    {
        let mut floor = fake.floor.lock().unwrap();
        floor.run = Some(3);
        floor.session_down = true;
    }
    let child = spawn(
        &floor_url,
        "http://unused.invalid",
        SECRET,
        &[
            ("MATARUNNER_HOME", home.to_str().unwrap()),
            ("MATARUNNER_CODEX_COMMAND", launcher.to_str().unwrap()),
            ("MATARUNNER_WORKDIR", home.to_str().unwrap()),
            ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.invalid"),
            ("MATARUNNER_MODEL_PROXY_KEY", "fixture-key"),
            ("MATARA_RUN", "3"),
        ],
        &[],
    );
    until("the first report attempt", || {
        !fake.refused_sessions().is_empty()
    })
    .await;
    fake.floor.lock().unwrap().session_down = false;
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(!out.status.success());
    let sessions = fake.sessions();
    assert_eq!(sessions.len(), 1);
    let report = &sessions[0];
    assert_eq!(&fake.refused_sessions()[0].1, report);
    assert_eq!(report["status"], "gave_up");
    assert_eq!(report["run"], 3);
    assert_eq!(report["reason"], "Station setup failed (exit status 7).");
    let tail = report["setup_output"].as_str().unwrap();
    assert_eq!(tail.chars().count(), 2000);
    assert!(tail.ends_with("stdout-tail\nstderr-tail��\n"));
    assert!(fake.transcript().is_empty());
    assert!(!home.join("transcripts").exists());
    assert!(!home.join("harness-started").exists());
    assert!(log.contains("Station setup failed (exit status 7)."));
    for marker in ["stdout-tail", "stderr-tail", "private-script-marker"] {
        assert!(!log.contains(marker));
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn final_wake_or_shutdown_reaps_station_setup_without_reporting_failure() {
    use rustix::process::{Pid, Signal, kill_process};

    for end in ["cancelled", "accepted", "shutdown"] {
        let home = home();
        let mut a = work_item_json("answer: done");
        a["profile"] = json!({"name": "claude", "harness": "claude-code", "model": "model-x"});
        a["station"]["setup"] = json!(
            "printf '%s' \"$MATARA_ENV_FILE\" > export-path\nsleep 600 &\nprintf '%s' \"$!\" > setup-child\nwait\n"
        );
        let (fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
        let listen = free_port();
        let child = spawn(
            &floor_url,
            "http://unused.invalid",
            SECRET,
            &[
                ("MATARUNNER_HOME", home.to_str().unwrap()),
                ("MATARUNNER_LISTEN", &listen),
                ("MATARUNNER_WORKDIR", home.to_str().unwrap()),
                ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.invalid"),
                ("MATARUNNER_MODEL_PROXY_KEY", "fixture-key"),
            ],
            &[],
        );
        let pid_file = home.join("setup-child");
        let mut proc = None;
        until("setup's subprocess and the wake stream", || {
            proc = std::fs::read_to_string(&pid_file)
                .ok()
                .filter(|pid| !pid.is_empty())
                .map(|pid| PathBuf::from("/proc").join(pid));
            proc.as_ref().is_some_and(|p| p.exists()) && fake.wake_open() > 0
        })
        .await;
        assert_eq!(readyz(&listen).await.unwrap().0, 503);
        assert!(!home.join("transcripts").exists());
        if end == "cancelled" {
            until("a second heartbeat during setup", || {
                fake.heartbeats().len() >= 2
            })
            .await;
        }
        match end {
            "accepted" => fake.accept(),
            "cancelled" => fake.cancel(),
            _ => {
                let pid = Pid::from_raw(child.id().unwrap().cast_signed()).unwrap();
                kill_process(pid, Signal::TERM).unwrap();
            }
        }
        let out = exit(child, Duration::from_secs(10)).await;
        assert_eq!(out.status.success(), end != "shutdown", "{}", log(&out));
        assert!(fake.sessions().is_empty());
        assert!(!home.join("transcripts").exists());
        assert!(!proc.unwrap().exists(), "setup's subprocess was not reaped");
        assert!(!Path::new(&std::fs::read_to_string(home.join("export-path")).unwrap()).exists());
    }
}

#[tokio::test]
async fn invalid_or_failed_export_files_hold_without_logging_contents() {
    for (line, code, reason, trace, tail) in [
        (
            "MATARA_TOKEN=private-export-marker",
            0,
            "Station setup wrote an invalid environment export file.",
            "set -x\n",
            None,
        ),
        (
            "ALLOWED_KEY=private-export-marker",
            7,
            "Station setup failed (exit status 7).",
            "",
            Some("setup-diagnostic\n"),
        ),
    ] {
        let home = home();
        let launcher = home.join("launch");
        std::fs::write(&launcher, "#!/bin/sh\ntouch harness-started\n").unwrap();
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut a = work_item_json("answer: done");
        a["profile"] = json!({"name": "codex", "harness": "codex", "model": "model-x"});
        a["station"]["setup"] = json!(format!(
            "{trace}printf '%s' \"$MATARA_ENV_FILE\" > export-path\nprintf '%s\\n' '{line}' >> \"$MATARA_ENV_FILE\"\nprintf '%s\\n' setup-diagnostic >&2\nexit {code}\n"
        ));
        let (fake, floor_url) = start_as(a, Duration::from_millis(100)).await;
        let child = spawn(
            &floor_url,
            "http://unused.invalid",
            SECRET,
            &[
                ("MATARUNNER_HOME", home.to_str().unwrap()),
                ("MATARUNNER_CODEX_COMMAND", launcher.to_str().unwrap()),
                ("MATARUNNER_WORKDIR", home.to_str().unwrap()),
                ("MATARUNNER_MODEL_PROXY_URL", "http://proxy.invalid"),
                ("MATARUNNER_MODEL_PROXY_KEY", "fixture-key"),
            ],
            &[],
        );
        let out = exit(child, Duration::from_secs(30)).await;
        assert!(!out.status.success());
        assert!(!log(&out).contains("private-export-marker"));
        assert!(!log(&out).contains("setup-diagnostic"));
        let sessions = fake.sessions();
        assert_eq!(sessions.len(), 1);
        assert!(!sessions[0].to_string().contains("private-export-marker"));
        assert_eq!(sessions[0]["status"], "gave_up");
        assert_eq!(sessions[0]["reason"], reason);
        assert_eq!(
            sessions[0].get("setup_output").and_then(Value::as_str),
            tail
        );
        assert!(fake.transcript().is_empty());
        assert!(!home.join("transcripts").exists());
        assert!(!home.join("harness-started").exists());
        assert!(!Path::new(&std::fs::read_to_string(home.join("export-path")).unwrap()).exists());
    }
}

#[tokio::test]
#[ignore = "needs an installed codex-acp and a live model proxy"]
async fn installed_codex_observes_the_shell_environment() {
    let proxy_url = std::env::var("MATARUNNER_MODEL_PROXY_URL").unwrap();
    let proxy_key = std::env::var("MATARUNNER_MODEL_PROXY_KEY").unwrap();
    let home = tempfile::tempdir().unwrap();
    let path = home.path().to_str().unwrap();
    let mut assignment = work_item_json(
        "Use the shell tool to run exactly this command: /bin/sh ./probe. Then finish the turn.",
    );
    assignment["profile"] = json!({"name": "codex", "harness": "codex", "model": "gpt-6.2-sol"});
    assignment["station"]["setup"] = json!(
        "printf '%s\\n' 'AUTHORED_KEY= fixture=literal ' 'AUTHORED_EMPTY=' > \"$MATARA_ENV_FILE\""
    );
    std::fs::write(
        home.path().join("probe"),
        format!(
            r#"bool() {{ if "$@"; then printf true; else printf false; fi; }}
{{
    printf 'MODEL_PROXY_KEY=%s\n' "$(bool test "${{MODEL_PROXY_KEY+x}}" = x)"
    printf 'MATARA_TOKEN=%s\n' "$(bool test "${{MATARA_TOKEN-}}" = '{TOKEN}')"
    printf 'AUTHORED_KEY=%s\n' "$(bool test "${{AUTHORED_KEY-}}" = ' fixture=literal ')"
    printf 'AUTHORED_EMPTY=%s\n' "$(bool test "${{AUTHORED_EMPTY+x}}:${{AUTHORED_EMPTY-}}" = x:)"
    printf 'AMBIENT_KEY=%s\n' "$(bool test "${{AMBIENT_KEY+x}}" = x)"
    printf 'ADAPTER_SECRET=%s\n' "$(bool test "${{ADAPTER_SECRET+x}}" = x)"
    printf 'ORDINARY_AMBIENT=%s\n' "$(bool test "${{ORDINARY_AMBIENT-}}" = present)"
}} > observation.tmp
mv observation.tmp observation
cat observation
"#
        ),
    )
    .unwrap();
    let launcher = home.path().join("launch");
    std::fs::write(
        &launcher,
        r#"#!/bin/sh
set -eu
test "$AMBIENT_KEY" = filtered
export ADAPTER_SECRET=added-by-adapter
exec "$ACTUAL_CODEX_ADAPTER"
"#,
    )
    .unwrap();
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (fake, floor_url) = start_as(assignment, Duration::from_millis(100)).await;
    let adapter = std::env::var("MATARUNNER_CODEX_COMMAND").unwrap_or_else(|_| "codex-acp".into());
    let inherited_path = std::env::var("PATH").unwrap();
    let child = spawn(
        &floor_url,
        "http://unused.invalid",
        SECRET,
        &[
            ("HOME", path),
            ("PATH", &inherited_path),
            ("SHELL", "/bin/bash"),
            ("MATARUNNER_HOME", path),
            ("MATARUNNER_WORKDIR", path),
            ("MATARUNNER_CODEX_COMMAND", launcher.to_str().unwrap()),
            ("ACTUAL_CODEX_ADAPTER", &adapter),
            ("MATARUNNER_MODEL_PROXY_URL", &proxy_url),
            ("MATARUNNER_MODEL_PROXY_KEY", &proxy_key),
            ("AMBIENT_KEY", "filtered"),
            ("ORDINARY_AMBIENT", "present"),
        ],
        &[],
    );
    let result = home.path().join("observation");
    until("the installed Codex tool to finish the turn", || {
        !fake.parked().is_empty() || fake.sessions().iter().any(|s| s["status"] == "gave_up")
    })
    .await;
    let observation =
        std::fs::read_to_string(result).expect("installed Codex did not run the shell probe");
    assert_eq!(
        observation,
        concat!(
            "MODEL_PROXY_KEY=false\n",
            "MATARA_TOKEN=true\n",
            "AUTHORED_KEY=true\n",
            "AUTHORED_EMPTY=true\n",
            "AMBIENT_KEY=false\n",
            "ADAPTER_SECRET=false\n",
            "ORDINARY_AMBIENT=true\n",
        ),
    );
    print!("{observation}");
    fake.accept();
    let out = exit(child, Duration::from_secs(30)).await;
    assert!(out.status.success(), "installed Codex runner failed");
}
