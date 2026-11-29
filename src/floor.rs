use std::time::Duration;

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use tokio::sync::{Notify, watch};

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

/// An input of the Work Item: a link, or a File floor-services serves at `url`.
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
    pub title: String,
    pub request: String,
    /// The attempt the item is on; 0 when floor-services does not say.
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
    /// Matara's `actual` of the item, as the operator reported it; none until reported, or
    /// from a floor-services that does not show it.
    #[serde(default)]
    pub actual: Option<Actual>,
}

/// What the runner reads of Matara's `actual`: the `run` the operator gave the actor on its
/// last start or wake, which every session report carries.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Actual {
    #[serde(default)]
    pub run: Option<i64>,
}

impl Agent {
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

    /// The run a session report carries; none while Matara has none.
    pub fn run(&self) -> Option<i64> {
        self.actual.as_ref().and_then(|a| a.run)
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

/// Why a part of the transcript was not kept.
#[derive(Debug)]
pub enum TranscriptError {
    /// Worth sending again: floor-services or Matara failed, or could not be reached.
    Retry(String),
    /// Refused for good (404, 413, 422, 400): sending it again would be refused again.
    Skip(String),
}

/// Why a session report was not taken.
#[derive(Debug)]
pub enum ReportError {
    /// floor-services or Matara failed, or could not be reached (502, 5xx, no answer): send it
    /// again.
    Retry(String),
    /// 409: the run moved on since the runner read it; read `/agent` again and report again.
    Moved(String),
    /// 404: a floor-services without the route (or an item not of its Floor).
    Absent(String),
    /// Refused for good (400, 422, ...): the same report would be refused again.
    Refused(String),
}

/// What the wake stream has told the runner so far: `count` goes up with each wake, and
/// `cancelled` is set for good once the Work Item is cancelled, so a turn in flight can
/// tell a cancel from any other wake.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Woken {
    pub count: u64,
    pub cancelled: bool,
}

#[derive(Clone)]
pub struct FloorServices {
    http: reqwest::Client,
    /// The configured floor-services URL, without a trailing slash.
    root: String,
    base: String,
}

async fn check(r: reqwest::Response, what: &str) -> Result<reqwest::Response, String> {
    let status = r.status();
    if status.is_success() {
        return Ok(r);
    }
    let body = r.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_owned))
        .unwrap_or(body);
    Err(format!(
        "floor-services refused to {what}: {status} {detail}"
    ))
}

/// floor-services as the runner of one Station sees it before it has a Work Item.
#[derive(Clone)]
pub struct StationServices {
    http: reqwest::Client,
    base: String,
}

impl StationServices {
    pub fn new(floor_services_url: &str, station_id: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("cannot build the HTTP client: {e}"))?;
        Ok(StationServices {
            http,
            base: format!("{floor_services_url}/stations/{station_id}"),
        })
    }

    pub async fn setup(&self) -> Result<Setup, String> {
        let r = self
            .http
            .get(format!("{}/setup", self.base))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| format!("cannot reach floor-services: {e}"))?;
        check(r, "describe the Station's setup")
            .await?
            .json()
            .await
            .map_err(|e| format!("floor-services answered /setup unexpectedly: {e}"))
    }

    /// The Skill's archive, at most `size` bytes as the setup gave it.
    pub async fn archive(&self, name: &str, size: u64) -> Result<Vec<u8>, String> {
        let r = self
            .http
            .get(format!("{}/skills/{name}/archive", self.base))
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .map_err(|e| format!("cannot reach floor-services: {e}"))?;
        let mut body = check(r, &format!("send the archive of the Skill {name}"))
            .await?
            .bytes_stream();
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|e| {
                format!("floor-services stopped sending the archive of the Skill {name}: {e}")
            })?;
            out.extend_from_slice(&chunk);
            if out.len() as u64 > size {
                return Err(format!(
                    "floor-services sent more than the {size} bytes of the Skill {name}'s archive"
                ));
            }
        }
        Ok(out)
    }
}

impl FloorServices {
    /// `url` of an input made absolute: floor-services names a File by its path alone when it
    /// has no public URL of its own, and a path is relative to the floor-services this runner
    /// is configured with. An absolute URL stays as it is.
    fn absolute(&self, url: &str) -> String {
        if url.starts_with('/') && !url.starts_with("//") {
            format!("{}{url}", self.root)
        } else {
            url.to_owned()
        }
    }

