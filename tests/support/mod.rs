#![allow(dead_code)]

use std::{
    convert::Infallible,
    process::Output,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{any, get, post, put},
};
use futures::StreamExt;
use rmcp::{
    ErrorData, ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars::{self, JsonSchema},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    process::Child,
    sync::{oneshot, watch},
};
use tokio_stream::wrappers::WatchStream;

pub const ITEM: &str = "01900000-0000-7000-8000-0000000000a1";
pub const CHILD: &str = "01900000-0000-7000-8000-0000000000c1";
pub const CUSTOMER: &str = "omega";
pub const REJECTION: &str = "Say it in full";
pub const AMENDMENT: &str = "Plan only the launch day";
pub const TOKEN: &str = "matara-test-token";
pub const FILE_DIGEST: &str = "8f434346648f6b96df89dda901c5176b10a6d83961dd3c1ac88b59b2dc327aa4";
pub const STATION: &str = "st-1";

#[derive(Default)]
pub struct Floor {
    pub state: String,
    pub waited_ask: Option<String>,
    pub paused_above: bool,
    pub inbox: Vec<String>,
    pub usage: Vec<Value>,
    /// Each `PUT /parked`, as the number of Spend Reports filed before it: a runner that
    /// parks after its first turn ended shows 1, one that parked during it would show 0.
    pub parked: Vec<usize>,
    /// Answer `PUT /parked` with a 500.
    pub fail_parked: bool,
    /// Each `POST /transcript`: its `turn` and its body.
    pub transcript: Vec<(u64, String)>,
    /// Answer `POST /transcript` with a 500.
    pub fail_transcript: bool,
    pub calls: Vec<(String, Value)>,
    pub request: String,
    pub result_after: Duration,
    pub accept_on_return: bool,
    pub reject_first_return_after: Option<Duration>,
    pub push_back_round: u64,
    pub amend_after: Duration,
    pub child_push_back: Option<String>,
    /// What `/rest/v1/stations/{STATION}/setup` answers, and each Skill's archive by name.
    pub setup: Value,
    pub archives: std::collections::HashMap<String, Vec<u8>>,
    /// How long each Skill archive takes to be served: a slow preparation.
    pub archive_delay: Duration,
    /// When the last Skill archive was served in full.
    pub archive_served_at: Option<std::time::Instant>,
    /// The setup and archive requests, in order.
    pub fetched: Vec<String>,
    /// `actual.run` shown by the agent read and checked on Session reports.
    pub run: Option<i64>,
    /// Each session report taken, in order.
    pub sessions: Vec<Value>,
    /// Each session report refused, with the status it got.
    pub refused_sessions: Vec<(u16, Value)>,
    /// Answer Session reports with 502 while Matara is unavailable.
    pub session_down: bool,
    /// Answer every `PUT /session` with this status and a problem body, as Matara's 422.
    pub refuse_sessions_with: Option<u16>,
    /// Answer `/agent` with 502 after the first turn is filed, until the test restores reads.
    pub agent_down_while_waiting: bool,
    pub refused_agent_reads: Vec<Instant>,
    /// The wake streams open now.
    pub wake_open: usize,
    /// Whether a wake stream has emitted its initial state.
    pub wake_baseline_sent: bool,
    /// How many times `/agent` was read.
    pub agent_reads: usize,
    /// Signal once the next successful `/agent` response is captured, then wait to release it.
    pub hold_agent_read: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    /// Each heartbeat that arrived, answered or not.
    pub heartbeats: Vec<Beat>,
    /// Answer `PUT /heartbeat` with this status and a problem body, as a Matara instance that
    /// fails; 204 when unset.
    pub heartbeat_status: Option<u16>,
    /// Each time a wake stream opened or closed, with the number open after it, and the number
    /// of session reports taken by then.
    pub links: Vec<(std::time::Instant, usize, usize)>,
}

/// One heartbeat as the Matara stub saw it.
#[derive(Debug, Clone)]
pub struct Beat {
    pub at: std::time::Instant,
    pub body: Value,
    /// `/agent` reads before it.
    pub agent_reads: usize,
    /// Spend Reports filed before it: turns ended.
    pub turns_ended: usize,
    /// Session reports taken before it.
    pub reports: usize,
}

