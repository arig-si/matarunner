mod support;

use std::time::Duration;

use serde_json::{Value, json};
use support::{
    AMENDMENT, CHILD, CUSTOMER, ITEM, REJECTION, driver, exit, home, log, runner, spawn_runner,
    spawn_runner_with, start, start_with, until,
};
use test_driver::Options;

const SECRET: &str = "driver-secret-7f3a";
const DELEGATE: &str =
    "supplier: beta\nprofile: careful\nrequest: Return the word ok\nbudget: 0.25";

fn names(calls: &[(String, Value)]) -> Vec<&str> {
    calls.iter().map(|(n, _)| n.as_str()).collect()
}

#[tokio::test]
async fn delegates_is_woken_during_its_turn_accepts_and_exits() {
    let (fake, floor_url) = start(DELEGATE).await;
    fake.floor.lock().unwrap().accept_on_return = true;
    let mut options = Options::new(SECRET);
    options.cost_per_turn = Some(0.01);
    options.tokens_per_turn = Some((120, 30));
    options.turn_delay = Duration::from_millis(700);
    let (record, remote_url) = driver(options).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");

    let session = &record.of("session")[0];
    let system = session["system_prompt"].as_str().unwrap();
    assert!(
        system.starts_with("You are the Station Worker of the Station alpha (Lead)"),
        "{system}"
    );
    assert!(system.contains("Your job: Splits work for others"));
    assert!(system.contains("- beta (Worker): Does small tasks"));
    assert!(system.contains(
        "profile quick (recommended): claude-code model-q effort low; when: tiny tasks; cost: cheap"
    ));
    assert!(system.contains("profile careful: codex model-c; when: careful tasks"));
    assert!(system.ends_with("Your Station's prompt:\nAlpha's private prompt: be terse."));
    assert_eq!(
        session["mcp_servers"],
        json!([{"type": "acp", "name": "matara"}])
    );

    let configs: Vec<Value> = record
        .of("config")
        .iter()
        .map(|c| json!([c["id"], c["value"]]))
        .collect();
    assert_eq!(
        configs,
        vec![json!(["model", "model-x"]), json!(["effort", "high"])]
    );

    let prompts = record.of("prompt");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert_eq!(prompts[0]["text"], json!([DELEGATE]));
    let wake = prompts[1]["text"][0].as_str().unwrap();
    assert!(
        wake.contains("inbox") && wake.contains("1 pending"),
        "{wake}"
    );

    let tools = &record.of("tools")[0]["names"];
    for t in [
        "work_item",
        "inbox",
        "create_work_item",
        "accept",
        "return_result",
    ] {
        assert!(tools.as_array().unwrap().contains(&json!(t)), "{tools}");
    }

    let calls = fake.calls();
    assert_eq!(
        names(&calls),
        [
            "work_item",
            "inbox",
            "create_work_item",
            "work_item",
            "inbox",
            "accept",
            "return_result"
        ]
    );
    assert_eq!(
        calls[2].1,
        json!({"supplier": "beta", "title": "Delegated work", "request": "Return the word ok", "acceptance": "As requested", "budget": "0.25", "profile": "careful"})
    );
    assert_eq!(calls[5].1, json!({"item_id": CHILD}));
    let tool_results = record.of("tool");
    let created = tool_results
        .iter()
        .find(|t| t["name"] == "create_work_item")
        .unwrap();
    assert!(
        created["text"]
            .as_str()
            .unwrap()
            .starts_with(&format!("Created item {CHILD} for beta"))
    );
    assert_eq!(
        calls[6].1["result"],
        format!("Accepted item {CHILD}, which returned: ok")
    );

    let usage = fake.usage();
    assert_eq!(usage.len(), 2, "{usage:?}");
    for u in &usage {
        assert!((u["cost_usd"].as_f64().unwrap() - 0.01).abs() < 1e-9, "{u}");
        assert_eq!(
            (u["input_tokens"].as_u64(), u["output_tokens"].as_u64()),
            (Some(120), Some(30))
        );
        assert_eq!(u["estimate"], false);
        assert_eq!(u["model"], "model-x");
    }
    assert!(log.contains("the Work Item is Accepted; done"), "{log}");
    assert!(!log.contains(SECRET), "the secret leaked into the log");

    assert_eq!(
        fake.transcript_turns(),
        [1, 2],
        "one upload at each turn end"
    );
    let lines = fake.transcript();
    let kinds: Vec<(u64, &str)> = lines
        .iter()
        .map(|l| (l["turn"].as_u64().unwrap(), l["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(kinds.first(), Some(&(1, "prompt")), "{lines:?}");
    assert_eq!(kinds.last(), Some(&(2, "turn_end")), "{lines:?}");
    assert_eq!(kinds.iter().filter(|k| k.1 == "prompt").count(), 2);
    assert_eq!(lines[0]["prompt"][0]["text"], DELEGATE);
    let said: Vec<&Value> = lines
        .iter()
        .filter(|l| l["update"]["sessionUpdate"] == "agent_message_chunk")
        .map(|l| &l["update"]["content"]["text"])
        .collect();
    assert!(said.contains(&&json!("Turn 1 done.")), "{said:?}");
    assert!(
        lines
            .iter()
            .any(|l| l["update"]["sessionUpdate"] == "usage_update"),
        "{lines:?}"
    );
    let end = lines.last().unwrap();
    assert_eq!(end["end"]["stop_reason"], "end_turn");
    assert_eq!(end["end"]["usage"]["input_tokens"], 120);
    let session = lines[0]["session"].as_str().unwrap();
    assert!(!session.is_empty() && lines.iter().all(|l| l["session"] == session));
    assert!(
        lines
            .iter()
            .all(|l| l["at"].as_str().unwrap().ends_with('Z'))
    );
}

#[tokio::test]
async fn goes_on_when_floor_services_refuses_the_transcript() {
    let (fake, floor_url) = start("answer: ok").await;
    fake.floor.lock().unwrap().accept_on_return = true;
    fake.floor.lock().unwrap().fail_transcript = true;
    let (_record, remote_url) = driver(Options::new(SECRET)).await;
    let dir = home();
    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_HOME", dir.to_str().unwrap())],
    );
    let out = exit(child, Duration::from_secs(60)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert!(log.contains("could not send the transcript"), "{log}");
    assert_eq!(fake.usage().len(), 1, "the turn was filed all the same");
    let kept = std::fs::read_to_string(dir.join(format!("transcripts/{ITEM}.jsonl"))).unwrap();
    assert!(kept.contains("\"kind\":\"turn_end\""), "{kept}");
    let noted = std::fs::read_to_string(dir.join(format!("transcripts/{ITEM}.jsonl.uploaded")))
        .unwrap_or_default();
    assert!(
        noted.is_empty() || noted.starts_with("0 "),
        "nothing was sent, so nothing is marked sent: {noted:?}"
    );
}

#[tokio::test]
async fn commits_in_handoff_then_works_in_the_same_session() {
    let request = format!("{DELEGATE}\nunderstanding: Plan it through beta");
    let (fake, floor_url) = start_with(&request, Duration::from_millis(800)).await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.state = "in_handoff".into();
        f.accept_on_return = true;
    }
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("session").len(), 1, "{log}");
    let system = record.of("session")[0]["system_prompt"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(system.contains("Handoff comes first."), "{system}");

    let prompts = record.of("prompt");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    let first = prompts[0]["text"][0].as_str().unwrap();
    assert!(
        first.starts_with(&format!(
            "You have a new work item in handoff: {ITEM}.\nTitle: Plan the launch\n\nRequest:\n{request}\n\nAcceptance check"
        )),
        "{first}"
    );
    assert!(first.contains("The plan is written down"), "{first}");
    assert!(first.contains("You have 2 rounds of push back."), "{first}");
    assert!(
        first.contains("Do not do the work before you commit"),
        "{first}"
    );
    let wake = prompts[1]["text"][0].as_str().unwrap();
    assert!(wake.contains("1 pending"), "{wake}");
    assert!(!wake.contains("is now in work"), "{wake}");
    assert!(!log.contains("waiting for the handoff"), "{log}");

    let calls = fake.calls();
    assert_eq!(
        names(&calls),
        [
            "work_item",
            "inbox",
            "commit_work_item",
            "work_item",
            "create_work_item",
            "work_item",
            "inbox",
            "accept",
            "return_result"
        ]
    );
    assert_eq!(calls[2].1, json!({"understanding": "Plan it through beta"}));
    assert!(!log.contains("the Work Item is now in work"), "{log}");
}

#[tokio::test]
async fn pushes_back_once_waits_for_the_amendment_then_commits() {
    let (fake, floor_url) =
        start("push_back: Which launch?\nunderstanding: The launch day\nanswer: done").await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.state = "in_handoff".into();
        f.accept_on_return = true;
        f.amend_after = Duration::from_millis(800);
    }
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("session").len(), 1, "{log}");
    let prompts = record.of("prompt");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(
        prompts[1]["text"][0]
            .as_str()
            .unwrap()
            .contains("1 pending")
    );

    let calls = fake.calls();
    assert_eq!(
        names(&calls),
        [
            "work_item",
            "inbox",
            "push_back",
            "work_item",
            "inbox",
            "commit_work_item",
            "work_item",
            "return_result"
        ]
    );
    assert_eq!(calls[2].1, json!({"reasons": "Which launch?"}));
    assert_eq!(calls[5].1, json!({"understanding": "The launch day"}));
    let inbox = record
        .of("tool")
        .into_iter()
        .filter(|t| t["name"] == "inbox")
        .nth(1)
        .unwrap();
    assert!(
        inbox["text"].as_str().unwrap().contains(AMENDMENT),
        "{inbox}"
    );

    let waiting = log
        .find("waiting for something new in the inbox state=pushed_back")
        .expect(&log);
    let woken = log.find("woken: something new in the inbox").expect(&log);
    let second = log.find("turn=2").expect(&log);
    assert!(waiting < woken && woken < second, "{log}");
}

