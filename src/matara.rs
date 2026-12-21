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
    pub profiles: Vec<Profile>,
    #[serde(default)]
    pub mcp_server_names: Vec<String>,
    // The setup script is launch input; Secret redacts it from Debug.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub setup: Option<Secret>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Revision {
    pub id: String,
    pub number: u64,
    pub floor_id: String,
    #[serde(default)]
    pub handoff_rounds: u64,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Floor {
    pub id: String,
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
    #[serde(default)]
    pub url: Option<String>,
    /// The File's sha256, to attach it to a child item by `file_sha256`; none for a link.
    #[serde(default)]
    pub file_sha256: Option<String>,
    /// Where the runner keeps a File once it has downloaded it.
    #[serde(skip)]
    pub path: Option<String>,
}

/// The Work Item as the REST API's `WorkItemDetail` gives it.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WorkItem {
    pub id: String,
    pub work_order_id: String,
    pub station_id: String,
    #[serde(default)]
    pub profile: Option<String>,
    pub title: String,
    pub request: String,
    /// The attempt the item is on.
    #[serde(default)]
    pub attempt: u64,
    #[serde(default)]
    pub acceptance: Option<String>,
    pub state: String,
    #[serde(default)]
    pub push_back_count: u64,
    #[serde(default)]
    pub commitment: Option<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

impl WorkItem {
    pub fn out_of_budget(&self) -> bool {
        self.state == "paused"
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
}

/// What the Work Item runs in: its Station and the Station's Revision and Floor, and the
/// Stations it can hand off to. The runner reads them once, when it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignment {
    pub item: WorkItem,
    pub station: Station,
    pub destinations: Vec<Target>,
    pub revision: Revision,
    pub floor: Floor,
}

impl Assignment {
    pub fn rounds_left(&self) -> u64 {
        self.revision
            .handoff_rounds
            .saturating_sub(self.item.push_back_count)
    }

    /// The Station's Profile the Work Item names.
    pub fn profile(&self) -> Option<&Profile> {
        let name = self.item.profile.as_deref()?;
        self.station.profiles.iter().find(|p| p.name == name)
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
/// `inbox` is what the stream last said is unread, and `cancelled` is set for good once the Work Item is cancelled, so a turn in flight can
/// tell a cancel from any other wake.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Woken {
    pub count: u64,
    pub cancelled: bool,
    /// How many `inbox` events the stream has carried, and the count the last one gave.
    pub inbox_events: u64,
    pub inbox: u64,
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
    worker: String,
    runner: String,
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
                .get(format!("{}/runtime/v1/runner/setup", self.root))
                .timeout(Duration::from_secs(60)),
            "describe Station setup",
        )
        .await?;
        if setup.station_id != self.station {
            return Err("Matara setup names a different Station".into());
        }
        Ok(setup)
    }

    pub async fn archive(&self, name: &str, size: u64) -> Result<Vec<u8>, String> {
        let name = segment(name)?;
        download(
            self.http
                .get(format!("{}/runtime/v1/runner/skills/{name}", self.root))
                .header(ACCEPT, "*/*")
                .timeout(Duration::from_secs(600)),
            Size::Exactly(size),
            &format!("download Skill {name}"),
        )
        .await
    }
}

/// What a download may weigh: a Skill's size is known up front, a File's is not.
enum Size {
    Exactly(u64),
    AtMost(u64),
}

/// The most the runner takes for one input File.
const MAX_INPUT_FILE: u64 = 100 * 1024 * 1024;