#[derive(Clone)]
pub struct Fake {
    pub floor: Arc<Mutex<Floor>>,
    wake: Arc<watch::Sender<u64>>,
    /// Bumped to end every open wake stream from Matara's side.
    cut: Arc<watch::Sender<u64>>,
    agent: Arc<Value>,
}

/// An open wake stream: counted while it is served.
struct Link(Fake);

impl Link {
    fn open(f: &Fake) -> Link {
        let mut floor = f.floor.lock().unwrap();
        floor.wake_open += 1;
        let (open, reports) = (floor.wake_open, floor.sessions.len());
        floor.links.push((std::time::Instant::now(), open, reports));
        Link(f.clone())
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        let mut floor = self.0.floor.lock().unwrap();
        floor.wake_open -= 1;
        let (open, reports) = (floor.wake_open, floor.sessions.len());
        floor.links.push((std::time::Instant::now(), open, reports));
    }
}

impl Fake {
    /// Ends every open wake stream, as a Matara instance that drops its connections.
    pub fn cut_wakes(&self) {
        self.cut.send_modify(|n| *n += 1);
    }

    pub fn wake_open(&self) -> usize {
        self.floor.lock().unwrap().wake_open
    }

    pub fn links(&self) -> Vec<(std::time::Instant, usize, usize)> {
        self.floor.lock().unwrap().links.clone()
    }

    /// Checks that the runner held a wake stream open from its first session report until it
    /// was done: before `reports` session reports were taken, no stretch with none open lasted
    /// a second (a wake drops the dead stream and opens a new one at once).
    pub fn held_until(&self, reports: usize) {
        let links = self.links();
        let first = links
            .first()
            .expect("the runner never opened its wake stream");
        assert_eq!(
            first.2, 0,
            "the stream opened before the first report: {links:?}"
        );
        for (i, (at, open, by)) in links.iter().enumerate() {
            if *open > 0 || *by >= reports {
                continue;
            }
            let back = links[i + 1..].iter().find(|l| l.1 > 0);
            assert!(
                back.is_some_and(|b| b.0 - *at < Duration::from_secs(1)),
                "no stream open after only {by} of {reports} reports: {links:?}"
            );
        }
    }

    pub fn heartbeats(&self) -> Vec<Beat> {
        self.floor.lock().unwrap().heartbeats.clone()
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.floor.lock().unwrap().calls.clone()
    }

    pub fn parked(&self) -> Vec<usize> {
        self.floor.lock().unwrap().parked.clone()
    }

    pub fn sessions(&self) -> Vec<Value> {
        self.floor.lock().unwrap().sessions.clone()
    }