#[tokio::test]
async fn amends_a_child_that_pushes_back() {
    let request = format!("{DELEGATE}\nreply: Any word will do\namend_request: Return any word");
    let (fake, floor_url) = start(&request).await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.child_push_back = Some("Which word?".into());
    }
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 3, "{log}");
    let calls = fake.calls();
    assert_eq!(
        names(&calls),
        [
            "work_item",
            "inbox",
            "create_work_item",
            "work_item",
            "inbox",
            "amend_work_item",
            "work_item",
            "inbox",
            "accept",
            "return_result"
        ]
    );
    assert_eq!(
        calls[5].1,
        json!({"item_id": CHILD, "reply": "Any word will do", "title": null, "request": "Return any word", "acceptance": null})
    );
}

#[tokio::test]
async fn waits_idle_until_woken_then_takes_one_turn() {
    let (fake, floor_url) = start_with(DELEGATE, Duration::from_millis(800)).await;
    fake.floor.lock().unwrap().accept_on_return = true;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 2);
    let waiting = log
        .find("waiting for something new in the inbox")
        .expect(&log);
    let woken = log.find("woken: something new in the inbox").expect(&log);
    let second = log.rfind("turn started").unwrap();
    assert!(waiting < woken && woken < second, "{log}");
    assert_eq!(fake.usage().len(), 2);
}

