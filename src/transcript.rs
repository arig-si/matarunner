//! The session's transcript: ordered `SessionUpdate`s as JSON lines in a file under
//! `MATARUNNER_HOME`, sent to Matara at the end of each turn. Consecutive text chunks of
//! the same message or thought are joined before applying the line and string limits.
//!
//! A line is `{"at", "turn", "session", "kind", ...}`: `kind` is `prompt` (the blocks the
//! runner sent, under `prompt`), `update` (the `SessionUpdate` as ACP serialises it, under
//! `update`) or `turn_end` (`stop_reason` and the turn's tokens). `turn` goes on from the
//! last line of the file when a runner is started again. A string of a tool call's
//! `content`, `rawInput` or `rawOutput` is cut at [`TOOL_STRING_MAX`] bytes, and any other
//! string at [`STRING_MAX`], each with a marker saying how much was cut; a line still over
//! [`LINE_MAX`] keeps only its kind and size.
//!
//! Nothing here fails or holds up a turn: the turn only appends to memory, a task of its own
//! writes the file and another sends it, and a write or an upload that fails is logged. The
//! bytes not sent yet go with the next upload. The file, an id of it (`<file>.id`) and how
//! much of it Matara has (`<file>.uploaded`) stay on disk, so a runner started again
//! on the same disk sends what the last one did not, and a part sent twice is kept once.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Map, Value, json};
use tokio::{
    sync::{Mutex, mpsc, watch},
    task::{JoinHandle, spawn_blocking},
};

use crate::matara::{Matara, ReportError};

/// A tool call's output (or input) string is cut past this many bytes.
pub const TOOL_STRING_MAX: usize = 32 * 1024;
/// Any other string is cut past this many bytes.
pub const STRING_MAX: usize = 128 * 1024;
/// A line longer than this after the cuts keeps only its kind and size.
pub const LINE_MAX: usize = 256 * 1024;
/// Raw UTF-8 bytes per Matara upload.
pub const PART_MAX: usize = 1024 * 1024;
/// How long the runner waits for the last upload before it exits.
const FINISH_WITHIN: Duration = Duration::from_secs(5);

pub struct Transcript {
    path: PathBuf,
    /// Lines of the turn, not handed to the writer yet.
    pending: Vec<u8>,
    pending_text: Option<PendingText>,
    /// The writer of the file; `None` when there is no file to write.
    writer: Option<mpsc::UnboundedSender<Vec<u8>>>,
    /// Bytes written to the file, as the writer has done so (`u64::MAX` once it failed).
    flushed: watch::Receiver<u64>,
    /// Bytes in the file and in `pending`.
    written: u64,
    session: String,
    turn: u64,
    /// The attempt the runner runs for; 0 when it does not know.
    pub attempt: u64,
    last_turn: u64,
    sender: Arc<Mutex<Sender>>,
    sending: Option<JoinHandle<()>>,
    finish_within: Duration,
}

struct PendingText {
    at: String,
    update: Value,
    prefix: String,
    total: usize,
}

impl PendingText {
    fn append(&mut self, text: &str) {
        // Once a character is cut, later chunks cannot become part of the prefix.
        if self.total == self.prefix.len() {
            let available = (STRING_MAX - self.prefix.len()).min(text.len());
            self.prefix
                .push_str(&text[..text.floor_char_boundary(available)]);
        }
        self.total = self.total.saturating_add(text.len());
    }

    fn matches(&self, update: &Value) -> bool {
        self.update["sessionUpdate"] == update["sessionUpdate"]
            && self.update.get("messageId") == update.get("messageId")
    }

    fn line(mut self, turn: u64, session: &str) -> String {
        // Limit the rest of the update before inserting the already limited text.
        limit_strings(&mut self.update);
        mark_cut(&mut self.prefix, self.total);
        self.update["content"]["text"] = Value::String(self.prefix);
        encode_line(&self.at, turn, session, "update", "update", self.update)
    }
}

fn chunk_text(update: &Value) -> Option<&str> {
    let content = &update["content"];
    if matches!(
        update["sessionUpdate"].as_str(),
        Some("agent_message_chunk" | "agent_thought_chunk")
    ) && content["type"] == "text"
    {
        content["text"].as_str()
    } else {
        None
    }
}

