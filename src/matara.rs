use std::{collections::BTreeMap, path::Path, time::Duration};

use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};

use crate::{config::Secret, prompt::TOOLS_SERVER};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use tokio::sync::{Notify, watch};
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Profile {
    pub name: String,
    pub harness: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub harness_settings: serde_json::Value,
}

/// What the runner installs before it has a Work Item: the Station's Skills and its
/// Revision's `load_on_start`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Setup {
    pub station_id: String,
    pub floor_revision_id: String,
    #[serde(default)]
    pub load_on_start: Vec<String>,
    #[serde(default)]
    pub skills: Vec<SetupSkill>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct SetupSkill {
    pub name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct TargetProfile {
    pub name: String,
    pub harness: String,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub cost_hint: Option<String>,
    #[serde(default)]
    pub recommended: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Station {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub job: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
    // The setup script is launch input; Secret redacts it from Debug.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub setup: Option<Secret>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct McpServer {
    pub name: String,
}

/// Item-bound endpoints at the configured Matara origin.
pub struct McpServers {
    pub matara: String,
    pub external: BTreeMap<String, String>,
}

impl McpServers {
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        std::iter::once((TOOLS_SERVER, self.matara.as_str())).chain(
            self.external
                .iter()
                .map(|(name, url)| (name.as_str(), url.as_str())),
        )
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Target {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub job: Option<String>,
    #[serde(default)]
    pub profiles: Vec<TargetProfile>,
}

/// An input of the Work Item: a link, or a File served by Matara.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Attachment {
    pub label: String,
    /// The File's size in bytes; none for a link.
    #[serde(default)]
    pub size: Option<u64>,
    /// The File's sha256, to attach it to a child item by `file_sha256`; none for a link.
    #[serde(default)]
    pub sha256: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Agent {
    pub work_item_id: String,
    pub order_id: String,
    pub floor_id: String,
    pub floor_name: String,
    pub revision_id: String,
    pub revision_number: u64,
    pub title: String,
    pub request: String,
    /// The attempt the item is on.
    #[serde(default)]
    pub attempt: u64,
    #[serde(default)]
    pub acceptance: Option<String>,
    pub state: String,
    pub pending: u64,
    #[serde(default)]
    pub handoff_rounds: u64,
    #[serde(default)]
    pub push_back_round: u64,
    #[serde(default)]
    pub commitment: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    pub station: Station,
    #[serde(default)]
    pub profile: Option<Profile>,
    #[serde(default)]
    pub stations: Vec<Target>,
    #[serde(default)]
    pub wanted: Option<Wanted>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Wanted {
    pub value: String,
    #[serde(default)]
    pub reason: Option<String>,
}

impl Agent {
    pub fn out_of_budget(&self) -> bool {
        self.wanted
            .as_ref()
            .is_some_and(|w| w.value == "idle" && w.reason.as_deref() == Some("budget"))
    }

    pub fn accepted(&self) -> bool {
        self.state == "accepted"
    }

    pub fn cancelled(&self) -> bool {
        self.state == "cancelled"
    }

    /// Nothing more is asked of the runner: the item is accepted or cancelled.
    pub fn finished(&self) -> bool {
        self.accepted() || self.cancelled()
    }

    pub fn rounds_left(&self) -> u64 {
        self.handoff_rounds.saturating_sub(self.push_back_round)
    }
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct Usage {
    pub cost_usd: f64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimate: bool,
    /// The profile's model, which the tokens are of.
    pub model: String,
}

/// Whether a report can be retried.
#[derive(Debug)]
pub enum ReportError {
    Retry(String),
    Refused(String),
    Unauthorized(String),
}

/// What the wake stream has told the runner so far: `count` goes up with each wake, and
/// `cancelled` is set for good once the Work Item is cancelled, so a turn in flight can
/// tell a cancel from any other wake.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Woken {
    pub count: u64,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalOwner {
    pub run: i64,
}

#[derive(Deserialize)]
pub struct ApprovalRecord {
    pub id: Uuid,
    pub run: i64,
    pub state: String,
    pub action: Option<String>,
}

#[derive(Debug)]
pub enum ApprovalError {
    Retry(String),
    NotRunning,
    Fenced(String),
    Refused(String),
}

#[derive(Clone, Copy, Default)]
pub struct ApprovalWake {
    pub revision: u64,
    pub ended: bool,
}

#[derive(Clone)]
pub struct Matara {
    http: reqwest::Client,
    root: String,
    item: String,
    base: String,
    run: Arc<AtomicI64>,
}

pub fn client(token: &Secret) -> Result<reqwest::Client, String> {
    let mut bearer = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
        .map_err(|_| "the runner token is not a valid bearer header".to_owned())?;
    bearer.set_sensitive(true);
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .default_headers(HeaderMap::from_iter([
            (AUTHORIZATION, bearer),
            (ACCEPT, HeaderValue::from_static("application/json")),
        ]))
        .build()
        .map_err(|e| format!("cannot build the Matara HTTP client: {e}"))
}

async fn check(r: reqwest::Response, what: &str) -> Result<reqwest::Response, String> {
    let status = r.status();
    if status.is_success() {
        return Ok(r);
    }
    let detail = error_detail(r).await;
    Err(format!("Matara could not {what}: {status} {detail}"))
}

async fn error_detail(response: reqwest::Response) -> String {
    response
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|body| {
            let errors = body.get("errors")?;
            Some(
                errors["detail"]
                    .as_str()
                    .map_or_else(|| errors.to_string(), str::to_owned),
            )
        })
        .unwrap_or_default()
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: T,
}

async fn data<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    what: &str,
) -> Result<T, String> {
    let response = request.send().await.map_err(unreachable)?;
    check(response, what)
        .await?
        .json::<Envelope<T>>()
        .await
        .map(|envelope| envelope.data)
        .map_err(|e| format!("cannot decode Matara's response to {what}: {e}"))
}

fn unreachable(error: reqwest::Error) -> String {
    format!("cannot reach Matara: {error}")
}

pub(crate) fn segment(value: &str) -> Result<&str, String> {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        Ok(value)
    } else {
        Err("invalid Matara path segment".to_owned())
    }
}

pub struct StationApi {
    http: reqwest::Client,
    root: String,
    station: String,
}

impl StationApi {
    pub fn new(http: reqwest::Client, root: &str, station: &str) -> Result<Self, String> {
        Ok(Self {
            http,
            root: root.to_owned(),
            station: segment(station)?.to_owned(),
        })
    }

    pub async fn setup(&self) -> Result<Setup, String> {
        let setup: Setup = data(
            self.http
                .get(format!(
                    "{}/rest/v1/stations/{}/setup",
                    self.root, self.station
                ))
                .timeout(Duration::from_secs(60)),
            "describe Station setup",
        )
        .await?;
        if setup.station_id != self.station {
            return Err("Matara setup names a different Station".into());
        }
        Ok(setup)
    }

    pub async fn archive(&self, revision: &str, name: &str, size: u64) -> Result<Vec<u8>, String> {
        let (revision, name) = (segment(revision)?, segment(name)?);
        download(
            self.http
                .get(format!(
                    "{}/rest/v1/revisions/{revision}/skills/{name}",
                    self.root
                ))
                .header(ACCEPT, "*/*")
                .timeout(Duration::from_secs(600)),
            size,
            &format!("download Skill {name}"),
        )
        .await
    }
}

async fn download(
    request: reqwest::RequestBuilder,
    size: u64,
    what: &str,
) -> Result<Vec<u8>, String> {
    let mut body = check(request.send().await.map_err(unreachable)?, what)
        .await?
        .bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(unreachable)?;
        if bytes.len() as u64 + chunk.len() as u64 > size {
            return Err(format!(
                "Matara sent more than {size} bytes while trying to {what}"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() as u64 != size {
        return Err(format!(
            "Matara sent fewer than {size} bytes while trying to {what}"
        ));
    }
    Ok(bytes)
}

impl Matara {
    pub fn new(
        http: reqwest::Client,
        root: &str,
        work_item_id: &str,
        run: i64,
    ) -> Result<Self, String> {
        let item = segment(work_item_id)?.to_owned();
        Ok(Self {
            http,
            root: root.to_owned(),
            base: format!("{root}/rest/v1/items/{item}"),
            item,
            run: Arc::new(AtomicI64::new(run)),
        })
    }

    pub fn run(&self) -> i64 {
        self.run.load(Ordering::Relaxed)
    }

    /// Only the runtime's explicit assignment can advance a resumed actor.
    pub fn resume_run(&self, run: i64) {
        self.run.fetch_max(run, Ordering::Relaxed);
    }

    pub fn mcp_url(&self) -> String {
        format!("{}/work_items/{}/mcp", self.root, self.item)
    }

    pub fn mcp_servers(&self, station: &Station) -> Result<McpServers, String> {
        let matara = self.mcp_url();
        let mut external = BTreeMap::new();
        for server in &station.mcp_servers {
            let name = segment(&server.name)
                .map_err(|_| "Matara sent a Station mcp_servers entry with an invalid name")?;
            if name == TOOLS_SERVER || external.contains_key(name) {
                return Err(format!(
                    "Matara sent a reserved or duplicate Station MCP name: {name}"
                ));
            }
            external.insert(name.to_owned(), format!("{matara}/{name}"));
        }
        Ok(McpServers { matara, external })
    }

    pub fn http(&self) -> reqwest::Client {
        self.http.clone()
    }

    pub async fn agent(&self) -> Result<Agent, String> {
        let agent: Agent = data(
            self.http
                .get(format!("{}/agent", self.base))
                .timeout(Duration::from_secs(60)),
            "describe the Work Item",
        )
        .await?;
        if agent.work_item_id != self.item {
            return Err("Matara agent view names a different Work Item".into());
        }
        Ok(agent)
    }

    pub async fn localize_files(&self, agent: &mut Agent, dir: &Path) -> Result<(), String> {
        for attachment in &mut agent.attachments {
            let Some(digest) = &attachment.sha256 else {
                continue;
            };
            let path = format!("/rest/v1/items/{}/attachments/{digest}", self.item);
            if digest.len() != 64
                || !digest.bytes().all(|b| b.is_ascii_hexdigit())
                || attachment.url != path
            {
                return Err("invalid Matara File attachment path or digest".into());
            }
            let size = attachment
                .size
                .ok_or("Matara File attachment has no size")?;
            let bytes = download(
                self.http
                    .get(format!("{}{path}", self.root))
                    .header(ACCEPT, "*/*")
                    .timeout(Duration::from_secs(600)),
                size,
                "download the input File",
            )
            .await?;
            let digest = digest.clone();
            let dir = dir.join(&self.item);
            let local = tokio::task::spawn_blocking(move || {
                let actual: String = Sha256::digest(&bytes)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                if !actual.eq_ignore_ascii_case(&digest) {
                    return Err("Matara File attachment digest mismatch".to_owned());
                }
                let path = dir.join(digest);
                std::fs::create_dir_all(&dir)
                    .and_then(|()| std::fs::write(&path, &bytes))
                    .map_err(|e| format!("cannot write input File {}: {e}", path.display()))?;
                Ok(path)
            })
            .await
            .map_err(|e| e.to_string())??;
            attachment.url = local.to_string_lossy().into_owned();
        }
        Ok(())
    }

    pub async fn parked(&self) -> Result<(), String> {
        let response = self
            .http
            .put(format!("{}/parked", self.base))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(unreachable)?;
        check(response, "record that the runner is parked").await?;
        Ok(())
    }

    pub async fn session(&self, body: &serde_json::Value) -> Result<(), ReportError> {
        report(
            self.http
                .put(format!("{}/session", self.base))
                .timeout(Duration::from_secs(40))
                .json(body),
            "record the Session",
            body.get("setup_output").is_none(),
        )
        .await
    }

    pub async fn approval_diagnostic(
        &self,
        request_id: Uuid,
        tool_name: &str,
    ) -> Result<(), ApprovalError> {
        approval_response(
            self.http
                .put(format!("{}/approval-diagnostics/{request_id}", self.base))
                .json(&serde_json::json!({"tool_name": tool_name})),
            "report an unsupported approval request",
        )
        .await
        .map(|_| ())
    }

    pub async fn raise_approval(
        &self,
        body: &serde_json::Value,
    ) -> Result<ApprovalRecord, ApprovalError> {
        approval_data(
            self.http
                .post(format!("{}/approval-requests", self.base))
                .json(body),
            "raise the approval request",
        )
        .await
    }

    pub async fn read_approval(&self, id: Uuid) -> Result<ApprovalRecord, ApprovalError> {
        approval_data(
            self.http
                .get(format!("{}/approval-requests/{id}", self.base)),
            "read the approval request",
        )
        .await
    }

    pub async fn close_approval(&self, id: Uuid) -> Result<(), ApprovalError> {
        approval_response(
            self.http
                .put(format!("{}/approval-requests/{id}/close", self.base)),
            "close the approval request",
        )
        .await
        .map(|_| ())
    }

    pub async fn heartbeat(&self, run: i64, within: Duration) -> Result<(), ReportError> {
        report(
            self.http
                .put(format!("{}/heartbeat", self.base))
                .timeout(within)
                .json(&serde_json::json!({"run": run})),
            "record the heartbeat",
            true,
        )
        .await
    }

    pub async fn spend(&self, usage: &Usage) -> Result<serde_json::Value, String> {
        let count = |n: u64| n.min(i64::MAX as u64);
        let body = serde_json::json!({
            "amount_nano": nanodollars(usage.cost_usd),
            "input_tokens": count(usage.input_tokens),
            "output_tokens": count(usage.output_tokens),
            "cache_read_tokens": count(usage.cache_read_tokens),
            "cache_write_tokens": count(usage.cache_write_tokens),
            "estimate": usage.estimate,
            "model": usage.model,
        });
        data(
            self.http
                .post(format!("{}/spend", self.base))
                .timeout(Duration::from_secs(60))
                .json(&body),
            "file the Spend Report",
        )
        .await
    }

    pub async fn transcript(
        &self,
        turn: u64,
        attempt: u64,
        file: &str,
        from: u64,
        part: Vec<u8>,
    ) -> Result<(), ReportError> {
        let jsonl = String::from_utf8(part)
            .map_err(|_| ReportError::Refused("transcript part is not UTF-8".into()))?;
        let mut body =
            serde_json::json!({"turn": turn, "file": file, "from": from, "jsonl": jsonl});
        if attempt > 0 {
            body["attempt"] = attempt.into();
        }
        report(
            self.http
                .post(format!("{}/transcript", self.base))
                .timeout(Duration::from_secs(30))
                .json(&body),
            "keep the transcript",
            true,
        )
        .await
    }

    /// Like `wakes`, but `reopen` drops the stream and opens it again, and counts
    /// as a wake. An actor resumed from a snapshot calls it: its old connection
    /// did not survive the suspend.
    pub fn wakes_reopened_by(
        &self,
        reopen: Arc<Notify>,
    ) -> (watch::Receiver<Woken>, watch::Receiver<ApprovalWake>) {
        let (tx, rx) = watch::channel(Woken::default());
        let (approval_tx, approval_rx) = watch::channel(ApprovalWake::default());
        let this = self.clone();
        tokio::spawn(async move {
            let initial = Duration::from_millis(250);
            let mut delay = initial;
            let mut last = Seen::default();
            loop {
                let opened = tokio::time::Instant::now();
                tokio::select! {
                    result = this.follow_wakes(&tx, &approval_tx, &mut last) => {
                        match result {
                            Ok(true) => {
                                tx.closed().await;
                                return;
                            }
                            Ok(false) => tracing::debug!("wake stream ended, reconnecting"),
                            Err(e) => tracing::warn!(error = %e, "wake stream lost, reconnecting"),
                        }
                        if opened.elapsed() >= Duration::from_secs(10) {
                            delay = initial;
                        }
                        tokio::select! {
                            () = tx.closed() => return,
                            () = reopen.notified() => {
                                tx.send_modify(|w| w.count += 1);
                                delay = initial;
                            },
                            () = tokio::time::sleep(delay) => {
                                delay = (delay * 2).min(Duration::from_secs(10));
                            },
                        }
                    },
                    () = tx.closed() => return,
                    () = reopen.notified() => {
                        tracing::info!("resumed: opening the wake stream again");
                        tx.send_modify(|w| w.count += 1);
                        delay = initial;
                    }
                }
            }
        });
        (rx, approval_rx)
    }

    /// Returns true when this item or credential cannot open another wake stream.
    async fn follow_wakes(
        &self,
        tx: &watch::Sender<Woken>,
        approval_tx: &watch::Sender<ApprovalWake>,
        last: &mut Seen,
    ) -> Result<bool, String> {
        let opening = self
            .http
            .get(format!("{}/wake", self.base))
            .header(ACCEPT, "text/event-stream")
            .send();
        let r = tokio::time::timeout(WAKE_STREAM_IDLE, opening)
            .await
            .map_err(|_| "timed out opening the wake stream".to_owned())?
            .map_err(unreachable)?;
        if r.status() == reqwest::StatusCode::UNAUTHORIZED {
            tracing::warn!("Matara refused the runner credential for the wake stream");
            approval_tx.send_modify(|wake| wake.ended = true);
            return Ok(true);
        }
        if !r.status().is_success() {
            return Err(format!("Matara could not stream wakes: {}", r.status()));
        }
        let mut body = r.bytes_stream();
        let mut buf = String::new();
        while let Some(chunk) = tokio::time::timeout(WAKE_STREAM_IDLE, body.next())
            .await
            .map_err(|_| "the wake stream was idle for 30 seconds".to_owned())?
        {
            let chunk = chunk.map_err(unreachable)?;
            buf.push_str(&String::from_utf8_lossy(&chunk).replace('\r', ""));
            while let Some((event, rest)) = split_event(&buf) {
                buf = rest;
                match wake_of(&event) {
                    Some(Wake::Inbox(pending)) if pending > 0 => {
                        tracing::info!(pending, "woken: something new in the inbox");
                        tx.send_modify(|w| w.count += 1);
                    }
                    Some(Wake::Inbox(_)) => {}
                    Some(Wake::ApprovalChanged(revision)) => {
                        // A baseline with the same revision also wakes every watcher.
                        approval_tx.send_modify(|wake| wake.revision = revision);
                    }
                    Some(terminal @ (Wake::Accepted | Wake::Cancelled)) => {
                        approval_tx.send_modify(|wake| wake.ended = true);
                        let cancelled = terminal == Wake::Cancelled;
                        if cancelled {
                            tracing::info!("woken: the Work Item is cancelled");
                        } else {
                            tracing::info!("woken: the Work Item is accepted");
                        }
                        tx.send_modify(|w| {
                            w.count += 1;
                            w.cancelled = cancelled;
                        });
                        return Ok(true);
                    }
                    Some(Wake::State(state)) => {
                        if !last.state.is_empty() && state != last.state {
                            tracing::info!(%state, "woken: the Work Item changed state");
                            tx.send_modify(|w| w.count += 1);
                        }
                        last.state = state;
                    }
                    Some(Wake::Wanted(wanted)) => {
                        if !last.wanted.is_empty() && wanted != last.wanted {
                            tracing::info!(%wanted, "woken: what Matara wants of the runner changed");
                            tx.send_modify(|w| w.count += 1);
                        }
                        last.wanted = wanted;
                    }
                    None => {}
                }
            }
        }
        Ok(false)
    }
}

async fn approval_response(
    request: reqwest::RequestBuilder,
    what: &str,
) -> Result<reqwest::Response, ApprovalError> {
    let response = request
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|e| ApprovalError::Retry(unreachable(e)))?;
    let status = response.status();
    check(response, what)
        .await
        .map_err(|error| match status.as_u16() {
            408 | 429 | 500..=599 => ApprovalError::Retry(error),
            409 if error.ends_with("Approval run is not running yet") => ApprovalError::NotRunning,
            401 | 403 => ApprovalError::Fenced(error),
            409 if ["Approval run ended", "Work Item ended", "Work Order ended"]
                .iter()
                .any(|detail| error.ends_with(detail)) =>
            {
                ApprovalError::Fenced(error)
            }
            _ => ApprovalError::Refused(error),
        })
}

async fn approval_data<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
    what: &str,
) -> Result<T, ApprovalError> {
    approval_response(request, what)
        .await?
        .json::<Envelope<T>>()
        .await
        .map(|envelope| envelope.data)
        .map_err(|e| {
            ApprovalError::Retry(format!("cannot decode Matara's response to {what}: {e}"))
        })
}

async fn report(
    request: reqwest::RequestBuilder,
    what: &str,
    include_error_detail: bool,
) -> Result<(), ReportError> {
    let response = request
        .send()
        .await
        .map_err(|e| ReportError::Retry(unreachable(e)))?;
    let status = response.status();
    // Setup output is private. A server error may echo the field it rejected.
    if !status.is_success() {
        let mut error = format!("Matara could not {what}: {status}");
        if include_error_detail {
            error.push(' ');
            error.push_str(&error_detail(response).await);
        }
        return Err(match status.as_u16() {
            401 => ReportError::Unauthorized(error),
            408 | 429 | 500..=599 => ReportError::Retry(error),
            _ => ReportError::Refused(error),
        });
    }
    response
        .json::<Envelope<serde_json::Value>>()
        .await
        .map(|_| ())
        .map_err(|e| ReportError::Retry(format!("cannot decode Matara's response to {what}: {e}")))
}

/// Round the decimal USD value, avoiding a second floating point rounding at the half-nanodollar boundary.
fn nanodollars(usd: f64) -> i64 {
    if usd.is_nan() || usd <= 0.0 {
        return 0;
    }
    if usd >= i64::MAX as f64 / 1e9 {
        return i64::MAX;
    }
    let decimal = usd.to_string();
    let (whole, fraction) = decimal.split_once('.').unwrap_or((&decimal, ""));
    let mut digits = fraction.bytes().chain(std::iter::repeat(b'0'));
    let nano = digits
        .by_ref()
        .take(9)
        .fold(0_i64, |n, d| n * 10 + i64::from(d - b'0'));
    whole
        .parse::<i64>()
        .unwrap_or_default()
        .saturating_mul(1_000_000_000)
        .saturating_add(nano + i64::from(digits.next() >= Some(b'5')))
}

/// How long the wake stream may carry nothing, not even a keep-alive, before the runner drops it
/// and connects again.
const WAKE_STREAM_IDLE: Duration = Duration::from_secs(30);

fn split_event(buf: &str) -> Option<(String, String)> {
    let i = buf.find("\n\n")?;
    Some((buf[..i].to_owned(), buf[i + 2..].to_owned()))
}

#[derive(Default)]
struct Seen {
    state: String,
    wanted: String,
}

#[derive(Debug, PartialEq)]
enum Wake {
    Inbox(u64),
    ApprovalChanged(u64),
    Accepted,
    Cancelled,
    State(String),
    Wanted(String),
}

fn wake_of(event: &str) -> Option<Wake> {
    let mut name = "message";
    let mut data = String::new();
    for line in event.lines() {
        if let Some(v) = line.strip_prefix("event:") {
            name = v.trim();
        } else if let Some(v) = line.strip_prefix("data:") {
            data.push_str(v.trim());
        }
    }
    match name {
        "inbox" => serde_json::from_str::<serde_json::Value>(&data)
            .ok()?
            .get("pending")?
            .as_u64()
            .map(Wake::Inbox),
        "approval_changed" => serde_json::from_str::<serde_json::Value>(&data)
            .ok()?
            .get("revision")?
            .as_u64()
            .map(Wake::ApprovalChanged),
        "accepted" => Some(Wake::Accepted),
        "cancelled" => Some(Wake::Cancelled),
        "state" => serde_json::from_str::<serde_json::Value>(&data)
            .ok()?
            .get("state")?
            .as_str()
            .map(|s| Wake::State(s.to_owned())),
        "wanted" => serde_json::from_str::<serde_json::Value>(&data)
            .ok()?
            .get("value")?
            .as_str()
            .map(|s| Wake::Wanted(s.to_owned())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_inbox_accepted_and_cancelled_events_and_skips_keep_alives() {
        let (e, rest) = split_event("event: inbox\ndata: {\"pending\":2}\n\n: ping\n\nevent: accepted\ndata: {\"state\":\"accepted\"}\n\n").unwrap();
        assert_eq!(wake_of(&e), Some(Wake::Inbox(2)));
        let (e, rest) = split_event(&rest).unwrap();
        assert_eq!(wake_of(&e), None);
        let (e, rest) = split_event(&rest).unwrap();
        assert_eq!(wake_of(&e), Some(Wake::Accepted));
        assert!(split_event(&rest).is_none());
        assert_eq!(
            wake_of("event: cancelled\ndata: {\"state\":\"cancelled\"}"),
            Some(Wake::Cancelled)
        );
        assert_eq!(wake_of("event: other\ndata: {\"pending\":1}"), None);
        assert_eq!(
            wake_of("event: inbox\ndata: {\"pending\":0}"),
            Some(Wake::Inbox(0))
        );
        assert_eq!(
            wake_of("event: state\ndata: {\"state\":\"in_work\"}"),
            Some(Wake::State("in_work".into()))
        );
        assert_eq!(wake_of("event: state\ndata: {}"), None);
        assert_eq!(
            wake_of("event: approval_changed\ndata: {\"revision\":0}"),
            Some(Wake::ApprovalChanged(0))
        );
        assert_eq!(wake_of("event: approval_changed\ndata: {}"), None);
        assert_eq!(
            wake_of(
                "event: wanted\ndata: {\"value\":\"idle\",\"reason\":\"ask\",\"ask_id\":\"ask_1\",\"since\":\"2026-12-11T00:00:00Z\"}"
            ),
            Some(Wake::Wanted("idle".into()))
        );
        assert_eq!(wake_of("event: wanted\ndata: {}"), None);
    }

    #[test]
    fn reads_the_handoff_fields() {
        let a: Agent = serde_json::from_value(serde_json::json!({
            "work_item_id": "w", "order_id": "o", "floor_id": "f", "floor_name": "Floor", "revision_id": "rev", "revision_number": 12, "title": "t", "request": "r", "acceptance": "a", "state": "pushed_back", "pending": 0,
            "handoff_rounds": 2, "push_back_round": 1, "commitment": null, "extra": true,
            "station": {"id": "s", "name": "n", "setup": null}
        }))
        .unwrap();
        assert_eq!(a.acceptance.as_deref(), Some("a"));
        assert_eq!(a.rounds_left(), 1);
        assert!(a.attachments.is_empty(), "none sent reads as none");
    }

    #[test]
    fn is_out_of_budget_only_while_wanted_idle_for_the_budget() {
        let at = |wanted: serde_json::Value| -> Agent {
            serde_json::from_value(serde_json::json!({
                "work_item_id": "w", "order_id": "o", "floor_id": "f", "floor_name": "Floor", "revision_id": "rev", "revision_number": 12, "title": "t", "request": "r", "state": "in_work", "pending": 0,
                "station": {"id": "s", "name": "n", "setup": null},
                "wanted": wanted
            }))
            .unwrap()
        };
        let wanted = |value: &str, reason: Option<&str>| {
            at(
                serde_json::json!({"value": value, "reason": reason, "ask_id": null, "since": "2026-12-11T00:00:00Z"}),
            )
        };
        assert!(wanted("idle", Some("budget")).out_of_budget());
        assert!(!wanted("idle", Some("ask")).out_of_budget());
        assert!(!wanted("idle", Some("customer")).out_of_budget());
        assert!(!wanted("running", None).out_of_budget());
        assert!(!at(serde_json::Value::Null).out_of_budget());
    }

    #[test]
    fn rounds_spend_half_up_in_nanodollars() {
        assert_eq!(nanodollars(0.000000000499), 0);
        assert_eq!(nanodollars(0.0000000005), 1);
        assert_eq!(nanodollars(1.2345678905), 1_234_567_891);
    }

    #[test]
    fn reads_the_attachments() {
        let a: Agent = serde_json::from_value(serde_json::json!({
            "work_item_id": "w", "order_id": "o", "floor_id": "f", "floor_name": "Floor", "revision_id": "rev", "revision_number": 12, "title": "t", "request": "r", "state": "in_work", "pending": 0,
            "attachments": [{"label": "Spec", "size": 12, "sha256": "abc", "url": "http://matara.example/x"}, {"label": "Docs", "size": null, "url": "https://example.com/docs"}],
            "station": {"id": "s", "name": "n", "setup": null}
        }))
        .unwrap();
        assert_eq!(a.attachments.len(), 2);
        assert_eq!(a.attachments[0].size, Some(12));
        assert_eq!(a.attachments[0].sha256.as_deref(), Some("abc"));
        assert_eq!(a.attachments[1].size, None);
        assert_eq!(a.attachments[1].sha256, None);
    }

    #[test]
    fn is_done_only_once_accepted_or_cancelled() {
        let at = |state: &str| -> Agent {
            serde_json::from_value(serde_json::json!({
                "work_item_id": "w", "order_id": "o", "floor_id": "f", "floor_name": "Floor", "revision_id": "rev", "revision_number": 12, "title": "t", "request": "r", "state": state, "pending": 0,
                "station": {"id": "s", "name": "n", "setup": null, "title": null, "job": null, "prompt": null}
            }))
            .unwrap()
        };
        assert!(at("accepted").accepted() && at("accepted").finished());
        assert!(at("cancelled").cancelled() && at("cancelled").finished());
        assert!(!at("cancelled").accepted() && !at("accepted").cancelled());
        for state in [
            "in_handoff",
            "pushed_back",
            "in_work",
            "paused",
            "in_review",
        ] {
            let a = at(state);
            assert!(!a.accepted() && !a.cancelled() && !a.finished(), "{state}");
        }
    }
}