#[tokio::test]
async fn tells_floor_services_it_is_parked_after_a_turn_with_nothing_pending_and_never_during_one()
{
    let (fake, floor_url) = start_with(DELEGATE, Duration::from_millis(800)).await;
    fake.floor.lock().unwrap().accept_on_return = true;
    let mut options = Options::new(SECRET);
    options.turn_delay = Duration::from_millis(700);
    let (record, remote_url) = driver(options).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 2, "{log}");
    assert_eq!(fake.usage().len(), 2);
    // One call, made once the first turn's Spend Report was filed. The second turn ended
    // with the item accepted: the runner exits without parking, and the wake that started
    // it was not a reason to park.
    assert_eq!(fake.parked(), [1], "{log}");
}

#[tokio::test]
async fn tells_floor_services_again_after_a_poll_that_leads_to_no_turn() {
    let (fake, floor_url) = start("answer: done").await;
    let (_record, remote_url) = driver(Options::new(SECRET)).await;

    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_POLL_SECONDS", "1")],
    );
    until("the first turn is filed", || fake.usage().len() == 1).await;
    until("a poll leads to no turn and the runner parks again", || {
        fake.parked().len() >= 3
    })
    .await;
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert!(
        log.contains("no wake; reading the Work Item again"),
        "{log}"
    );
    assert_eq!(fake.usage().len(), 1, "no turn was taken");
    assert!(fake.parked().iter().all(|n| *n == 1), "{:?}", fake.parked());
}

#[tokio::test]
async fn tells_floor_services_again_after_a_wake_that_leads_to_no_turn() {
    let (fake, floor_url) = start("answer: done").await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the runner is parked", || !fake.parked().is_empty()).await;
    fake.set_state("pushed_back");
    until("the wake of a new state parks it again", || {
        fake.parked().len() == 2
    })
    .await;
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 1, "{log}");
    assert!(log.contains("woken"), "{log}");
    assert_eq!(fake.parked(), [1, 1], "{log}");
}

#[tokio::test]
async fn goes_on_when_floor_services_refuses_the_parked_call() {
    let (fake, floor_url) = start_with(DELEGATE, Duration::from_millis(800)).await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.fail_parked = true;
    }
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 2, "{log}");
    assert_eq!(fake.parked(), [1]);
    assert!(
        log.contains("could not tell floor-services that the runner is waiting")
            && log.contains("no parking today"),
        "{log}"
    );
}

#[tokio::test]
async fn returns_on_the_first_turn_reports_zero_and_waits_in_review() {
    let (fake, floor_url) = start("answer: done").await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let mut child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the first turn is filed", || fake.usage().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "matarunner exited while In Review"
    );
    child.start_kill().unwrap();
    let out = child.wait_with_output().await.unwrap();
    let log = log(&out);

    assert_eq!(fake.floor.lock().unwrap().state, "in_review");
    assert_eq!(record.of("prompt").len(), 1);
    assert_eq!(
        names(&fake.calls()),
        ["work_item", "inbox", "return_result"]
    );
    assert_eq!(fake.calls()[2].1, json!({"result": "done"}));
    assert_eq!(
        fake.usage(),
        vec![
            json!({"cost_usd": 0.0, "input_tokens": 0, "output_tokens": 0, "cache_read_tokens": 0, "cache_write_tokens": 0, "estimate": false, "model": "model-x"})
        ]
    );
    assert!(
        log.contains("state=in_review") && log.contains("waiting for something new in the inbox"),
        "{log}"
    );
    assert!(!log.contains("the Work Item is Accepted; done"), "{log}");
}

#[tokio::test]
async fn resumes_the_same_session_when_its_result_is_rejected() {
    let (fake, floor_url) = start("answer: done").await;
    fake.floor.lock().unwrap().reject_first_return_after = Some(Duration::from_millis(800));
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");

    assert_eq!(record.of("session").len(), 1, "{log}");
    let prompts = record.of("prompt");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert_eq!(prompts[0]["session"], prompts[1]["session"]);
    let wake = prompts[1]["text"][0].as_str().unwrap();
    assert!(
        wake.contains("inbox") && wake.contains("1 pending"),
        "{wake}"
    );

    assert_eq!(
        names(&fake.calls()),
        [
            "work_item",
            "inbox",
            "return_result",
            "work_item",
            "inbox",
            "return_result"
        ]
    );
    let inboxes: Vec<Value> = record
        .of("tool")
        .into_iter()
        .filter(|t| t["name"] == "inbox")
        .collect();
    assert_eq!(
        inboxes[1]["text"].as_str().unwrap(),
        format!(
            "1 new, oldest first:\n\n1. Your result was rejected by {CUSTOMER}. Reason:\n{REJECTION}"
        )
    );
    assert_eq!(fake.floor.lock().unwrap().state, "accepted");
    assert_eq!(fake.usage().len(), 2);

    let in_review = log.find("state=in_review").expect(&log);
    let waiting = log
        .find("waiting for something new in the inbox")
        .expect(&log);
    let woken = log.find("woken: something new in the inbox").expect(&log);
    let second = log.find("turn=2").expect(&log);
    let done = log.find("the Work Item is Accepted; done").expect(&log);
    assert!(
        in_review < woken && waiting < woken && woken < second && second < done,
        "{log}"
    );
    let done_line = log[done..].lines().next().unwrap();
    assert!(done_line.contains("state=accepted"), "{log}");
}

