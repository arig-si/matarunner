use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent_client_protocol::{
    Agent, Client,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            AgentCapabilities, CancelNotification, ContentBlock, ContentChunk, Cost,
            InitializeRequest, InitializeResponse, McpCapabilities, McpRequestId, McpServer,
            McpServerAcpId, MessageMcpRequest, MessageMcpResponse, NewSessionRequest,
            NewSessionResponse, PromptRequest, PromptResponse, SessionCapabilities,
            SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption, SessionId,
            SessionNotification, SessionSystemPromptCapabilities, SessionUpdate,
            SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason, TextContent,
            Usage, UsageUpdate,
        },
    },
};
use agent_client_protocol_http::AcpHttpServer;
use axum::{
    Router,
    extract::Request,
    http::StatusCode,
    middleware::{self, Next},
    response::Response,
};
use serde_json::{Map, Value, json};

const MCP_VERSION: &str = "2026-07-28";

#[derive(Debug, Clone)]
pub struct Options {
    pub secret: String,
    pub mcp_over_acp: bool,
    /// Declares `mcpCapabilities.http`, as a harness that reaches the work item tools itself.
    /// Such a driver does not call them: it records each turn and ends it.
    pub mcp_http: bool,
    pub cost_per_turn: Option<f64>,
    pub tokens_per_turn: Option<(u64, u64)>,
    pub turn_delay: Duration,
    pub hang_up_on_turn: Option<u64>,
    /// The first prompts fail, each with the next of these as the error the prompt answers
    /// with (a JSON-RPC internal error whose data is the text), as a harness fails a turn the
    /// model refused. The connection stays up.
    pub fail_turns: Vec<String>,
    /// Never answers the client's closing `DELETE`, as a remote agent whose connection does
    /// not let go when the client is done.
    pub hold_close: bool,
}

impl Options {
    pub fn new(secret: impl Into<String>) -> Self {
        Options {
            secret: secret.into(),
            mcp_over_acp: true,
            mcp_http: false,
            cost_per_turn: None,
            tokens_per_turn: None,
            turn_delay: Duration::ZERO,
            hang_up_on_turn: None,
            fail_turns: Vec::new(),
            hold_close: false,
        }
    }
}

#[derive(Clone, Default)]
pub struct Record(Arc<Mutex<Vec<Value>>>, Option<Arc<std::path::PathBuf>>);

impl Record {
    /// A record that also appends each event to `path` as a line of JSON.
    pub fn to_file(path: impl Into<std::path::PathBuf>) -> Self {
        Record(Arc::default(), Some(Arc::new(path.into())))
    }

    fn push(&self, event: Value) {
        eprintln!("driver: {event}");
        if let Some(path) = &self.1 {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path.as_ref())
            {
                let _ = writeln!(f, "{event}");
            }
        }
        self.0.lock().unwrap().push(event);
    }

    pub fn events(&self) -> Vec<Value> {
        self.0.lock().unwrap().clone()
    }

    pub fn of(&self, kind: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|e| e["event"] == kind)
            .collect()
    }
}

#[derive(Default)]
struct Session {
    tools: Option<McpServerAcpId>,
    request: Option<String>,
    delegated: Option<String>,
    pushed_back: bool,
    turns: u64,
    cost: f64,
}

struct Driver {
    options: Options,
    record: Record,
    sessions: Mutex<HashMap<String, Session>>,
    ids: AtomicU64,
    /// A `session/cancel` ends the turn that is waiting out `turn_delay`.
    cancel: tokio::sync::Notify,
    /// What is left of `Options::fail_turns`.
    failures: Mutex<std::collections::VecDeque<String>>,
}

fn driver(options: Options, record: Record) -> Arc<Driver> {
    Arc::new(Driver {
        failures: Mutex::new(options.fail_turns.iter().cloned().collect()),
        options,
        record,
        sessions: Mutex::new(HashMap::new()),
        ids: AtomicU64::new(1),
        cancel: tokio::sync::Notify::new(),
    })
}