    /// The `status` of each session report taken, in order.
    pub fn statuses(&self) -> Vec<String> {
        self.sessions()
            .iter()
            .map(|s| s["status"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    pub fn refused_sessions(&self) -> Vec<(u16, Value)> {
        self.floor.lock().unwrap().refused_sessions.clone()
    }

    pub fn usage(&self) -> Vec<Value> {
        self.floor.lock().unwrap().usage.clone()
    }

    /// The transcript as it was sent to Matara, one JSON value a line.
    pub fn transcript(&self) -> Vec<Value> {
        self.floor
            .lock()
            .unwrap()
            .transcript
            .iter()
            .flat_map(|(_, part)| {
                part.lines()
                    .map(|l| serde_json::from_str(l).unwrap())
                    .collect::<Vec<Value>>()
            })
            .collect()
    }

    /// The `turn` of each `POST /transcript`.
    pub fn transcript_turns(&self) -> Vec<u64> {
        let floor = self.floor.lock().unwrap();
        floor.transcript.iter().map(|(t, _)| *t).collect()
    }

    fn call(&self, name: &str, args: Value) {
        self.floor.lock().unwrap().calls.push((name.into(), args));
    }

    pub fn leave_unread(&self, entry: &str) {
        self.floor.lock().unwrap().inbox.push(entry.into());
    }

    pub fn accept(&self) {
        self.floor.lock().unwrap().state = "accepted".into();
        self.wake.send_modify(|n| *n += 1);
    }

    pub fn cancel(&self) {
        self.floor.lock().unwrap().state = "cancelled".into();
        self.wake.send_modify(|n| *n += 1);
    }

    pub fn set_state(&self, state: &str) {
        self.floor.lock().unwrap().state = state.into();
        self.wake.send_modify(|n| *n += 1);
    }

    pub fn wait_on_ask(&self, ask: Option<&str>) {
        self.floor.lock().unwrap().waited_ask = ask.map(Into::into);
        self.wake.send_modify(|n| *n += 1);
    }

    pub fn pause_above(&self, paused: bool) {
        self.floor.lock().unwrap().paused_above = paused;
        self.wake.send_modify(|n| *n += 1);
    }

    pub fn arrive(&self, entry: impl Into<String>) {
        self.floor.lock().unwrap().inbox.push(entry.into());
        self.wake.send_modify(|n| *n += 1);
    }
}

pub fn agent_json(request: &str) -> Value {
    json!({
        "work_item_id": ITEM,
        "floor_id": "floor-1", "floor_name": "Floor One", "revision_id": "rev-1", "revision_number": 12, "order_id": "order-1",
        "title": "Plan the launch",
        "request": request,
        "acceptance": "The plan is written down",
        "state": "in_work",
        "pending": 0,
        "handoff_rounds": 2,
        "push_back_round": 0,
        "commitment": null,
        "station": {"id": "st-1", "name": "alpha", "setup": null, "title": "Lead", "job": "Splits work for others", "prompt": "Alpha's private prompt: be terse."},
        "profile": {"name": "remote", "harness": "remote-acp", "model": "model-x", "effort": "high"},
        "stations": [{
            "name": "beta", "title": "Worker", "job": "Does small tasks", "load": 0,
            "profiles": [
                {"name": "quick", "harness": "claude-code", "model": "model-q", "effort": "low", "when": "tiny tasks", "cost_hint": "cheap", "recommended": true},
                {"name": "careful", "harness": "codex", "model": "model-c", "when": "careful tasks"}
            ]
        }]
    })
}

pub async fn start(request: &str) -> (Fake, String) {
    start_with(request, Duration::from_millis(100)).await
}

pub async fn start_with(request: &str, result_after: Duration) -> (Fake, String) {
    start_as(agent_json(request), result_after).await
}

pub async fn start_as(assignment: Value, result_after: Duration) -> (Fake, String) {
    let request = assignment["request"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let fake = Fake {
        floor: Arc::new(Mutex::new(Floor {
            state: "in_work".into(),
            waited_ask: None,
            paused_above: false,
            archive_delay: Duration::ZERO,
            archive_served_at: None,
            request,
            result_after,
            setup: json!({"station_id": STATION, "floor_revision_id": "rev-1", "load_on_start": [], "skills": []}),
            run: Some(1),
            ..Floor::default()
        })),
        wake: Arc::new(watch::channel(0).0),
        cut: Arc::new(watch::channel(0).0),
        agent: Arc::new(assignment),
    };
    let tools_fake = fake.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(Tools::new(tools_fake.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().disable_allowed_hosts(),
    );
    let app = Router::new()
        .route(
            &format!("/work_items/{ITEM}/mcp"),
            any(move |req: Request| {
                let mcp = mcp.clone();
                async move { mcp.handle(req).await.map(Body::new) }
            }),
        )
        .route(
            &format!("/work_items/{ITEM}/extensions/com.example.fixture/session"),
            get(|| async { "extension-ready" }),
        )
        .route(&format!("/rest/v1/items/{ITEM}/agent"), get(agent))
        .route(&format!("/rest/v1/items/{ITEM}/wake"), get(wake))
        .route(&format!("/rest/v1/items/{ITEM}/spend"), post(usage))
        .route(&format!("/rest/v1/items/{ITEM}/parked"), put(parked))
        .route(&format!("/rest/v1/items/{ITEM}/session"), put(session))
        .route(&format!("/rest/v1/items/{ITEM}/heartbeat"), put(heartbeat))
        .route(
            &format!("/rest/v1/items/{ITEM}/transcript"),
            post(transcript),
        )
        .route(&format!("/rest/v1/stations/{STATION}/setup"), get(setup))
        .route("/rest/v1/revisions/rev-1/skills/{name}", get(archive))
        .route(
            &format!("/rest/v1/items/{ITEM}/attachments/{FILE_DIGEST}"),
            get(|| async { "hi" }),
        )
        .layer(axum::middleware::from_fn(
            |req: Request, next: axum::middleware::Next| async move {
                if req
                    .headers()
                    .get("authorization")
                    .is_some_and(|h| h == format!("Bearer {TOKEN}").as_str())
                {
                    next.run(req).await
                } else {
                    axum::http::StatusCode::UNAUTHORIZED.into_response()
                }
            },
        ))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, url)
}

async fn agent(State(f): State<Fake>) -> Response {
    let mut a = (*f.agent).clone();
    let hold = {
        let mut floor = f.floor.lock().unwrap();
        floor.agent_reads += 1;
        if floor.agent_down_while_waiting && !floor.usage.is_empty() {
            floor.refused_agent_reads.push(Instant::now());
            return (
                axum::http::StatusCode::BAD_GATEWAY,
                Json(json!({"errors":{"detail": "Matara is down"}})),
            )
                .into_response();
        }
        a["state"] = json!(floor.state);
        a["wanted"] = wanted(&floor);
        a["pending"] = json!(floor.inbox.len());
        a["request"] = json!(floor.request);
        a["push_back_round"] = json!(floor.push_back_round);
        a["actual"] = match floor.run {
            Some(run) => {
                json!({"value": "running", "run": run, "crashes": 0, "since": "2026-11-26T10:00:00Z"})
            }
            None => Value::Null,
        };
        a["session"] = floor
            .sessions
            .last()
            .cloned()
            .map(public_session)
            .unwrap_or(Value::Null);
        floor.hold_agent_read.take()
    };
    if let Some((captured, release)) = hold {
        captured.send(()).unwrap();
        release.await.unwrap();
    }
    Json(json!({"data": a})).into_response()
}

/// Matara `PUT /rest/v1/items/{id}/session`.
async fn session(State(f): State<Fake>, Json(body): Json<Value>) -> Response {
    let mut floor = f.floor.lock().unwrap();
    let refuse = |floor: &mut Floor, status: u16, body: Value| {
        // Exercise the runner's handling of an error response that echoes private output.
        let detail = body["setup_output"]
            .as_str()
            .unwrap_or("refused by the fake")
            .to_owned();
        floor.refused_sessions.push((status, body));
        (
            axum::http::StatusCode::from_u16(status).unwrap(),
            Json(json!({"errors": {"detail": detail}})),
        )
            .into_response()
    };
    if floor.session_down {
        return refuse(&mut floor, 502, body);
    }
    if let Some(status) = floor.refuse_sessions_with {
        return refuse(&mut floor, status, body);
    }
    if body["run"]
        .as_i64()
        .is_none_or(|run| floor.run.is_some_and(|actual| run < actual))
    {
        return refuse(&mut floor, 409, body);
    }
    floor.sessions.push(body.clone());
    Json(json!({"data": {"session": public_session(body)}})).into_response()
}

fn public_session(mut report: Value) -> Value {
    if let Some(report) = report.as_object_mut() {
        report.remove("setup_output");
    }
    report
}

/// Matara `PUT /rest/v1/items/{id}/heartbeat`.
async fn heartbeat(State(f): State<Fake>, Json(body): Json<Value>) -> Response {
    let mut floor = f.floor.lock().unwrap();
    let beat = Beat {
        at: std::time::Instant::now(),
        body,
        agent_reads: floor.agent_reads,
        turns_ended: floor.usage.len(),
        reports: floor.sessions.len(),
    };
    floor.heartbeats.push(beat);
    match floor.heartbeat_status {
        Some(status) => (
            axum::http::StatusCode::from_u16(status).unwrap(),
            Json(json!({"type": "about:blank", "title": "refused", "status": status, "detail": "refused by the fake"})),
        )
            .into_response(),
        None => Json(json!({"data": {"heard": {"run": floor.heartbeats.last().unwrap().body["run"]}}})).into_response(),
    }
}

async fn setup(State(f): State<Fake>) -> Json<Value> {
    f.floor.lock().unwrap().fetched.push("setup".into());
    Json(json!({"data": f.floor.lock().unwrap().setup}))
}

async fn archive(
    State(f): State<Fake>,
    axum::extract::Path(name): axum::extract::Path<String>,
) -> Response {
    f.floor
        .lock()
        .unwrap()
        .fetched
        .push(format!("archive {name}"));
    let delay = f.floor.lock().unwrap().archive_delay;
    tokio::time::sleep(delay).await;
    f.floor.lock().unwrap().archive_served_at = Some(std::time::Instant::now());
    match f.floor.lock().unwrap().archives.get(&name) {
        Some(bytes) => ([("content-type", "application/gzip")], bytes.clone()).into_response(),
        None => (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"errors":{"detail": format!("no Skill {name}")}})),
        )
            .into_response(),
    }
}

async fn parked(State(f): State<Fake>) -> Response {
    let mut floor = f.floor.lock().unwrap();
    let filed = floor.usage.len();
    floor.parked.push(filed);
    if floor.fail_parked {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"errors":{"detail": "no parking today"}})),
        )
            .into_response();
    }
    axum::http::StatusCode::NO_CONTENT.into_response()
}