#[tokio::test]
async fn exits_when_woken_by_its_acceptance_while_in_review() {
    let (fake, floor_url) = start("answer: done").await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the first turn is filed", || fake.usage().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 1);
    let waiting = log.find("waiting for something new").expect(&log);
    let woken = log.find("woken: the Work Item is accepted").expect(&log);
    let done = log.find("the Work Item is Accepted; done").expect(&log);
    assert!(waiting < woken && woken < done, "{log}");
    assert!(
        !log.contains("no wake; reading the Work Item again"),
        "{log}"
    );
}

#[tokio::test]
async fn takes_no_turn_for_what_is_unread_once_accepted() {
    let (fake, floor_url) = start("answer: done").await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the first turn is filed", || fake.usage().len() == 1).await;
    fake.leave_unread("Your budget changed from $1.00 to $2.00 (by omega).");
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 1, "{log}");
    assert!(log.contains("the Work Item is Accepted; done"), "{log}");
    assert!(log.contains("pending=1"), "{log}");
}

#[tokio::test]
async fn reads_the_work_item_again_when_no_wake_comes() {
    let (fake, floor_url) = start("answer: done").await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_POLL_SECONDS", "1")],
    );
    until("the first turn is filed", || fake.usage().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    fake.floor.lock().unwrap().state = "accepted".into();
    let out = exit(child, Duration::from_secs(10)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 1);
    assert!(!log.contains("woken"), "{log}");
    let polled = log
        .find("no wake; reading the Work Item again")
        .expect(&log);
    let done = log.find("the Work Item is Accepted; done").expect(&log);
    assert!(polled < done, "{log}");
}

#[tokio::test]
async fn exits_when_its_item_is_accepted_as_soon_as_it_returns() {
    let (fake, floor_url) = start("answer: done").await;
    fake.floor.lock().unwrap().accept_on_return = true;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 1);
    assert_eq!(fake.floor.lock().unwrap().state, "accepted");
    assert!(log.contains("state=accepted"), "{log}");
    assert!(log.contains("the Work Item is Accepted; done"), "{log}");
}

#[tokio::test]
async fn exits_when_woken_by_the_cancel_while_in_review() {
    let (fake, floor_url) = start("answer: done").await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the first turn is filed", || fake.usage().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    fake.cancel();
    let out = exit(child, Duration::from_secs(10)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 1, "{log}");
    assert!(record.of("cancel").is_empty(), "no turn was running");
    let waiting = log.find("waiting for something new").expect(&log);
    let woken = log.find("woken: the Work Item is cancelled").expect(&log);
    let done = log
        .find("the Work Item is Cancelled; stopping")
        .expect(&log);
    assert!(waiting < woken && woken < done, "{log}");
    assert!(!log.contains("is Accepted"), "{log}");
    assert!(
        !log.contains("no wake; reading the Work Item again"),
        "{log}"
    );
}

#[tokio::test]
async fn cancels_the_turn_in_flight_files_its_spend_and_exits() {
    let (fake, floor_url) = start("answer: done").await;
    let mut options = Options::new(SECRET);
    options.turn_delay = Duration::from_secs(120);
    options.cost_per_turn = Some(0.02);
    options.tokens_per_turn = Some((100, 20));
    let (record, remote_url) = driver(options).await;

    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the turn is under way", || {
        names(&fake.calls()).contains(&"return_result")
    })
    .await;
    assert!(record.of("turn_end").is_empty(), "the turn has not ended");
    fake.cancel();
    let out = exit(child, Duration::from_secs(20)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");

    assert_eq!(record.of("cancel").len(), 1, "{log}");
    let ends = record.of("turn_end");
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!(ends[0]["cancelled"], json!(true));
    assert_eq!(record.of("prompt").len(), 1, "no turn after the cancel");

    let usage = fake.usage();
    assert_eq!(usage.len(), 1, "{usage:?}");
    assert!(
        (usage[0]["cost_usd"].as_f64().unwrap() - 0.02).abs() < 1e-9,
        "the last Spend Report carries what the turn spent: {usage:?}"
    );
    assert_eq!(
        (
            usage[0]["input_tokens"].as_u64(),
            usage[0]["output_tokens"].as_u64()
        ),
        (Some(100), Some(20))
    );

    let cancelling = log
        .find("cancelling the turn")
        .unwrap_or_else(|| panic!("{log}"));
    let reported = log.find("Spend Report for the turn").expect(&log);
    let stopped = log
        .find("the Work Item is Cancelled; stopping")
        .expect(&log);
    assert!(cancelling < reported && reported < stopped, "{log}");
}

#[tokio::test]
async fn does_not_start_on_an_item_that_is_already_cancelled() {
    let (fake, floor_url) = start(DELEGATE).await;
    fake.floor.lock().unwrap().state = "cancelled".into();
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert!(record.of("prompt").is_empty(), "{log}");
    assert!(fake.calls().is_empty());
    assert!(fake.usage().is_empty());
    // the cancel is seen on the wake stream while the Skills are prepared, or by the first read
    assert!(
        log.contains("the Work Item is Cancelled; stopping")
            || log.contains("the Work Item is Cancelled while the Skills were prepared"),
        "{log}"
    );
}