struct Sender {
    matara: Matara,
    path: PathBuf,
    file_id: String,
    /// Bytes of the file Matara has.
    sent: u64,
    unauthorized: bool,
    /// The exact unacknowledged part, beginning at `sent`.
    retry: Option<PendingPart>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PendingPart {
    size: u64,
    turn: u64,
    attempt: u64,
}

impl Transcript {
    /// The transcript at `path`, kept as it is when a runner before this one left it there (cut
    /// to its last whole line). Must be called inside the Tokio runtime.
    pub fn open(path: PathBuf, matara: Matara) -> Self {
        let (file, len) = match open_file(&path) {
            Ok(r) => (Some(r.0), r.1),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot open the transcript; this session keeps none");
                (None, 0)
            }
        };
        let last_turn = if file.is_some() {
            last_turn(&path, len)
        } else {
            0
        };
        let (mut sent, retry) = read_sent(&path);
        let file_id = if len == 0 {
            // a file of its own: what was noted of an earlier one does not apply
            sent = 0;
            let id = new_file_id();
            let _ = std::fs::remove_file(sent_path(&path));
            note_id(&path, &id);
            id
        } else {
            read_id(&path).unwrap_or_else(|| {
                let id = new_file_id();
                note_id(&path, &id);
                id
            })
        };
        let sent = sent.min(len);
        let (flushed_tx, flushed) = watch::channel(len);
        let writer = file.map(|f| {
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(write_all(f, rx, flushed_tx));
            tx
        });
        Transcript {
            sender: Arc::new(Mutex::new(Sender {
                matara,
                path: path.clone(),
                file_id,
                sent,
                unauthorized: false,
                retry: retry.filter(|part| part.size <= len - sent),
            })),
            path,
            pending: Vec::new(),
            pending_text: None,
            writer,
            flushed,
            written: len,
            session: String::new(),
            turn: 0,
            attempt: 0,
            last_turn,
            sending: None,
            finish_within: FINISH_WITHIN,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The turn of the last line the file had when it was opened: the next turn is one more.
    pub fn last_turn(&self) -> u64 {
        self.last_turn
    }

    pub fn set_session(&mut self, id: &str) {
        if self.session != id {
            self.flush_text();
            id.clone_into(&mut self.session);
        }
    }

    pub fn turn(&self) -> u64 {
        self.turn
    }

    pub fn set_turn(&mut self, turn: u64) {
        if self.turn != turn {
            self.flush_text();
            self.turn = turn;
        }
    }

    pub fn prompt(&mut self, blocks: &impl serde::Serialize) {
        let v = serde_json::to_value(blocks).unwrap_or(Value::Null);
        self.line("prompt", "prompt", v);
    }

    pub fn update(&mut self, update: &impl serde::Serialize) {
        if self.writer.is_none() {
            return;
        }
        let at = now_rfc3339();
        let mut update = serde_json::to_value(update).unwrap_or(Value::Null);
        let Some(text) = chunk_text(&update) else {
            self.flush_text();
            self.append_line(shape(
                &at,
                self.turn,
                &self.session,
                "update",
                "update",
                update,
            ));
            return;
        };
        if let Some(pending) = &mut self.pending_text
            && pending.matches(&update)
        {
            pending.append(text);
            return;
        }
        self.flush_text();
        let text = update["content"]["text"].take();
        let mut pending = PendingText {
            at,
            update,
            prefix: String::new(),
            total: 0,
        };
        pending.append(text.as_str().unwrap());
        self.pending_text = Some(pending);
    }

    pub fn turn_end(&mut self, end: Value) {
        self.line("turn_end", "end", end);
    }

    /// What the runner decided after a failed turn: to send it again, and when, or to give up.
    pub fn retry(&mut self, decision: Value) {
        self.line("retry", "retry", decision);
    }

    fn line(&mut self, kind: &str, field: &str, value: Value) {
        if self.writer.is_none() {
            return;
        }
        self.flush_text();
        self.append_line(shape(
            &now_rfc3339(),
            self.turn,
            &self.session,
            kind,
            field,
            value,
        ));
    }

    fn flush_text(&mut self) {
        if let Some(pending) = self.pending_text.take() {
            self.append_line(pending.line(self.turn, &self.session));
        }
    }

    fn append_line(&mut self, line: String) {
        self.written += line.len() as u64;
        self.pending.extend_from_slice(line.as_bytes());
    }

    /// Hands the turn's lines to the writer and sends what Matara does not have yet, in
    /// the background: the turn goes on at once. Uploads run one at a time, in order.
    pub fn send(&mut self) {
        self.flush_text();
        let data = std::mem::take(&mut self.pending);
        if !data.is_empty()
            && let Some(w) = &self.writer
            && w.send(data).is_err()
        {
            tracing::warn!("the transcript writer has stopped");
        }
        let (end, turn, attempt, sender) =
            (self.written, self.turn, self.attempt, self.sender.clone());
        let mut flushed = self.flushed.clone();
        let previous = self.sending.take();
        self.sending = Some(tokio::spawn(async move {
            if let Some(p) = previous {
                let _ = p.await;
            }
            // the lines are in the file before they are read from it
            let _ = flushed.wait_for(|w| *w >= end).await;
            sender.lock().await.send_up_to(end, turn, attempt).await;
        }));
    }

    /// Sends the rest and waits for it, for a few seconds at most: the runner is about to exit.
    pub async fn finish(&mut self) {
        self.send();
        if let Some(h) = &mut self.sending
            && tokio::time::timeout(self.finish_within, h).await.is_err()
        {
            tracing::warn!(
                within_seconds = self.finish_within.as_secs_f32(),
                "the last part of the transcript was not sent in time"
            );
        }
        self.sending = None;
    }
}

/// The file at `path`, opened to append, cut to its last whole line, and its length.
fn open_file(path: &Path) -> std::io::Result<(std::fs::File, u64)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?;
    let len = f.metadata()?.len();
    let whole = whole_lines(&f, len)?;
    if whole < len {
        tracing::warn!(
            path = %path.display(),
            cut_bytes = len - whole,
            "the transcript ended in half a line; cutting it"
        );
        f.set_len(whole)?;
    }
    Ok((f, whole))
}

/// The length of `f` up to and including its last newline.
fn whole_lines(f: &std::fs::File, len: u64) -> std::io::Result<u64> {
    let mut f = f;
    let mut end = len;
    let mut buf = vec![0u8; 64 * 1024];
    while end > 0 {
        let start = end.saturating_sub(buf.len() as u64);
        let n = (end - start) as usize;
        f.seek(SeekFrom::Start(start))?;
        f.read_exact(&mut buf[..n])?;
        if let Some(i) = buf[..n].iter().rposition(|b| *b == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

/// The `turn` of the last line of the file, 0 when it has none.
fn last_turn(path: &Path, len: u64) -> u64 {
    let read = || -> std::io::Result<u64> {
        let mut f = std::fs::File::open(path)?;
        let from = len.saturating_sub(2 * LINE_MAX as u64);
        f.seek(SeekFrom::Start(from))?;
        let mut buf = Vec::new();
        f.take(len - from).read_to_end(&mut buf)?;
        let body = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let line = body.rsplit(|b| *b == b'\n').next().unwrap_or(body);
        Ok(serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|v| v["turn"].as_u64())
            .unwrap_or(0))
    };
    read().unwrap_or(0)
}

/// Appends what comes on `rx` to `file`, off the async runtime, in order.
async fn write_all(
    file: std::fs::File,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    flushed: watch::Sender<u64>,
) {
    let mut file = Some(file);
    while let Some(data) = rx.recv().await {
        let Some(mut f) = file.take() else { continue };
        let len = data.len() as u64;
        let r =
            spawn_blocking(move || f.write_all(&data).and_then(|()| f.flush()).map(|()| f)).await;
        match r {
            Ok(Ok(f)) => {
                file = Some(f);
                flushed.send_modify(|w| *w = w.saturating_add(len));
            }
            other => {
                let why = match other {
                    Ok(Err(e)) => e.to_string(),
                    Err(e) => e.to_string(),
                    Ok(Ok(_)) => String::new(),
                };
                tracing::warn!(error = %why, "cannot write the transcript; this session keeps no more of it");
                flushed.send_replace(u64::MAX);
            }
        }
    }
}

impl Sender {
    async fn send_up_to(&mut self, end: u64, turn: u64, attempt: u64) {
        while !self.unauthorized && self.sent < end {
            // a part that was not answered goes again as it was
            let to = self.retry.map_or(end, |part| self.sent + part.size);
            let (path, from) = (self.path.clone(), self.sent);
            let part = match spawn_blocking(move || read_part(&path, from, to)).await {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => {
                    tracing::warn!(error = %e, "cannot read the transcript to send it");
                    return;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot read the transcript to send it");
                    return;
                }
            };
            if part.is_empty() {
                return;
            }
            let n = part.len() as u64;
            let send = self.retry.unwrap_or(PendingPart {
                size: n,
                turn,
                attempt,
            });
            if self.retry.is_none() {
                self.retry = Some(send);
                self.note().await;
            }
            match self
                .matara
                .transcript(send.turn, send.attempt, &self.file_id, self.sent, part)
                .await
            {
                Ok(()) => {
                    tracing::debug!(turn = send.turn, bytes = n, "sent a part of the transcript")
                }
                Err(ReportError::Refused(e)) => {
                    tracing::warn!(turn = send.turn, bytes = n, error = %e, "Matara will not keep this part of the transcript; going on without it");
                }
                Err(ReportError::Unauthorized(e)) => {
                    tracing::warn!(error = %e, "Matara refused the runner credential for transcripts");
                    self.unauthorized = true;
                    return;
                }
                Err(ReportError::Retry(e)) => {
                    tracing::warn!(turn = send.turn, bytes = n, error = %e, "could not send the transcript; trying again at the next upload");
                    return;
                }
            }
            self.sent += n;
            self.retry = None;
            self.note().await;
        }
    }

    /// Notes on disk how much Matara has (and the part to send again), by a rename so
    /// that a crash leaves the old note or the new one.
    async fn note(&self) {
        let (path, text) = (
            sent_path(&self.path),
            match self.retry {
                Some(part) => format!("{} {} {} {}", self.sent, part.size, part.turn, part.attempt),
                None => self.sent.to_string(),
            },
        );
        let r = spawn_blocking(move || write_atomic(&path, &text)).await;
        if let Ok(Err(e)) | Err(e) = r.map_err(std::io::Error::other) {
            tracing::warn!(error = %e, "cannot note how much of the transcript was sent");
        }
    }
}

fn sent_path(path: &Path) -> PathBuf {
    sibling(path, ".uploaded")
}

fn id_path(path: &Path) -> PathBuf {
    sibling(path, ".id")
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// `text` as the whole content of `path`, through a temporary file renamed over it.
pub(crate) fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = sibling(path, ".tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// The acknowledged offset and metadata of any outstanding upload.
fn read_sent(path: &Path) -> (u64, Option<PendingPart>) {
    let text = std::fs::read_to_string(sent_path(path)).unwrap_or_default();
    let mut it = text.split_whitespace().map(|t| t.parse::<u64>().ok());
    let sent = it.next().flatten().unwrap_or(0);
    let retry = it
        .next()
        .flatten()
        .filter(|size| *size > 0)
        .map(|size| PendingPart {
            size,
            turn: it.next().flatten().unwrap_or(0),
            attempt: it.next().flatten().unwrap_or(0),
        });
    (sent, retry)
}

fn read_id(path: &Path) -> Option<String> {
    let id = std::fs::read_to_string(id_path(path)).ok()?;
    let id = id.trim();
    (id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
        .then(|| id.to_owned())
}

fn note_id(path: &Path, id: &str) {
    if let Err(e) = write_atomic(&id_path(path), id) {
        tracing::warn!(error = %e, "cannot note the id of the transcript file");
    }
}

/// A random version 4 UUID, from the random seeds of the standard library's hasher.
fn new_file_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut bytes = [0u8; 16];
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_usize(i);
        h.write_u32(std::process::id());
        chunk.copy_from_slice(&h.finish().to_le_bytes());
    }
    bytes[6] = bytes[6] & 0x0f | 0x40;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Read at most one part, ending at a complete JSONL line.
fn read_part(path: &Path, from: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(from))?;
    let want = end.saturating_sub(from).min(PART_MAX as u64);
    let mut buf = Vec::with_capacity(want as usize);
    f.take(want).read_to_end(&mut buf)?;
    let complete = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    if complete == 0 && buf.len() == PART_MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "transcript line exceeds the part limit",
        ));
    }
    buf.truncate(complete);
    Ok(buf)
}

/// One line of the transcript, with its strings cut to size.
fn shape(at: &str, turn: u64, session: &str, kind: &str, field: &str, mut value: Value) -> String {
    limit_strings(&mut value);
    encode_line(at, turn, session, kind, field, value)
}

fn limit_strings(value: &mut Value) {
    let tool = matches!(
        value.get("sessionUpdate").and_then(Value::as_str),
        Some("tool_call" | "tool_call_update")
    );
    if let Value::Object(m) = value {
        for (k, v) in m.iter_mut() {
            let max = if tool && matches!(k.as_str(), "content" | "rawInput" | "rawOutput") {
                TOOL_STRING_MAX
            } else {
                STRING_MAX
            };
            cut_strings(v, max);
        }
    } else {
        cut_strings(value, STRING_MAX);
    }
}

fn encode_line(
    at: &str,
    turn: u64,
    session: &str,
    kind: &str,
    field: &str,
    value: Value,
) -> String {
    let mut line = Map::new();
    line.insert("at".into(), json!(at));
    line.insert("turn".into(), json!(turn));
    line.insert("session".into(), json!(session));
    line.insert("kind".into(), json!(kind));
    line.insert(field.into(), value);
    let mut line = Value::Object(line);
    let mut s = line.to_string();
    if s.len() > LINE_MAX {
        let update = line
            .get(field)
            .and_then(|v| v.get("sessionUpdate"))
            .cloned()
            .unwrap_or(Value::Null);
        line[field] = json!({"sessionUpdate": update, "cut": format!("[matarunner cut this {kind} of {} bytes]", s.len())});
        s = line.to_string();
    }
    s.push('\n');
    s
}

fn cut_strings(v: &mut Value, max: usize) {
    match v {
        Value::String(s) => cut(s, max),
        Value::Array(a) => a.iter_mut().for_each(|x| cut_strings(x, max)),
        Value::Object(m) => m.values_mut().for_each(|x| cut_strings(x, max)),
        _ => {}
    }
}

/// `s` cut to at most `max` bytes at a character boundary, with a marker of what was cut.
pub fn cut(s: &mut String, max: usize) {
    let total = s.len();
    s.truncate(s.floor_char_boundary(max));
    mark_cut(s, total);
}

fn mark_cut(s: &mut String, total: usize) {
    if s.len() < total {
        s.push_str(&format!(
            "…[matarunner cut {} of {total} bytes]",
            total - s.len()
        ));
    }
}

fn now_rfc3339() -> String {
    rfc3339_of(SystemTime::now())
}

pub fn rfc3339_of(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    rfc3339(d.as_secs(), d.subsec_millis())
}

/// UTC seconds since the epoch as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
fn rfc3339(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_utc_times() {
        assert_eq!(rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(951_782_400, 5), "2000-02-29T00:00:00.005Z");
        assert_eq!(rfc3339(1_795_651_199, 999), "2026-11-25T23:59:59.999Z");
    }

    #[test]
    fn cuts_at_a_character_boundary_and_says_how_much() {
        let mut s = "é".repeat(10);
        cut(&mut s, 5);
        assert_eq!(s, "éé…[matarunner cut 16 of 20 bytes]");
        let mut short = "ok".to_owned();
        cut(&mut short, 5);
        assert_eq!(short, "ok");
    }

    #[test]
    fn cuts_a_tool_output_harder_than_other_text() {
        let big = "x".repeat(TOOL_STRING_MAX + 10);
        let tool = json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": big.clone(),
            "rawOutput": {"stdout": big.clone()}, "content": [{"type": "content", "content": {"type": "text", "text": big.clone()}}]});
        let line: Value =
            serde_json::from_str(&shape("t", 2, "s", "update", "update", tool)).unwrap();
        let u = &line["update"];
        assert!(
            u["rawOutput"]["stdout"]
                .as_str()
                .unwrap()
                .ends_with(&format!("…[matarunner cut 10 of {} bytes]", big.len()))
        );
        assert!(
            u["content"][0]["content"]["text"]
                .as_str()
                .unwrap()
                .contains("matarunner cut 10")
        );
        assert_eq!(u["title"], json!(big), "a title is not tool output");
        assert_eq!(
            (&line["turn"], &line["session"], &line["kind"]),
            (&json!(2), &json!("s"), &json!("update"))
        );
    }

    #[test]
    fn a_line_still_too_long_keeps_only_its_kind() {
        let many: Vec<String> = (0..20).map(|_| "y".repeat(TOOL_STRING_MAX)).collect();
        let tool = json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "rawInput": many});
        let s = shape("t", 1, "s", "update", "update", tool);
        assert!(s.len() < 1024, "{s}");
        let line: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(line["update"]["sessionUpdate"], "tool_call");
        assert!(
            line["update"]["cut"]
                .as_str()
                .unwrap()
                .starts_with("[matarunner cut this update of ")
        );
    }

    #[test]
    fn parts_end_at_a_line_end() {
        let dir = std::env::temp_dir().join(format!("transcript-parts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let line = format!("{}\n", "a".repeat(PART_MAX / 3));
        std::fs::write(&path, line.repeat(4)).unwrap();
        let end = (line.len() * 4) as u64;
        let first = read_part(&path, 0, end).unwrap();
        assert_eq!(first.len(), line.len() * 2);
        let second = read_part(&path, first.len() as u64, end).unwrap();
        assert_eq!(second.len(), line.len() * 2);
        assert!(read_part(&path, end, end).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        sync::Mutex as StdMutex,
    };

    struct Seen {
        report: Value,
        body: Vec<u8>,
    }

    struct Server {
        url: String,
        seen: Arc<StdMutex<Vec<Seen>>>,
    }

    /// A Matara stub that answers the uploads with `answers` in turn, then 200, or never.
    fn serve(answers: &[u16], hang: bool) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(StdMutex::new(Vec::new()));
        let answers = Arc::new(StdMutex::new(
            answers.iter().copied().rev().collect::<Vec<_>>(),
        ));
        let log = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, answers) = (log.clone(), answers.clone());
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    let mut length = 0usize;
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        if h.trim().is_empty() {
                            break;
                        }
                        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0u8; length];
                    reader.read_exact(&mut body).unwrap();
                    assert_eq!(
                        request.split_whitespace().nth(1),
                        Some("/rest/v1/items/item/transcript")
                    );
                    let report: Value = serde_json::from_slice(&body).unwrap();
                    let body = report["jsonl"].as_str().unwrap().as_bytes().to_vec();
                    log.lock().unwrap().push(Seen { report, body });
                    if hang {
                        std::thread::sleep(Duration::from_secs(60));
                    }
                    let status = answers.lock().unwrap().pop().unwrap_or(200);
                    let mut out = stream;
                    let body = r#"{"data":{}}"#;
                    let _ = write!(
                        out,
                        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        Server { url, seen }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("transcript-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn open(path: &Path, s: &Server) -> Transcript {
        Transcript::open(
            path.to_owned(),
            Matara::new(
                crate::matara::client(&crate::config::Secret("test".into())).unwrap(),
                &s.url,
                "item",
                0,
            )
            .unwrap(),
        )
    }

    fn chunk(kind: &str, id: Option<&str>, text: &str) -> Value {
        let mut update = json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
        if let Some(id) = id {
            update["messageId"] = json!(id);
        }
        update
    }

    const MESSAGE: &str = "agent_message_chunk";
    const THOUGHT: &str = "agent_thought_chunk";

    async fn record(write: impl FnOnce(&mut Transcript)) -> Vec<Value> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let server = serve(&[], false);
        let mut t = open(&path, &server);
        t.set_session("session");
        t.set_turn(1);
        write(&mut t);
        t.finish().await;
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn merges_consecutive_message_text_with_its_id_before_turn_end() {
        let lines = record(|t| {
            t.update(&chunk(MESSAGE, Some("m1"), "hello "));
            t.update(&chunk(MESSAGE, Some("m1"), "world"));
            t.turn_end(json!({"stop_reason": "end_turn"}));
        })
        .await;
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["kind"], "update");
        assert_eq!(
            lines[0]["update"],
            chunk(MESSAGE, Some("m1"), "hello world")
        );
        assert_eq!(lines[1]["kind"], "turn_end");
    }

    #[tokio::test]
    async fn a_tool_interrupts_text_and_keeps_the_original_order() {
        let tool = json!({"sessionUpdate": "tool_call", "toolCallId": "tool", "title": "Read"});
        let lines = record(|t| {
            t.update(&chunk(MESSAGE, None, "before "));
            t.update(&chunk(MESSAGE, None, "tool"));
            t.update(&tool);
            t.update(&chunk(MESSAGE, None, "after "));
            t.update(&chunk(MESSAGE, None, "tool"));
        })
        .await;
        let updates: Vec<_> = lines.iter().map(|line| &line["update"]).collect();
        assert_eq!(
            updates,
            [
                &chunk(MESSAGE, None, "before tool"),
                &tool,
                &chunk(MESSAGE, None, "after tool")
            ]
        );
    }

    #[tokio::test]
    async fn merges_thoughts_but_never_across_ids_types_or_non_text() {
        let image = json!({"sessionUpdate": MESSAGE, "messageId": "m2", "content": {"type": "image", "data": "YQ==", "mimeType": "image/png"}});
        let lines = record(|t| {
            t.update(&chunk(THOUGHT, Some("m1"), "let me "));
            t.update(&chunk(THOUGHT, Some("m1"), "think"));
            t.update(&chunk(MESSAGE, Some("m1"), "first"));
            t.update(&chunk(MESSAGE, Some("m2"), "second"));
            t.update(&image);
            t.update(&chunk(MESSAGE, Some("m2"), "third"));
        })
        .await;
        let updates: Vec<_> = lines.iter().map(|line| &line["update"]).collect();
        assert_eq!(
            updates,
            [
                &chunk(THOUGHT, Some("m1"), "let me think"),
                &chunk(MESSAGE, Some("m1"), "first"),
                &chunk(MESSAGE, Some("m2"), "second"),
                &image,
                &chunk(MESSAGE, Some("m2"), "third")
            ]
        );
    }

    #[tokio::test]
    async fn turn_and_session_changes_flush_text_under_its_original_envelope() {
        let lines = record(|t| {
            t.update(&chunk(MESSAGE, None, "first"));
            t.set_turn(2);
            t.update(&chunk(MESSAGE, None, "second"));
            t.set_session("other");
            t.update(&chunk(MESSAGE, None, "third"));
        })
        .await;
        let records: Vec<_> = lines
            .iter()
            .map(|line| {
                (
                    &line["session"],
                    &line["turn"],
                    &line["update"]["content"]["text"],
                )
            })
            .collect();
        assert_eq!(
            records,
            [
                (&json!("session"), &json!(1), &json!("first")),
                (&json!("session"), &json!(2), &json!("second")),
                (&json!("other"), &json!(2), &json!("third"))
            ]
        );
    }

    #[tokio::test]
    async fn limits_apply_to_the_accumulated_message_including_json_escaping() {
        let prefix = "x".repeat(STRING_MAX - 1);
        let escapes = "\0".repeat(STRING_MAX / 4);
        let lines = record(|t| {
            t.update(&chunk(MESSAGE, Some("small"), &prefix));
            t.update(&chunk(MESSAGE, Some("small"), "é!"));
            t.update(&chunk(MESSAGE, Some("small"), "a"));
            t.update(&chunk(MESSAGE, Some("escaped"), &escapes));
            t.update(&chunk(MESSAGE, Some("escaped"), &escapes));
        })
        .await;
        assert_eq!(lines.len(), 2);
        assert_eq!(
            lines[0]["update"]["content"]["text"],
            format!("{prefix}…[matarunner cut 4 of {} bytes]", STRING_MAX + 3)
        );
        assert_eq!(lines[1]["update"]["sessionUpdate"], MESSAGE);
        assert!(
            lines[1]["update"]["cut"]
                .as_str()
                .unwrap()
                .starts_with("[matarunner cut this update of ")
        );
    }

    fn query(s: &Server, i: usize) -> (String, u64) {
        let seen = s.seen.lock().unwrap();
        (
            seen[i].report["file"].as_str().unwrap().to_owned(),
            seen[i].report["from"].as_u64().unwrap(),
        )
    }

    fn turn_of(t: &mut Transcript, turn: u64, text: &str) -> u64 {
        t.set_turn(turn);
        t.update(&json!({"sessionUpdate": "agent_message_chunk", "text": text}));
        t.turn_end(json!({"stop_reason": "end_turn"}));
        t.send();
        t.written
    }

    #[tokio::test]
    async fn a_restarted_runner_sends_the_rest_and_a_part_that_was_not_answered_as_it_was() {
        let d = dir("restart");
        let path = d.join("i.jsonl");
        let first = serve(&[200, 500, 500], false);
        let mut t = open(&path, &first);
        let n1 = turn_of(&mut t, 1, "one");
        t.finish().await;
        let n2 = turn_of(&mut t, 2, "two");
        t.finish().await;
        assert_eq!(
            first.seen.lock().unwrap().len(),
            3,
            "the second was not answered, twice"
        );
        let (file, from) = query(&first, 0);
        assert_eq!(from, 0);
        assert_eq!(query(&first, 1), (file.clone(), n1));
        assert_eq!(query(&first, 2), (file.clone(), n1));
        assert_eq!(
            std::fs::read_to_string(sent_path(&path)).unwrap(),
            format!("{n1} {} 2 0", n2 - n1)
        );
        drop(t);

        // another runner on the same disk: the turn goes on, the part goes again as it was, then the rest
        let second = serve(&[], false);
        let mut t = open(&path, &second);
        assert_eq!(t.last_turn(), 2);
        let n3 = turn_of(&mut t, 3, "three");
        t.finish().await;
        let seen = second.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        drop(seen);
        assert_eq!(query(&second, 0), (file.clone(), n1));
        assert_eq!(query(&second, 1), (file, n2));
        let whole = std::fs::read(&path).unwrap();
        let seen = second.seen.lock().unwrap();
        assert_eq!(seen[0].report, first.seen.lock().unwrap()[1].report);
        assert_eq!(seen[0].body, whole[n1 as usize..n2 as usize]);
        assert_eq!(seen[1].body, whole[n2 as usize..n3 as usize]);
        assert_eq!(
            std::fs::read_to_string(sent_path(&path)).unwrap(),
            n3.to_string()
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn a_part_in_flight_when_the_runner_stopped_goes_again_as_it_was() {
        let d = dir("inflight");
        let path = d.join("i.jsonl");
        let first = serve(&[], true);
        let mut t = open(&path, &first);
        t.finish_within = Duration::from_millis(300);
        let n1 = turn_of(&mut t, 1, "one");
        t.finish().await;
        // the upload was posted and never answered; the runner is gone
        assert_eq!(first.seen.lock().unwrap().len(), 1);
        assert_eq!(
            std::fs::read_to_string(sent_path(&path)).unwrap(),
            format!("0 {n1} 1 0")
        );
        drop(t);
        // lines were appended meanwhile (by a runner that died before noting more)
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(b"{\"turn\":2}\n").unwrap();
        let second = serve(&[], false);
        let mut t = open(&path, &second);
        let n2 = std::fs::metadata(&path).unwrap().len();
        t.finish().await;
        let (file1, _) = query(&first, 0);
        assert_eq!(query(&second, 0), (file1.clone(), 0));
        assert_eq!(query(&second, 1), (file1, n1));
        let whole = std::fs::read(&path).unwrap();
        let seen = second.seen.lock().unwrap();
        assert_eq!(seen[0].body, whole[..n1 as usize], "the part as it was");
        assert_eq!(seen[1].body, whole[n1 as usize..n2 as usize]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn a_hanging_upload_holds_up_neither_the_turn_nor_the_exit() {
        let d = dir("hang");
        let path = d.join("i.jsonl");
        let server = serve(&[], true);
        let mut t = open(&path, &server);
        t.finish_within = Duration::from_millis(400);
        let started = std::time::Instant::now();
        for turn in 1..=3 {
            turn_of(&mut t, turn, "x");
        }
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
        let exiting = std::time::Instant::now();
        t.finish().await;
        assert!(
            exiting.elapsed() < Duration::from_secs(2),
            "{:?}",
            exiting.elapsed()
        );
        let kept = std::fs::read_to_string(&path).unwrap();
        assert_eq!(kept.lines().count(), 6, "the file is written all the same");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn a_part_refused_for_good_is_skipped_and_the_rest_goes_on() {
        let d = dir("skip");
        let path = d.join("i.jsonl");
        let server = serve(&[422, 200, 200], false);
        let mut t = open(&path, &server);
        t.set_turn(1);
        for _ in 0..16 {
            t.update(&json!({"sessionUpdate": "x", "text": "y".repeat(200 * 1024)}));
        }
        t.send();
        t.finish().await;
        assert_eq!(server.seen.lock().unwrap().len(), 3);
        let total = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            std::fs::read_to_string(sent_path(&path)).unwrap(),
            total.to_string()
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[tokio::test]
    async fn opening_cuts_half_a_line_and_goes_on_from_the_last_turn() {
        let d = dir("open");
        let path = d.join("i.jsonl");
        std::fs::write(&path, "{\"turn\":4}\n{\"turn\":5,\"kind\":\"upd").unwrap();
        let server = serve(&[], false);
        let t = open(&path, &server);
        assert_eq!(t.last_turn(), 4);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"turn\":4}\n");
        assert_eq!(t.written, 11);
        assert!(read_id(&path).is_some(), "the file has an id");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