async fn transcript(State(f): State<Fake>, Json(body): Json<Value>) -> Response {
    let mut floor = f.floor.lock().unwrap();
    if floor.fail_transcript {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"errors":{"detail": "no transcripts today"}})),
        )
            .into_response();
    }
    floor.transcript.push((
        body["turn"].as_u64().unwrap(),
        body["jsonl"].as_str().unwrap().to_owned(),
    ));
    Json(json!({"data": {"seq": floor.transcript.len()}})).into_response()
}

async fn usage(State(f): State<Fake>, Json(body): Json<Value>) -> Response {
    f.floor.lock().unwrap().usage.push(body.clone());
    let filed = body["amount_nano"].as_i64().unwrap() > 0;
    Json(json!({"data": {"filed": filed, "spend_report_id": if filed { json!("sr-1") } else { Value::Null }, "amount_nano": body["amount_nano"]}}))
        .into_response()
}

fn wanted(floor: &Floor) -> Value {
    let (value, reason) = match (floor.state.as_str(), &floor.waited_ask) {
        ("accepted" | "cancelled", _) => ("stopped", None),
        ("pushed_back" | "in_review", _) => ("idle", Some("customer")),
        ("paused", _) => ("idle", Some("budget")),
        _ if floor.paused_above => ("idle", Some("budget")),
        (_, Some(_)) => ("idle", Some("ask")),
        _ => ("running", None),
    };
    json!({"value": value, "reason": reason, "ask_id": floor.waited_ask, "since": "2026-11-26T10:00:00Z"})
}