#[tokio::test]
async fn exits_non_zero_when_the_remote_agent_disconnects() {
    let (_fake, floor_url) = start(DELEGATE).await;
    let mut options = Options::new(SECRET);
    options.hang_up_on_turn = Some(1);
    let (record, remote_url) = driver(options).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert_eq!(record.of("hang_up").len(), 1);
    assert!(log.contains("stopped early"), "{log}");
    assert!(log.contains("the remote-acp harness"), "{log}");
    assert!(log.contains("SSE stream ended"), "{log}");
}

#[tokio::test]
async fn fails_at_initialize_when_the_remote_agent_cannot_take_tools_over_acp() {
    let (fake, floor_url) = start(DELEGATE).await;
    let mut options = Options::new(SECRET);
    options.mcp_over_acp = false;
    let (record, remote_url) = driver(options).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(
        log.contains("does not declare mcpCapabilities.acp"),
        "{log}"
    );
    assert!(record.of("session").is_empty());
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn presents_its_secret_and_fails_with_a_wrong_one() {
    let (_fake, floor_url) = start(DELEGATE).await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, "not-the-secret").await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(record.events().is_empty());
    assert!(
        !log.contains("not-the-secret"),
        "the secret leaked into the log"
    );
}

fn with_inputs(request: &str, state: &str) -> Value {
    let mut a = support::agent_json(request);
    a["state"] = json!(state);
    a["attachments"] = json!([
        {"label": "Spec", "size": 20, "sha256": "abc", "url": "/work_items/w/attachments/abc"},
        {"label": "Docs", "size": null, "url": "https://example.com/docs"}
    ]);
    a
}

#[tokio::test]
async fn lists_the_inputs_in_the_first_turn_of_an_item_in_work() {
    let (fake, floor_url) = support::start_as(
        with_inputs("answer: done", "in_work"),
        Duration::from_millis(100),
    )
    .await;
    let (record, remote_url) = driver(Options::new(SECRET)).await;
    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the first turn is filed", || fake.usage().len() == 1).await;
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    assert!(out.status.success(), "{}", log(&out));
    let first = record.of("prompt")[0]["text"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        first.starts_with("answer: done\n\nInputs attached to this item"),
        "{first}"
    );
    assert!(
        first.contains(&format!("- Spec (20 bytes, sha256 abc): {floor_url}/work_items/w/attachments/abc\n- Docs: https://example.com/docs")),
        "{first}"
    );
    assert!(
        first.contains("attach the same File to the child item you create"),
        "{first}"
    );
}

#[tokio::test]
async fn lists_the_inputs_in_the_handoff_message() {
    let (fake, floor_url) = support::start_as(
        with_inputs("answer: done", "in_handoff"),
        Duration::from_millis(100),
    )
    .await;
    fake.floor.lock().unwrap().state = "in_handoff".into();
    let (record, remote_url) = driver(Options::new(SECRET)).await;
    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the first turn is filed", || fake.usage().len() == 1).await;
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    assert!(out.status.success(), "{}", log(&out));
    let first = record.of("prompt")[0]["text"][0]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        first.starts_with(&format!("You have a new work item in handoff: {ITEM}.")),
        "{first}"
    );
    assert!(
        first.contains(&format!(
            "- Spec (20 bytes, sha256 abc): {floor_url}/work_items/w/attachments/abc"
        )),
        "{first}"
    );
    assert!(
        first.contains("- Docs: https://example.com/docs"),
        "{first}"
    );
    assert!(
        first.contains("A Station further down sees an input only if you attach the same File to the child item you create, so pass inputs on by intent"),
        "{first}"
    );
    assert!(
        first.find("Inputs attached").unwrap() < first.find("Review it").unwrap(),
        "{first}"
    );
}

#[tokio::test]
async fn exits_non_zero_after_a_failed_turn_though_the_remote_agent_stays_up() {
    let (fake, floor_url) = start(DELEGATE).await;
    let mut options = Options::new(SECRET);
    options.fail_turns = vec!["API Error: Request rejected (429)".into()];
    options.hold_close = true;
    let (record, remote_url) = driver(options).await;

    let started = std::time::Instant::now();
    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_LIMIT_RETRIES", "0")],
    );
    let out = exit(child, Duration::from_secs(60)).await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(started.elapsed() < Duration::from_secs(30), "{log}");
    assert_eq!(record.of("prompt").len(), 1, "{log}");
    assert!(log.contains("ERROR"), "{log}");
    assert!(log.contains("failed the turn"), "{log}");
    assert!(
        fake.transcript()
            .iter()
            .any(|l| l.to_string().contains("429")),
        "{log}"
    );
    assert_eq!(fake.statuses(), ["working", "gave_up"], "{log}");
}

#[tokio::test]
async fn exits_after_a_normal_end_though_the_remote_agent_holds_the_connection() {
    let (fake, floor_url) = start(DELEGATE).await;
    fake.floor.lock().unwrap().accept_on_return = true;
    let mut options = Options::new(SECRET);
    options.hold_close = true;
    let (_record, remote_url) = driver(options).await;

    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    let out = exit(child, Duration::from_secs(40)).await;
    assert!(out.status.success(), "{}", log(&out));
}

// The session reports (ADR-0023): what floor-services was sent on POST /session, in order.

fn runs(fake: &support::Fake) -> Vec<i64> {
    fake.sessions()
        .iter()
        .map(|s| s["run"].as_i64().unwrap())
        .collect()
}