    pub fn new(floor_services_url: &str, work_item_id: &str) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| format!("cannot build the HTTP client: {e}"))?;
        Ok(FloorServices {
            http,
            root: floor_services_url.trim_end_matches('/').to_owned(),
            base: format!("{floor_services_url}/work_items/{work_item_id}"),
        })
    }

    pub fn mcp_url(&self) -> String {
        format!("{}/mcp", self.base)
    }

    pub fn http(&self) -> reqwest::Client {
        self.http.clone()
    }

    pub async fn agent(&self) -> Result<Agent, String> {
        let r = self
            .http
            .get(format!("{}/agent", self.base))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| format!("cannot reach floor-services: {e}"))?;
        let mut a: Agent = check(r, "describe the Work Item")
            .await?
            .json()
            .await
            .map_err(|e| format!("floor-services answered /agent unexpectedly: {e}"))?;
        for x in &mut a.attachments {
            x.url = self.absolute(&x.url);
        }
        Ok(a)
    }

    /// Tells floor-services the runner is going to wait: its turn ended with nothing pending,
    /// or a wake or poll led to no turn. floor-services keeps the mark until the item's next
    /// `/agent`, `/mcp` or `/usage` call, and an operator may suspend a runner that stays
    /// parked. Never sent during a turn.
    pub async fn parked(&self) -> Result<(), String> {
        let r = self
            .http
            .post(format!("{}/parked", self.base))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| format!("cannot reach floor-services: {e}"))?;
        check(r, "record that the runner is waiting").await?;
        Ok(())
    }

    /// Reports the session to Matara through floor-services: `body` is Matara's
    /// `PUT /work_items/{id}/session` body.
    pub async fn session(&self, body: &serde_json::Value) -> Result<(), ReportError> {
        let r = self
            .http
            .post(format!("{}/session", self.base))
            // longer than floor-services waits on Matara (30 s), so a report sent again never
            // overtakes one still in flight; the reporter runs off the turn's path
            .timeout(Duration::from_secs(40))
            .json(body)
            .send()
            .await
            .map_err(|e| ReportError::Retry(format!("cannot reach floor-services: {e}")))?;
        let status = r.status().as_u16();
        match check(r, "report the session").await {
            Ok(_) => Ok(()),
            Err(e) => Err(match status {
                409 => ReportError::Moved(e),
                404 => ReportError::Absent(e),
                400..=499 if status != 408 && status != 429 => ReportError::Refused(e),
                _ => ReportError::Retry(e),
            }),
        }
    }

    /// Tells floor-services, which passes it on to Matara in its own beat, that the runner is alive: `{run}` with the latest
    /// run it knows, `{}` before it knows one. Given up after `within`.
    pub async fn heartbeat(&self, run: Option<i64>, within: Duration) -> Result<(), String> {
        let body = match run {
            Some(r) => serde_json::json!({"run": r}),
            None => serde_json::json!({}),
        };
        let r = self
            .http
            .post(format!("{}/heartbeat", self.base))
            .timeout(within)
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("cannot reach floor-services: {e}"))?;
        check(r, "take the heartbeat").await?;
        Ok(())
    }

    pub async fn usage(&self, u: &Usage) -> Result<serde_json::Value, String> {
        let r = self
            .http
            .post(format!("{}/usage", self.base))
            .timeout(Duration::from_secs(60))
            .json(u)
            .send()
            .await
            .map_err(|e| format!("cannot reach floor-services: {e}"))?;
        check(r, "file the Spend Report")
            .await?
            .json()
            .await
            .map_err(|e| format!("floor-services answered /usage unexpectedly: {e}"))
    }

    /// Appends `part`, whole JSON lines of the session's transcript, to what floor-services
    /// keeps of it for the Work Item. `turn` is the turn that just ended, `attempt` the one the
    /// runner runs for, and `file` and `from` the runner's file and the byte offset of `part` in
    /// it: a part sent again is kept once.
    pub async fn transcript(
        &self,
        turn: u64,
        attempt: u64,
        file: &str,
        from: u64,
        part: Vec<u8>,
    ) -> Result<(), TranscriptError> {
        let mut query = format!("turn={turn}&file={file}&from={from}");
        if attempt > 0 {
            query.push_str(&format!("&attempt={attempt}"));
        }
        let r = self
            .http
            .post(format!("{}/transcript?{query}", self.base))
            .timeout(Duration::from_secs(30))
            .header("content-type", "application/x-ndjson")
            .body(part)
            .send()
            .await
            .map_err(|e| TranscriptError::Retry(format!("cannot reach floor-services: {e}")))?;
        let status = r.status();
        match check(r, "keep the transcript").await {
            Ok(_) => Ok(()),
            // this part will never be kept: sending it again changes nothing
            Err(e) if matches!(status.as_u16(), 400 | 404 | 413 | 422) => {
                Err(TranscriptError::Skip(e))
            }
            Err(e) => Err(TranscriptError::Retry(e)),
        }
    }

    /// Like `wakes`, but `reopen` drops the stream and opens it again, and counts
    /// as a wake. An actor resumed from a snapshot calls it: its old connection
    /// did not survive the suspend.
    pub fn wakes_reopened_by(&self, state: &str, reopen: Arc<Notify>) -> watch::Receiver<Woken> {
        let (tx, rx) = watch::channel(Woken::default());
        let this = self.clone();
        let mut last = state.to_owned();
        tokio::spawn(async move {
            let mut delay = Duration::from_millis(250);
            loop {
                tokio::select! {
                    r = this.follow_wakes(&tx, &mut last) => match r {
                        Ok(()) => delay = Duration::from_millis(250),
                        Err(e) => tracing::warn!(error = %e, "wake stream lost, reconnecting"),
                    },
                    () = reopen.notified() => {
                        tracing::info!("resumed: opening the wake stream again");
                        tx.send_modify(|w| w.count += 1);
                        delay = Duration::ZERO;
                    }
                }
                if tx.is_closed() {
                    return;
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).clamp(Duration::from_millis(250), Duration::from_secs(10));
            }
        });
        rx
    }

    async fn follow_wakes(
        &self,
        tx: &watch::Sender<Woken>,
        last: &mut String,
    ) -> Result<(), String> {
        let r = self
            .http
            .get(format!("{}/wake", self.base))
            .header("accept", "text/event-stream")
            .send()
            .await
            .map_err(|e| format!("cannot reach floor-services: {e}"))?;
        let mut body = check(r, "stream wakes").await?.bytes_stream();
        let mut buf = String::new();
        loop {
            // floor-services sends a keep-alive every 5 s: a stream silent for longer is a
            // connection that died without a close (floor-services moved, say), and the runner
            // connects again, so it keeps hearing its wakes.
            let Ok(next) = tokio::time::timeout(WAKE_STREAM_IDLE, body.next()).await else {
                return Err(format!(
                    "nothing on the wake stream for {}s",
                    WAKE_STREAM_IDLE.as_secs()
                ));
            };
            let Some(chunk) = next else {
                break;
            };
            let chunk = chunk.map_err(|e| e.to_string())?;
            buf.push_str(&String::from_utf8_lossy(&chunk).replace('\r', ""));
            while let Some((event, rest)) = split_event(&buf) {
                match wake_of(&event) {
                    Some(Wake::Inbox(pending)) => {
                        tracing::info!(pending, "woken: something new in the inbox");
                        tx.send_modify(|w| w.count += 1);
                    }
                    Some(Wake::Accepted) => {
                        tracing::info!("woken: the Work Item is accepted");
                        tx.send_modify(|w| w.count += 1);
                    }
                    Some(Wake::Cancelled) => {
                        tracing::info!("woken: the Work Item is cancelled");
                        tx.send_modify(|w| {
                            w.count += 1;
                            w.cancelled = true;
                        });
                    }
                    // Opened before the Work Item was read: the first state is where it starts
                    // from, not news (the session reads the item before its first turn anyway).
                    Some(Wake::State(state)) if last.is_empty() => *last = state,
                    Some(Wake::State(state)) if state != *last => {
                        tracing::info!(%state, "woken: the Work Item changed state");
                        *last = state;
                        tx.send_modify(|w| w.count += 1);
                    }
                    Some(Wake::State(_)) => {}
                    None => {}
                }
                buf = rest;
            }
        }
        Ok(())
    }
}