async fn wake(State(f): State<Fake>) -> impl IntoResponse {
    let fake = f.clone();
    let link = Link::open(&f);
    let mut cut = f.cut.subscribe();
    cut.mark_unchanged();
    let mut last = (None, 0, Value::Null);
    let events = WatchStream::new(f.wake.subscribe())
        .take_until(async move {
            let _ = cut.changed().await;
        })
        .flat_map(move |_| {
            let _ = &link;
            let mut floor = fake.floor.lock().unwrap();
            let (state, pending, now_wanted) =
                (floor.state.clone(), floor.inbox.len(), wanted(&floor));
            let mut frames = Vec::new();
            let mut emit = |name, data: Value| {
                frames.push(Ok::<_, Infallible>(
                    Event::default().event(name).data(data.to_string()),
                ));
            };
            if matches!(state.as_str(), "accepted" | "cancelled") {
                emit(state.clone(), json!({"state": state}));
            } else {
                if last.0.as_ref() != Some(&state) {
                    emit("state".into(), json!({"state": state}));
                    floor.wake_baseline_sent |= last.0.is_none();
                }
                if last.2 != now_wanted {
                    emit("wanted".into(), now_wanted.clone());
                }
                if last.1 != pending && pending > 0 {
                    emit("inbox".into(), json!({"pending": pending}));
                }
            }
            last = (Some(state), pending, now_wanted);
            futures::stream::iter(frames)
        });
    Sse::new(events).keep_alive(KeepAlive::new().interval(Duration::from_secs(1)))
}