#[tokio::test]
async fn reports_working_before_each_turn_and_idle_while_it_waits() {
    let (fake, floor_url) = start_with(DELEGATE, Duration::from_millis(800)).await;
    fake.floor.lock().unwrap().accept_on_return = true;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 2, "{log}");
    assert_eq!(
        fake.sessions(),
        [
            json!({"status": "working", "turn": 1, "run": 1}),
            json!({"status": "idle", "run": 1}),
            json!({"status": "working", "turn": 2, "run": 1}),
        ],
        "accepted: no report after the last turn; {log}"
    );
    assert_eq!(
        fake.parked(),
        [1],
        "the parked call stays for today's operator"
    );
    assert!(fake.refused_sessions().is_empty());
}

#[tokio::test]
async fn waits_out_a_model_limit_reported_waiting_then_continues_the_same_session() {
    let (fake, floor_url) = start("answer: done").await;
    fake.floor.lock().unwrap().accept_on_return = true;
    let mut options = Options::new(SECRET);
    options.fail_turns =
        vec!["after output: API Error: Request rejected (429) (reset after 2s)".into()];
    let (record, remote_url) = driver(options).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(fake.statuses(), ["working", "waiting", "working"], "{log}");
    let s = fake.sessions();
    assert_eq!(
        (s[0]["turn"].as_u64(), s[2]["turn"].as_u64()),
        (Some(1), Some(2))
    );
    let waiting = &s[1];
    assert_eq!(waiting["waiting_for"], "model_account");
    assert_eq!(waiting["turn"], 1);
    assert_eq!(waiting["run"], 1);
    let reason = waiting["reason"].as_str().unwrap();
    assert!(
        reason.contains("(429)") && !reason.contains('\n'),
        "{reason}"
    );
    let until = waiting["until"].as_str().unwrap();
    assert!(until.ends_with('Z'), "{until}");

    let prompts = record.of("prompt");
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert_eq!(prompts[0]["session"], prompts[1]["session"]);
    assert_eq!(record.of("session").len(), 1, "the same session");
    let again = prompts[1]["text"][0].as_str().unwrap();
    assert!(
        again.starts_with("Your last turn ended with an error:")
            && again.contains("Continue from where you stopped"),
        "{again}"
    );
    // not sent before the reset, by the wall clock
    let lines = fake.transcript();
    let second = lines
        .iter()
        .find(|l| l["kind"] == "prompt" && l["turn"] == 2)
        .unwrap();
    assert!(second["at"].as_str().unwrap() >= until, "{second} {until}");
    let retry = lines.iter().find(|l| l["kind"] == "retry").unwrap();
    assert_eq!(retry["retry"]["cause"], "model_limit");
    assert_eq!(retry["retry"]["retry_at"], until);
    assert_eq!(
        fake.usage().len(),
        2,
        "the refused turn is filed as any turn"
    );
    // Through both turns and the wait on the model account: always connected.
    fake.held_until(fake.sessions().len());
}

#[tokio::test]
async fn beats_with_its_run_through_a_long_turn_until_it_exits() {
    let (fake, floor_url) = start("answer: done").await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.run = Some(3);
    }
    let mut options = Options::new(SECRET);
    options.turn_delay = Duration::from_millis(3500);
    let (_record, remote_url) = driver(options).await;
    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    let beats = fake.heartbeats();
    assert!(
        beats
            .iter()
            .filter(|b| b.agent_reads == 0)
            .all(|b| b.body == json!({})),
        "no run before /agent is read: {beats:?}"
    );
    let known: Vec<_> = beats.iter().filter(|b| b.reports > 0).collect();
    assert!(
        known.iter().all(|b| b.body == json!({"run": 3})),
        "the run once known: {beats:?}"
    );
    let in_turn = known.iter().filter(|b| b.turns_ended == 0).count();
    assert!(in_turn >= 2, "beats go on through the turn: {beats:?}");
    for pair in beats.windows(2) {
        assert!(
            pair[1].at - pair[0].at < Duration::from_millis(1800),
            "a beat every second: {beats:?}"
        );
    }
}

#[tokio::test]
async fn goes_on_when_floor_services_does_not_take_the_heartbeat() {
    let (fake, floor_url) = start("answer: done").await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.heartbeat_status = Some(500);
    }
    let mut options = Options::new(SECRET);
    options.turn_delay = Duration::from_millis(4000);
    let (_record, remote_url) = driver(options).await;
    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("beats refused", || fake.heartbeats().len() >= 3).await;
    fake.floor.lock().unwrap().heartbeat_status = None;
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(fake.usage().len(), 1, "the turn went as usual");
    assert_eq!(
        log.matches("the heartbeat was not taken").count(),
        1,
        "one warning for the run of failures: {log}"
    );
    assert!(log.contains("the heartbeat is taken again"), "{log}");
}

#[tokio::test]
async fn opens_its_wake_stream_again_within_seconds_when_it_is_lost() {
    let (fake, floor_url) = start("answer: done").await;
    let (_record, remote_url) = driver(Options::new(SECRET)).await;
    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the runner waits in review", || {
        fake.statuses().last().map(String::as_str) == Some("idle")
    })
    .await;
    for _ in 0..3 {
        until("connected", || fake.wake_open() == 1).await;
        fake.cut_wakes();
        until("the stream is closed", || fake.wake_open() == 0).await;
        let lost = std::time::Instant::now();
        until("connected again", || fake.wake_open() == 1).await;
        assert!(
            lost.elapsed() < Duration::from_secs(2),
            "{:?}",
            lost.elapsed()
        );
    }
    fake.accept();
    let out = exit(child, Duration::from_secs(20)).await;
    assert!(out.status.success(), "{}", log(&out));
    until("the exit is seen", || fake.wake_open() == 0).await;
}