/// How long the wake stream may carry nothing, not even a keep-alive, before the runner drops it
/// and connects again.
const WAKE_STREAM_IDLE: Duration = Duration::from_secs(30);

fn split_event(buf: &str) -> Option<(String, String)> {
    let i = buf.find("\n\n")?;
    Some((buf[..i].to_owned(), buf[i + 2..].to_owned()))
}

#[derive(Debug, PartialEq)]
enum Wake {
    Inbox(u64),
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
            .filter(|n| *n > 0)
            .map(Wake::Inbox),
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
        assert_eq!(wake_of("event: inbox\ndata: {\"pending\":0}"), None);
        assert_eq!(
            wake_of("event: state\ndata: {\"state\":\"in_work\"}"),
            Some(Wake::State("in_work".into()))
        );
        assert_eq!(wake_of("event: state\ndata: {}"), None);
    }

    #[test]
    fn reads_the_handoff_fields() {
        let a: Agent = serde_json::from_value(serde_json::json!({
            "work_item_id": "w", "title": "t", "request": "r", "acceptance": "a", "state": "pushed_back", "pending": 0,
            "handoff_rounds": 2, "push_back_round": 1, "commitment": null, "extra": true,
            "station": {"id": "s", "name": "n"}
        }))
        .unwrap();
        assert_eq!(a.acceptance.as_deref(), Some("a"));
        assert_eq!(a.rounds_left(), 1);
        assert!(a.attachments.is_empty(), "none sent reads as none");
    }

    #[test]
    fn a_path_only_url_is_joined_onto_the_configured_floor_services() {
        let f = FloorServices::new("http://fs:8080/", "w").unwrap();
        assert_eq!(
            f.absolute("/work_items/w/attachments/ab"),
            "http://fs:8080/work_items/w/attachments/ab"
        );
        assert_eq!(f.absolute("https://fs.example/x"), "https://fs.example/x");
        assert_eq!(f.absolute("//cdn.example/x"), "//cdn.example/x");
    }

    #[test]
    fn reads_the_attachments() {
        let a: Agent = serde_json::from_value(serde_json::json!({
            "work_item_id": "w", "title": "t", "request": "r", "state": "in_work", "pending": 0,
            "attachments": [{"label": "Spec", "size": 12, "sha256": "abc", "url": "http://fs/x"}, {"label": "Docs", "size": null, "url": "https://d"}],
            "station": {"id": "s", "name": "n"}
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
                "work_item_id": "w", "title": "t", "request": "r", "state": state, "pending": 0,
                "station": {"id": "s", "name": "n", "title": null, "job": null, "prompt": null}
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