#[derive(Clone)]
struct Tools {
    fake: Fake,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CreateArgs {
    supplier: String,
    title: String,
    request: String,
    acceptance: String,
    #[schemars(schema_with = "dollars")]
    budget: Value,
    profile: Option<String>,
}

fn dollars(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": ["number", "string"]})
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ReturnArgs {
    result: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ItemArgs {
    item_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct CommitArgs {
    understanding: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PushBackArgs {
    reasons: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct AmendArgs {
    item_id: String,
    reply: String,
    title: Option<String>,
    request: Option<String>,
    acceptance: Option<String>,
}

fn result_of_child(fake: Fake, after: Duration) {
    tokio::spawn(async move {
        tokio::time::sleep(after).await;
        fake.arrive(format!(
            "Result returned by beta for item {CHILD}; accept(item_id) or reject(item_id, reason):\nok"
        ));
    });
}

fn ok(text: impl Into<String>) -> Result<CallToolResult, ErrorData> {
    Ok(CallToolResult::success(vec![ContentBlock::text(
        text.into(),
    )]))
}

#[tool_router]
impl Tools {
    fn new(fake: Fake) -> Self {
        Tools {
            fake,
            tool_router: Self::tool_router(),
        }
    }

    #[tool(description = "Your Work Item.")]
    async fn work_item(&self) -> Result<CallToolResult, ErrorData> {
        self.fake.call("work_item", json!({}));
        let f = self.fake.floor.lock().unwrap();
        ok(format!(
            "Work Item {ITEM}: Plan the launch\nState: {}\n\nRequest:\n{}",
            f.state, f.request
        ))
    }

    #[tool(description = "What arrived since you last called it.")]
    async fn inbox(&self) -> Result<CallToolResult, ErrorData> {
        self.fake.call("inbox", json!({}));
        let entries = std::mem::take(&mut self.fake.floor.lock().unwrap().inbox);
        if entries.is_empty() {
            return ok("Nothing new.");
        }
        self.fake.wake.send_modify(|n| *n += 1);
        ok(format!(
            "{} new, oldest first:\n\n1. {}",
            entries.len(),
            entries.join("\n\n")
        ))
    }

    #[tool(description = "Create a child of your item.")]
    async fn create_work_item(
        &self,
        Parameters(a): Parameters<CreateArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.fake.call(
            "create_work_item",
            json!({"supplier": a.supplier, "title": a.title, "request": a.request, "acceptance": a.acceptance, "budget": a.budget, "profile": a.profile}),
        );
        let fake = self.fake.clone();
        let (after, push_back) = {
            let f = fake.floor.lock().unwrap();
            (f.result_after, f.child_push_back.clone())
        };
        match push_back {
            Some(reasons) => {
                tokio::spawn(async move {
                    tokio::time::sleep(after).await;
                    fake.arrive(format!(
                        "beta pushed back on item {CHILD} (round 1 of 2). Its reasons:\n{reasons}\nReply with amend_work_item(item_id: \"{CHILD}\", reply, title?, request?, acceptance?), changing the item or keeping it as it is."
                    ));
                });
            }
            None => result_of_child(fake, after),
        }
        ok(format!(
            "Created item {CHILD} for {} with budget $0.50 and profile {}. Its state is in_handoff. Its result will arrive in your inbox.",
            a.supplier,
            a.profile.as_deref().unwrap_or("quick")
        ))
    }

    #[tool(description = "Commit to your item, stating your understanding.")]
    async fn commit_work_item(
        &self,
        Parameters(a): Parameters<CommitArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.fake.call(
            "commit_work_item",
            json!({"understanding": a.understanding}),
        );
        let mut floor = self.fake.floor.lock().unwrap();
        floor.state = "in_work".into();
        ok(format!(
            "Committed to {ITEM}. It is in work: do the work, then call return_result."
        ))
    }

    #[tool(description = "Push back on your item, giving your reasons.")]
    async fn push_back(
        &self,
        Parameters(a): Parameters<PushBackArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.fake.call("push_back", json!({"reasons": a.reasons}));
        let (round, after) = {
            let mut floor = self.fake.floor.lock().unwrap();
            floor.state = "pushed_back".into();
            floor.push_back_round += 1;
            (floor.push_back_round, floor.amend_after)
        };
        let fake = self.fake.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            fake.floor.lock().unwrap().state = "in_handoff".into();
            fake.arrive(format!(
                "Your item was amended by {CUSTOMER}, a reply to your push back:\nFair point\nNew request:\n{AMENDMENT}\nReview it again, then commit_work_item or push_back."
            ));
        });
        ok(format!(
            "Pushed back on {ITEM} (round {round} of 2). End your turn; your customer's reply arrives in your inbox."
        ))
    }

    #[tool(description = "Amend an item you created, replying to its push back.")]
    async fn amend_work_item(
        &self,
        Parameters(a): Parameters<AmendArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.fake.call(
            "amend_work_item",
            json!({"item_id": a.item_id, "reply": a.reply, "title": a.title, "request": a.request, "acceptance": a.acceptance}),
        );
        let after = self.fake.floor.lock().unwrap().result_after;
        result_of_child(self.fake.clone(), after);
        ok(format!(
            "Replied to the push back on {}; its supplier reviews it again.",
            a.item_id
        ))
    }

    #[tool(description = "Accept the result of an item you created.")]
    async fn accept(
        &self,
        Parameters(a): Parameters<ItemArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.fake.call("accept", json!({"item_id": a.item_id}));
        ok(format!("Accepted item {}. It is now accepted.", a.item_id))
    }

    #[tool(description = "Return your item's result.")]
    async fn return_result(
        &self,
        Parameters(a): Parameters<ReturnArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.fake.call("return_result", json!({"result": a.result}));
        let mut floor = self.fake.floor.lock().unwrap();
        floor.state = if floor.accept_on_return {
            "accepted"
        } else {
            "in_review"
        }
        .into();
        if let Some(after) = floor.reject_first_return_after.take() {
            floor.accept_on_return = true;
            let fake = self.fake.clone();
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                fake.floor.lock().unwrap().state = "in_work".into();
                fake.arrive(format!(
                    "Your result was rejected by {CUSTOMER}. Reason:\n{REJECTION}"
                ));
            });
        }
        ok("Returned your result to your customer. Your item is now in_review.")
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}

pub async fn driver(options: test_driver::Options) -> (test_driver::Record, String) {
    let record = test_driver::Record::default();
    let app = test_driver::router(options, record.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (record, format!("http://{addr}"))
}

pub async fn runner(floor_url: &str, remote_url: &str, secret: &str) -> Output {
    let child = spawn_runner(floor_url, remote_url, secret);
    tokio::time::timeout(Duration::from_secs(60), child.wait_with_output())
        .await
        .expect("matarunner did not exit within a minute")
        .unwrap()
}

pub fn spawn_runner(floor_url: &str, remote_url: &str, secret: &str) -> Child {
    spawn_runner_with(floor_url, remote_url, secret, &[])
}

pub fn spawn_runner_with(
    floor_url: &str,
    remote_url: &str,
    secret: &str,
    extra: &[(&str, &str)],
) -> Child {
    spawn(floor_url, remote_url, secret, extra, &[])
}

/// A fresh folder for one runner's `MATARUNNER_HOME`.
pub fn home() -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!(
        "matarunner-acceptance-{}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The runner with `extra` set (over the defaults) and `without` left unset.
pub fn spawn(
    floor_url: &str,
    remote_url: &str,
    secret: &str,
    extra: &[(&str, &str)],
    without: &[&str],
) -> Child {
    let home = home();
    let token_file = home.join("runner-token");
    std::fs::write(&token_file, TOKEN).unwrap();
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_matarunner"));
    cmd.env_clear()
        .env("MATARA_URL", floor_url)
        .env("MATARA_STATION_ID", STATION)
        .env("MATARUNNER_RUNNER_TOKEN_FILE", token_file)
        .env("MATARA_RUN", "1")
        .env("MATARA_WORK_ITEM_ID", ITEM)
        .env("MATARUNNER_HOME", home)
        .env("MATARUNNER_WORKDIR", std::env::temp_dir())
        .env("MATARUNNER_REMOTE_ACP_URL", remote_url)
        .env("MATARUNNER_REMOTE_ACP_SECRET", secret)
        .env("MATARUNNER_LOG", "info")
        .env("MATARUNNER_HEARTBEAT_SECONDS", "1")
        .envs(extra.iter().copied());
    for name in without {
        cmd.env_remove(name);
    }
    cmd.kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}

pub async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

pub async fn exit(child: Child, within: Duration) -> Output {
    tokio::time::timeout(within, child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("matarunner did not exit within {within:?}"))
        .unwrap()
}

pub fn log(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}