#[tokio::test]
async fn a_wake_before_the_reset_reports_waiting_again_with_the_new_run_and_sends_nothing() {
    let (fake, floor_url) = start("answer: done").await;
    let mut options = Options::new(SECRET);
    options.fail_turns = vec!["API Error: 429 usage limit (resets in 1h)".into()];
    let (record, remote_url) = driver(options).await;
    let dir = home();
    let name = dir.join("actor-name");
    std::fs::write(&name, format!("wi-{ITEM}\n")).unwrap();
    let listen = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().to_string()
    };
    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[
            ("MATARUNNER_LISTEN", &listen),
            ("MATARUNNER_WORK_ITEM_FROM", name.to_str().unwrap()),
            // a beat on the wake is not one that came at its time
            ("MATARUNNER_HEARTBEAT_SECONDS", "60"),
        ],
    );
    until("the runner reports waiting", || {
        fake.statuses().last().map(String::as_str) == Some("waiting")
    })
    .await;
    let until_first = fake.sessions()[1]["until"].clone();
    // A suspend and a resume: the operator reports `running` with a new run, then Substrate
    // probes /readyz after a quiet spell, which is the wake.
    fake.floor.lock().unwrap().run = Some(2);
    let probe = format!("http://{listen}/readyz");
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if reqwest::get(&probe).await.is_ok_and(|r| r.status() == 200) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the runner is ready again after the wake");
    until("the wait is reported again with the new run", || {
        runs(&fake).last() == Some(&2)
    })
    .await;
    until("a beat with the new run, at once on the wake", || {
        fake.heartbeats()
            .iter()
            .any(|b| b.body == json!({"run": 2}))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        record.of("prompt").len(),
        1,
        "nothing sent before the reset"
    );
    let s = fake.sessions();
    assert_eq!(fake.statuses()[..2], ["working", "waiting"]);
    assert!(
        s[2..]
            .iter()
            .all(|r| r["status"] == "waiting" && r["until"] == until_first),
        "{s:?}"
    );
    fake.accept();
    let out = exit(child, Duration::from_secs(20)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 1, "{log}");
    assert!(log.contains("woken before the wait is over"), "{log}");
    // The wake opened the stream again, and the item was never left with none open.
    let links = fake.links();
    assert!(
        links.iter().filter(|(_, open, _)| *open == 2).count() >= 1
            || links.iter().filter(|(_, open, _)| *open == 1).count() >= 2,
        "{links:?}"
    );
    fake.held_until(fake.sessions().len());
}

#[tokio::test]
async fn retries_another_failure_reported_retrying_then_gives_up_and_exits_non_zero() {
    let (fake, floor_url) = start("answer: done").await;
    let mut options = Options::new(SECRET);
    options.fail_turns = vec!["Internal error: tool crashed".into(); 3];
    let (record, remote_url) = driver(options).await;

    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_RETRY_SECONDS", "1")],
    );
    until("the third turn is filed", || fake.usage().len() == 3).await;
    let third = std::time::Instant::now();
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(third.elapsed() < Duration::from_secs(15), "{log}");
    assert_eq!(record.of("prompt").len(), 3, "{log}");
    assert_eq!(
        fake.statuses(),
        [
            "working", "retrying", "working", "retrying", "working", "gave_up"
        ],
        "{log}"
    );
    let s = fake.sessions();
    let try_of = |r: &Value| {
        (
            r["retry"].as_u64(),
            r["retries"].as_u64(),
            r["turn"].as_u64(),
        )
    };
    assert_eq!(try_of(&s[1]), (Some(1), Some(2), Some(1)));
    assert_eq!(try_of(&s[3]), (Some(2), Some(2), Some(2)));
    assert!(s[1]["until"].as_str().unwrap().ends_with('Z'));
    assert!(s[1]["reason"].as_str().unwrap().contains("tool crashed"));
    let gave_up = &s[5];
    assert_eq!(gave_up["turn"], 3);
    let reason = gave_up["reason"].as_str().unwrap();
    assert!(
        reason.contains("turn 3")
            && reason.contains("failed 3 times")
            && reason.contains("tool crashed"),
        "{reason}"
    );
    assert!(
        fake.transcript()
            .iter()
            .any(|l| l["kind"] == "retry" && l["retry"]["gave_up"] == true),
        "the transcript was flushed with the give-up"
    );
    // The wake stream held until it gave up and exited.
    fake.held_until(6);
    until("the exit is seen", || fake.wake_open() == 0).await;
}

#[tokio::test]
async fn reads_the_work_item_again_and_reports_again_when_the_run_moved_on() {
    let (fake, floor_url) = start("answer: done").await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.run = Some(2);
        f.stale_run = Some(1);
    }
    let (_record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(
        fake.refused_sessions(),
        [(409, json!({"status": "working", "turn": 1, "run": 1}))]
    );
    assert_eq!(
        fake.sessions(),
        [json!({"status": "working", "turn": 1, "run": 2})],
        "{log}"
    );
}

#[tokio::test]
async fn carries_on_as_before_with_a_floor_services_without_the_session_route() {
    let (fake, floor_url) = start_with(DELEGATE, Duration::from_millis(800)).await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.no_session_route = true;
    }
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert_eq!(record.of("prompt").len(), 2, "{log}");
    assert_eq!(
        fake.refused_sessions().len(),
        3,
        "each report tried once, none again"
    );
    assert_eq!(log.matches("takes no session reports").count(), 1, "{log}");
    assert_eq!(fake.parked(), [1]);
}