/// Serves one connection on stdin and stdout, as a spawned harness does.
pub async fn serve_stdio(options: Options, record: Record) -> Result<(), String> {
    use agent_client_protocol::ConnectTo;
    record.push(json!({"event": "environment", "vars": {
        "MATARA_TOKEN": std::env::var("MATARA_TOKEN").ok().filter(|v| !v.is_empty()).map(|_| "set"),
        "MATARA_URL": std::env::var("MATARA_URL").ok(),
        "MATARA_FLOOR_NAME": std::env::var("MATARA_FLOOR_NAME").ok(),
        "MATARA_FLOOR_ID": std::env::var("MATARA_FLOOR_ID").ok(),
        "MATARA_REVISION_ID": std::env::var("MATARA_REVISION_ID").ok(),
        "MATARA_REVISION": std::env::var("MATARA_REVISION").ok(),
        "MATARA_STATION_NAME": std::env::var("MATARA_STATION_NAME").ok(),
        "MATARA_STATION_ID": std::env::var("MATARA_STATION_ID").ok(),
        "MATARA_WORK_ORDER_ID": std::env::var("MATARA_WORK_ORDER_ID").ok(),
        "MATARA_WORK_ITEM_ID": std::env::var("MATARA_WORK_ITEM_ID").ok(),
        "MATARA_RUN": std::env::var("MATARA_RUN").ok(),
        "CLAUDE_CONFIG_DIR": std::env::var("CLAUDE_CONFIG_DIR").ok(),
        "ANTHROPIC_BASE_URL": std::env::var("ANTHROPIC_BASE_URL").ok(),
        "ANTHROPIC_AUTH_TOKEN": std::env::var("ANTHROPIC_AUTH_TOKEN").ok().map(|_| "set"),
    }}));
    agent(driver(options, record))
        .connect_to(agent_client_protocol::Stdio::new())
        .await
        .map_err(|e| e.to_string())
}

pub fn router(options: Options, record: Record) -> Router {
    let secret = options.secret.clone();
    let hold_close = options.hold_close;
    let driver = driver(options, record);
    let acp = AcpHttpServer::new(move || agent(driver.clone())).into_router();
    acp.layer(middleware::from_fn(move |req: Request, next: Next| {
        let expected = format!("Bearer {secret}");
        async move {
            let ok = req
                .headers()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v == expected);
            if ok && hold_close && req.method() == axum::http::Method::DELETE {
                std::future::pending().await
            } else if ok {
                next.run(req).await
            } else {
                Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body("missing or wrong secret".into())
                    .unwrap()
            }
        }
    }))
}