async fn download(
    request: reqwest::RequestBuilder,
    size: Size,
    what: &str,
) -> Result<Vec<u8>, String> {
    let limit = match size {
        Size::Exactly(n) | Size::AtMost(n) => n,
    };
    let mut body = check(request.send().await.map_err(unreachable)?, what)
        .await?
        .bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(unreachable)?;
        if bytes.len() as u64 + chunk.len() as u64 > limit {
            return Err(format!(
                "Matara sent more than {limit} bytes while trying to {what}"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if matches!(size, Size::Exactly(n) if bytes.len() as u64 != n) {
        return Err(format!(
            "Matara sent fewer than {limit} bytes while trying to {what}"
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
            worker: format!("{root}/worker/v1"),
            runner: format!("{root}/runtime/v1/runner"),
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
        format!("{}/mcp", self.worker)
    }

    pub fn mcp_servers(&self, station: &Station) -> Result<McpServers, String> {
        let matara = self.mcp_url();
        let mut external = BTreeMap::new();
        for name in &station.mcp_server_names {
            let name = segment(name)
                .map_err(|_| "Matara sent a Station mcp_server_names entry with an invalid name")?;
            if name == TOOLS_SERVER || external.contains_key(name) {
                return Err(format!(
                    "Matara sent a reserved or duplicate Station MCP name: {name}"
                ));
            }
            external.insert(
                name.to_owned(),
                format!("{}/work_items/{}/mcp/{name}", self.root, self.item),
            );
        }
        Ok(McpServers { matara, external })
    }

    pub fn http(&self) -> reqwest::Client {
        self.http.clone()
    }

    pub async fn work_item(&self) -> Result<WorkItem, String> {
        let work_item: WorkItem = data(
            self.http
                .get(format!("{}/work-item", self.runner))
                .timeout(Duration::from_secs(60)),
            "describe the Work Item",
        )
        .await?;
        if work_item.id != self.item {
            return Err("Matara Work Item view names a different Work Item".into());
        }
        Ok(work_item)
    }

    async fn read<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        what: &str,
    ) -> Result<T, String> {
        data(
            self.http
                .get(format!("{}/{path}", self.runner))
                .timeout(Duration::from_secs(60)),
            what,
        )
        .await
    }

    /// Reads what the Work Item runs in.
    pub async fn assignment(&self, item: WorkItem) -> Result<Assignment, String> {
        let station: Station = self.read("station", "describe the Station").await?;
        if station.id != item.station_id {
            return Err("Matara Station view names a different Station".into());
        }
        let destinations = self
            .read("stations", "list the Stations to hand off to")
            .await?;
        let revision = self.read("revision", "describe the Revision").await?;
        let floor = self.read("floor", "describe the Floor").await?;
        Ok(Assignment {
            item,
            station,
            destinations,
            revision,
            floor,
        })
    }

    pub async fn localize_files(&self, work_item: &mut WorkItem, dir: &Path) -> Result<(), String> {
        for attachment in &mut work_item.attachments {
            let Some(digest) = &attachment.file_sha256 else {
                continue;
            };
            if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("invalid Matara File attachment digest".into());
            }
            let bytes = download(
                self.http
                    .get(format!("{}/worker/v1/attachments/{digest}", self.root))
                    .header(ACCEPT, "*/*")
                    .timeout(Duration::from_secs(600)),
                Size::AtMost(MAX_INPUT_FILE),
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
            attachment.path = Some(local.to_string_lossy().into_owned());
        }
        Ok(())
    }

    pub async fn parked(&self) -> Result<(), String> {
        let response = self
            .http
            .put(format!("{}/parked", self.runner))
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
                .put(format!("{}/session", self.runner))
                .timeout(Duration::from_secs(40))
                .json(body),
            "record the Session",
            body.get("setup_output").is_none(),
        )
        .await
    }

    pub async fn approval_diagnostic(
        &self,
        run: i64,
        request_id: Uuid,
        tool_name: &str,
    ) -> Result<(), ApprovalError> {
        approval_response(
            self.http
                .put(format!("{}/approval-diagnostics/{request_id}", self.runner))
                .json(&serde_json::json!({"run": run, "tool_name": tool_name})),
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
                .post(format!("{}/approval-requests", self.runner))
                .json(body),
            "raise the approval request",
        )
        .await
    }

    pub async fn read_approval(&self, run: i64, id: Uuid) -> Result<ApprovalRecord, ApprovalError> {
        approval_data(
            self.http
                .get(format!("{}/approval-requests/{id}?run={run}", self.runner)),
            "read the approval request",
        )
        .await
    }

    pub async fn close_approval(&self, run: i64, id: Uuid) -> Result<(), ApprovalError> {
        approval_response(
            self.http
                .put(format!("{}/approval-requests/{id}/close", self.runner))
                .json(&serde_json::json!({"run": run})),
            "close the approval request",
        )
        .await
        .map(|_| ())
    }

    pub async fn heartbeat(&self, run: i64, within: Duration) -> Result<(), ReportError> {
        report(
            self.http
                .put(format!("{}/heartbeat", self.runner))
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
                .post(format!("{}/spend", self.worker))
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
                .post(format!("{}/transcript", self.runner))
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
            .get(format!("{}/wake", self.runner))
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
                        tx.send_modify(|w| {
                            w.count += 1;
                            w.inbox_events += 1;
                            w.inbox = pending;
                        });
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
}

#[derive(Debug, PartialEq)]
enum Wake {
    Inbox(u64),
    ApprovalChanged(u64),
    Accepted,
    Cancelled,
    State(String),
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
        assert_eq!(wake_of("event: wanted\ndata: {\"value\":\"idle\"}"), None);
    }

    fn item(state: &str) -> WorkItem {
        serde_json::from_value(serde_json::json!({
            "id": "w", "work_order_id": "o", "station_id": "s", "profile": null,
            "title": "t", "request": "r", "state": state, "attempt": 1, "push_back_count": 0,
            "budget_nano": 1, "spent_nano": 0
        }))
        .unwrap()
    }

    #[test]
    fn reads_the_handoff_fields() {
        let a = Assignment {
            item: serde_json::from_value(serde_json::json!({
                "id": "w", "work_order_id": "o", "station_id": "s", "profile": "quick",
                "title": "t", "request": "r", "acceptance": "a", "state": "pushed_back",
                "push_back_count": 1, "commitment": null, "extra": true
            }))
            .unwrap(),
            station: serde_json::from_value(serde_json::json!({
                "id": "s", "name": "n", "setup": null, "mcp_server_names": ["crm"],
                "profiles": [
                    {"name": "slow", "harness": "codex", "model": "m", "effort": null, "harness_settings": {}},
                    {"name": "quick", "harness": "claude-code", "model": "m2", "effort": "low", "harness_settings": {}}
                ]
            }))
            .unwrap(),
            destinations: vec![],
            revision: serde_json::from_value(serde_json::json!({
                "id": "rev", "number": 12, "floor_id": "f", "handoff_rounds": 2
            }))
            .unwrap(),
            floor: serde_json::from_value(serde_json::json!({"id": "f", "name": "Floor"})).unwrap(),
        };
        assert_eq!(a.item.acceptance.as_deref(), Some("a"));
        assert_eq!(a.rounds_left(), 1);
        assert!(a.item.attachments.is_empty(), "none sent reads as none");
        assert_eq!(a.profile().unwrap().model, "m2");
        assert_eq!(a.station.mcp_server_names, ["crm"]);
    }

    #[test]
    fn has_no_profile_when_the_item_names_none() {
        let mut a = Assignment {
            item: item("in_work"),
            station: serde_json::from_value(
                serde_json::json!({"id": "s", "name": "n", "setup": null}),
            )
            .unwrap(),
            destinations: vec![],
            revision: Revision {
                id: "r".into(),
                number: 1,
                floor_id: "f".into(),
                handoff_rounds: 0,
            },
            floor: Floor {
                id: "f".into(),
                name: "F".into(),
            },
        };
        assert!(a.profile().is_none());
        a.item.profile = Some("gone".into());
        assert!(a.profile().is_none());
    }

    #[test]
    fn is_out_of_budget_only_while_paused() {
        assert!(item("paused").out_of_budget());
        assert!(!item("in_work").out_of_budget());
        assert!(!item("in_review").out_of_budget());
    }

    #[test]
    fn rounds_spend_half_up_in_nanodollars() {
        assert_eq!(nanodollars(0.000000000499), 0);
        assert_eq!(nanodollars(0.0000000005), 1);
        assert_eq!(nanodollars(1.2345678905), 1_234_567_891);
    }

    #[test]
    fn reads_the_attachments() {
        let a: WorkItem = serde_json::from_value(serde_json::json!({
            "id": "w", "work_order_id": "o", "station_id": "s", "title": "t", "request": "r", "state": "in_work",
            "attachments": [{"label": "Spec", "file_sha256": "abc"}, {"label": "Docs", "url": "https://example.com/docs"}]
        }))
        .unwrap();
        assert_eq!(a.attachments.len(), 2);
        assert_eq!(a.attachments[0].file_sha256.as_deref(), Some("abc"));
        assert_eq!(a.attachments[0].url, None);
        assert_eq!(a.attachments[1].file_sha256, None);
        assert_eq!(
            a.attachments[1].url.as_deref(),
            Some("https://example.com/docs")
        );
    }

    #[test]
    fn is_done_only_once_accepted_or_cancelled() {
        let at = item;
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