#[tokio::test]
async fn a_report_floor_services_cannot_take_never_holds_up_the_turn_and_arrives_later() {
    let (fake, floor_url) = start("answer: done").await;
    fake.floor.lock().unwrap().session_down = true;
    let (record, remote_url) = driver(Options::new(SECRET)).await;

    let started = std::time::Instant::now();
    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    until("the first turn is filed", || fake.usage().len() == 1).await;
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(record.of("prompt").len(), 1);
    until("the reports are sent again", || {
        fake.refused_sessions().len() >= 3
    })
    .await;
    assert!(fake.sessions().is_empty());
    assert!(fake.refused_sessions().iter().all(|(s, _)| *s == 502));
    fake.floor.lock().unwrap().session_down = false;
    until("the newest report arrives", || !fake.sessions().is_empty()).await;
    assert_eq!(
        fake.sessions(),
        [json!({"status": "idle", "run": 1})],
        "the newest status won"
    );
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    assert!(out.status.success(), "{}", log(&out));
}

async fn one_turn_accepted(set: impl FnOnce(&mut support::Floor)) -> (support::Fake, String) {
    let (fake, floor_url) = start("answer: done").await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        set(&mut f);
    }
    let (_record, remote_url) = driver(Options::new(SECRET)).await;
    let out = runner(&floor_url, &remote_url, SECRET).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    (fake, log)
}

#[tokio::test]
async fn sends_no_run_while_matara_has_none_and_the_report_is_taken() {
    let (fake, log) = one_turn_accepted(|f| f.run = None).await;
    assert_eq!(
        fake.sessions(),
        [json!({"status": "working", "turn": 1})],
        "{log}"
    );
    assert!(fake.refused_sessions().is_empty());
}

#[tokio::test]
async fn sends_run_zero_as_it_is() {
    let (fake, log) = one_turn_accepted(|f| f.run = Some(0)).await;
    assert_eq!(
        fake.sessions(),
        [json!({"status": "working", "turn": 1, "run": 0})],
        "{log}"
    );
}

#[tokio::test]
async fn logs_and_drops_a_report_matara_refuses_for_its_fields() {
    let (fake, log) = one_turn_accepted(|f| f.refuse_sessions_with = Some(422)).await;
    assert!(fake.sessions().is_empty());
    assert_eq!(
        fake.refused_sessions(),
        [(422, json!({"status": "working", "turn": 1, "run": 1}))],
        "sent once, not again"
    );
    assert!(log.contains("the session report was refused"), "{log}");
}

#[tokio::test]
async fn drops_a_report_refused_for_its_run_when_the_run_never_moves() {
    let (fake, floor_url) = start("answer: done").await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.run = Some(2);
        f.stale_run = Some(1);
        f.stale_sticks = true;
    }
    let (_record, remote_url) = driver(Options::new(SECRET)).await;
    let child = spawn_runner(&floor_url, &remote_url, SECRET);
    let idle_refusals = |fake: &support::Fake| {
        fake.refused_sessions()
            .iter()
            .filter(|(s, b)| *s == 409 && b["status"] == "idle")
            .count()
    };
    until("the idle report is refused five times", || {
        idle_refusals(&fake) == 5
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(idle_refusals(&fake), 5, "dropped after five tries");
    assert!(fake.sessions().is_empty());
    fake.accept();
    let out = exit(child, Duration::from_secs(10)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert!(log.contains("dropping it"), "{log}");
}

#[tokio::test]
async fn keeps_waiting_when_the_work_item_cannot_be_read_during_the_wait() {
    let (fake, floor_url) = start("answer: done").await;
    {
        let mut f = fake.floor.lock().unwrap();
        f.accept_on_return = true;
        f.agent_down_while_waiting = true;
    }
    let mut options = Options::new(SECRET);
    options.fail_turns = vec!["API Error: Request rejected (429) (reset after 3s)".into()];
    let (record, remote_url) = driver(options).await;
    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_POLL_SECONDS", "1")],
    );
    let out = exit(child, Duration::from_secs(40)).await;
    let log = log(&out);
    assert!(out.status.success(), "{log}");
    assert!(
        log.contains("while waiting: cannot read the Work Item"),
        "{log}"
    );
    assert_eq!(record.of("prompt").len(), 2, "{log}");
    assert_eq!(fake.statuses(), ["working", "waiting", "working"], "{log}");
}

#[tokio::test]
async fn gives_up_within_fifteen_seconds_though_floor_services_cannot_take_the_report() {
    let (fake, floor_url) = start("answer: done").await;
    fake.floor.lock().unwrap().session_down = true;
    let mut options = Options::new(SECRET);
    options.fail_turns = vec!["Internal error: tool crashed".into()];
    options.hold_close = true;
    let (_record, remote_url) = driver(options).await;
    let child = spawn_runner_with(
        &floor_url,
        &remote_url,
        SECRET,
        &[("MATARUNNER_TURN_RETRIES", "0")],
    );
    until("the failed turn is filed", || fake.usage().len() == 1).await;
    let failed = std::time::Instant::now();
    let out = exit(child, Duration::from_secs(30)).await;
    let log = log(&out);
    assert!(!out.status.success(), "{log}");
    assert!(failed.elapsed() < Duration::from_secs(17), "{log}");
    assert!(
        log.contains("the give-up report was not taken in time"),
        "{log}"
    );
    assert!(
        fake.refused_sessions()
            .iter()
            .any(|(s, b)| *s == 502 && b["status"] == "gave_up"),
        "it was tried"
    );
}