fn agent(d: Arc<Driver>) -> impl agent_client_protocol::ConnectTo<Client> {
    let (d1, d2, d3, d4, d5) = (d.clone(), d.clone(), d.clone(), d.clone(), d);
    Agent
        .v1()
        .name("test-driver")
        .on_receive_request(
            async move |r: InitializeRequest, responder, _cx| {
                d1.record.push(json!({"event": "initialize", "client": r.client_info.map(|i| i.name)}));
                responder.respond(
                    InitializeResponse::new(ProtocolVersion::V1).agent_capabilities(
                        AgentCapabilities::new()
                            .mcp_capabilities(
                                McpCapabilities::new()
                                    .acp(d1.options.mcp_over_acp)
                                    .http(d1.options.mcp_http),
                            )
                            .session_capabilities(
                                SessionCapabilities::new()
                                    .system_prompt(SessionSystemPromptCapabilities::new()),
                            ),
                    ),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |r: NewSessionRequest, responder, _cx| responder.respond(d2.new_session(r)),
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |r: SetSessionConfigOptionRequest, responder, _cx| {
                d3.record.push(json!({"event": "config", "id": r.config_id.to_string(), "value": serde_json::to_value(&r.value).unwrap()["value"]}));
                responder.respond(SetSessionConfigOptionResponse::new(options()))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |n: CancelNotification, _cx| {
                d5.record
                    .push(json!({"event": "cancel", "session": n.session_id.to_string()}));
                d5.cancel.notify_one();
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |r: PromptRequest, responder, cx: ConnectionTo<Client>| {
                let d = d4.clone();
                cx.clone().spawn(async move {
                    let failure = d.failures.lock().unwrap().pop_front();
                    if let Some(message) = failure {
                        d.record.push(json!({"event": "prompt", "session": r.session_id.to_string(), "text": texts(&r.prompt), "failed": message}));
                        // A text that starts with `after output:` fails once the agent said something.
                        if let Some(rest) = message.strip_prefix("after output:") {
                            let sid = r.session_id.to_string();
                            d.say(&cx, &sid, "Working ".into())?;
                            d.say(&cx, &sid, "on it.".into())?;
                            return responder.respond_with_error(
                                agent_client_protocol::Error::internal_error()
                                    .data(rest.trim().to_owned()),
                            );
                        }
                        return responder.respond_with_error(
                            agent_client_protocol::Error::internal_error().data(message),
                        );
                    }
                    match d.turn(&cx, r).await {
                        Ok(response) => responder.respond(response),
                        Err(e) => Err(e),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
}

fn options() -> Vec<SessionConfigOption> {
    let one = |id: &str, category| {
        SessionConfigOption::select(
            id.to_owned(),
            id.to_owned(),
            "default",
            vec![SessionConfigSelectOption::new("default", "Default")],
        )
        .category(category)
    };
    vec![
        one("model", SessionConfigOptionCategory::Model),
        one("effort", SessionConfigOptionCategory::ThoughtLevel),
    ]
}

fn texts(blocks: &[ContentBlock]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text(t) => Some(t.text.clone()),
            _ => None,
        })
        .collect()
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        l.trim()
            .strip_prefix(key)
            .and_then(|r| r.strip_prefix(':'))
            .map(str::trim)
    })
}

fn word_after<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let i = text.find(marker)? + marker.len();
    text[i..]
        .split(|c: char| c.is_whitespace() || c == ';' || c == ',')
        .find(|s| !s.is_empty())
}

impl Driver {
    fn new_session(&self, r: NewSessionRequest) -> NewSessionResponse {
        let id = format!("s{}", self.ids.fetch_add(1, Ordering::Relaxed));
        let system = r
            .system_prompt
            .as_ref()
            .map(|p| texts(&p.content).join("\n\n"));
        let mut tools = None;
        let mut servers = Vec::new();
        for s in &r.mcp_servers {
            match s {
                McpServer::Acp(a) => {
                    servers.push(json!({"type": "acp", "name": a.name}));
                    tools = Some(a.server_id.clone());
                }
                McpServer::Http(h) => {
                    let bearer = std::env::var("MATARA_TOKEN")
                        .ok()
                        .map(|token| format!("Bearer {token}"));
                    let headers = h.headers.iter().map(|header| {
                        json!({
                            "name": header.name,
                            "matches_runner_bearer": bearer.as_deref() == Some(header.value.as_str()),
                        })
                    }).collect::<Vec<_>>();
                    servers.push(
                        json!({"type": "http", "name": h.name, "url": h.url, "headers": headers}),
                    );
                }
                _ => servers.push(json!({"type": "other"})),
            }
        }
        self.record.push(json!({"event": "session", "session": id, "system_prompt": system, "mcp_servers": servers, "meta": r.meta}));
        self.sessions.lock().unwrap().insert(
            id.clone(),
            Session {
                tools,
                ..Session::default()
            },
        );
        NewSessionResponse::new(SessionId::new(id)).config_options(options())
    }

    async fn turn(
        &self,
        cx: &ConnectionTo<Client>,
        r: PromptRequest,
    ) -> Result<PromptResponse, agent_client_protocol::Error> {
        let sid = r.session_id.to_string();
        let prompt = texts(&r.prompt);
        let (turn, tools, request, delegated, pushed_back) = {
            let mut sessions = self.sessions.lock().unwrap();
            let s = sessions.entry(sid.clone()).or_default();
            s.turns += 1;
            if s.request.is_none() {
                s.request = prompt.last().cloned();
            }
            (
                s.turns,
                s.tools.clone(),
                s.request.clone().unwrap_or_default(),
                s.delegated.clone(),
                s.pushed_back,
            )
        };
        self.record
            .push(json!({"event": "prompt", "session": sid, "turn": turn, "text": prompt}));
        if self.options.hang_up_on_turn == Some(turn) {
            self.record.push(json!({"event": "hang_up", "turn": turn}));
            return Err(agent_client_protocol::Error::internal_error().data("the driver hangs up"));
        }
        let Some(tools) = tools else {
            if self.options.mcp_http {
                self.say(cx, &sid, format!("Turn {turn} done."))?;
                self.record
                    .push(json!({"event": "turn_end", "session": sid, "turn": turn}));
                return Ok(PromptResponse::new(StopReason::EndTurn));
            }
            return Err(agent_client_protocol::Error::invalid_params()
                .data("no work item tools were given"));
        };
        let mcp = Mcp {
            cx,
            server: tools,
            record: &self.record,
            ids: &self.ids,
        };
        if turn == 1 {
            let listed = mcp.request("tools/list", json!({})).await;
            let names: Vec<Value> = listed
                .ok()
                .and_then(|v| v["tools"].as_array().cloned())
                .unwrap_or_default()
                .iter()
                .map(|t| t["name"].clone())
                .collect();
            self.record.push(json!({"event": "tools", "names": names}));
        }
        let mut state = mcp.state().await;
        let inbox = mcp.tool("inbox", json!({})).await;
        if state.as_deref() == Some("in_handoff") {
            let amended = inbox.text.contains("Your item was amended");
            match field(&request, "push_back").filter(|_| !pushed_back && !amended) {
                Some(reasons) => {
                    mcp.tool("push_back", json!({"reasons": reasons})).await;
                    let mut sessions = self.sessions.lock().unwrap();
                    sessions.entry(sid.clone()).or_default().pushed_back = true;
                }
                None => {
                    let understanding = field(&request, "understanding").unwrap_or("ok");
                    mcp.tool("commit_work_item", json!({"understanding": understanding}))
                        .await;
                    state = mcp.state().await;
                }
            }
        }
        if let Some(child) = delegated
            .as_deref()
            .filter(|c| inbox.text.contains(&format!("pushed back on item {c}")))
        {
            let mut args = json!({
                "item_id": child,
                "reply": field(&request, "reply").unwrap_or("keep it as it is"),
            });
            if let Some(r) = field(&request, "amend_request") {
                args["request"] = json!(r);
            }
            mcp.tool("amend_work_item", args).await;
        }
        let returned = word_after(&inbox.text, "for item ")
            .filter(|_| inbox.text.contains("Result returned by"))
            .map(str::to_owned);
        let working = state.as_deref().is_none_or(|s| s == "in_work");
        if let Some(child) =
            returned.filter(|c| working && delegated.as_deref() == Some(c.as_str()))
        {
            let result = inbox
                .text
                .split_once("Result returned by")
                .and_then(|(_, r)| r.split_once(":\n"))
                .map_or("", |(_, r)| r)
                .trim()
                .to_owned();
            mcp.tool("accept", json!({"item_id": child})).await;
            mcp.tool(
                "return_result",
                json!({"result": format!("Accepted item {child}, which returned: {result}")}),
            )
            .await;
        } else if working && delegated.is_none() {
            match (field(&request, "supplier"), field(&request, "request")) {
                (Some(supplier), Some(child_request)) => {
                    let mut args = json!({
                        "supplier": supplier,
                        "title": field(&request, "title").unwrap_or("Delegated work"),
                        "request": child_request,
                        "acceptance": field(&request, "acceptance").unwrap_or("As requested"),
                        "budget": field(&request, "budget").unwrap_or("0.50"),
                    });
                    if let Some(p) = field(&request, "profile") {
                        args["profile"] = json!(p);
                    }
                    let created = mcp.tool("create_work_item", args).await;
                    if let Some(id) = word_after(&created.text, "Created item ") {
                        let mut sessions = self.sessions.lock().unwrap();
                        sessions.entry(sid.clone()).or_default().delegated = Some(id.to_owned());
                    }
                }
                _ => {
                    let answer = field(&request, "answer").unwrap_or("ok");
                    mcp.tool("return_result", json!({"result": answer})).await;
                }
            }
        }
        let cancelled = tokio::select! {
            () = tokio::time::sleep(self.options.turn_delay) => false,
            () = self.cancel.notified() => true,
        };
        if !cancelled {
            self.say(cx, &sid, format!("Turn {turn} done."))?;
        }
        if let Some(per_turn) = self.options.cost_per_turn {
            let total = {
                let mut sessions = self.sessions.lock().unwrap();
                let s = sessions.entry(sid.clone()).or_default();
                s.cost += per_turn;
                s.cost
            };
            cx.send_notification(SessionNotification::new(
                r.session_id.clone(),
                SessionUpdate::UsageUpdate(
                    UsageUpdate::new(1000, 100_000).cost(Cost::new(total, "USD")),
                ),
            ))?;
        }
        let mut response = PromptResponse::new(if cancelled {
            StopReason::Cancelled
        } else {
            StopReason::EndTurn
        });
        if let Some((input, output)) = self.options.tokens_per_turn {
            response = response.usage(Usage::new(input + output, input, output));
        }
        self.record.push(
            json!({"event": "turn_end", "session": sid, "turn": turn, "cancelled": cancelled}),
        );
        Ok(response)
    }

    fn say(
        &self,
        cx: &ConnectionTo<Client>,
        sid: &str,
        text: String,
    ) -> Result<(), agent_client_protocol::Error> {
        cx.send_notification(SessionNotification::new(
            SessionId::new(sid.to_owned()),
            SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::Text(
                TextContent::new(text),
            ))),
        ))
    }
}

struct Mcp<'a> {
    cx: &'a ConnectionTo<Client>,
    server: McpServerAcpId,
    record: &'a Record,
    ids: &'a AtomicU64,
}

struct ToolResult {
    text: String,
}

impl Mcp<'_> {
    async fn state(&self) -> Option<String> {
        let item = self.tool("work_item", json!({})).await;
        word_after(&item.text, "State: ").map(str::to_owned)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let mut p: Map<String, Value> = params.as_object().cloned().unwrap_or_default();
        p.insert(
            "_meta".into(),
            json!({
                "io.modelcontextprotocol/protocolVersion": MCP_VERSION,
                "io.modelcontextprotocol/clientCapabilities": {}
            }),
        );
        let id = McpRequestId::new(format!("r{}", self.ids.fetch_add(1, Ordering::Relaxed)));
        let r = self
            .cx
            .send_request(MessageMcpRequest::new(self.server.clone(), id, method).params(p))
            .block_task()
            .await
            .map_err(|e| e.to_string())?;
        match r {
            MessageMcpResponse::Result { result, .. } => Ok(result),
            MessageMcpResponse::Error { error, .. } => {
                Err(format!("MCP error {}: {}", error.code, error.message))
            }
            _ => Err("unknown MCP outcome".into()),
        }
    }

    async fn tool(&self, name: &str, arguments: Value) -> ToolResult {
        let r = self
            .request("tools/call", json!({"name": name, "arguments": arguments}))
            .await;
        let (text, is_error) = match &r {
            Ok(v) => (
                v["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                v["isError"].as_bool().unwrap_or(false),
            ),
            Err(e) => (e.clone(), true),
        };
        self.record.push(json!({"event": "tool", "name": name, "arguments": arguments, "text": text, "is_error": is_error}));
        ToolResult { text }
    }
}
