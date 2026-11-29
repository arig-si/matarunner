//! The session's transcript: every `SessionUpdate` of the session, in order, as JSON lines
//! in a file under `MATARUNNER_HOME`, sent to floor-services at the end of each turn.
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
//! much of it floor-services has (`<file>.uploaded`) stay on disk, so a runner started again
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

use crate::floor::{FloorServices, TranscriptError};

/// A tool call's output (or input) string is cut past this many bytes.
pub const TOOL_STRING_MAX: usize = 32 * 1024;
/// Any other string is cut past this many bytes.
pub const STRING_MAX: usize = 128 * 1024;
/// A line longer than this after the cuts keeps only its kind and size.
pub const LINE_MAX: usize = 256 * 1024;
/// At most this many bytes go in one upload; a turn's lines are split at line ends.
pub const PART_MAX: usize = 512 * 1024;
/// A part is also cut so that, JSON-escaped, it is at most this many bytes (floor-services
/// takes 900,000).
pub const ESCAPED_MAX: usize = 800_000;
/// How long the runner waits for the last upload before it exits.
const FINISH_WITHIN: Duration = Duration::from_secs(5);

pub struct Transcript {
    path: PathBuf,
    /// Lines of the turn, not handed to the writer yet.
    pending: Vec<u8>,
    /// The writer of the file; `None` when there is no file to write.
    writer: Option<mpsc::UnboundedSender<Vec<u8>>>,
    /// Bytes written to the file, as the writer has done so (`u64::MAX` once it failed).
    flushed: watch::Receiver<u64>,
    /// Bytes in the file and in `pending`.
    written: u64,
    session: String,
    pub turn: u64,
    /// The attempt the runner runs for; 0 when it does not know.
    pub attempt: u64,
    last_turn: u64,
    sender: Arc<Mutex<Sender>>,
    sending: Option<JoinHandle<()>>,
    finish_within: Duration,
}

struct Sender {
    floor: FloorServices,
    path: PathBuf,
    file_id: String,
    /// Bytes of the file floor-services has.
    sent: u64,
    /// The length of a part that was not answered: it is sent again as it was, so that
    /// floor-services keeps once what it may have kept already.
    retry: Option<u64>,
}

impl Transcript {
    /// The transcript at `path`, kept as it is when a runner before this one left it there (cut
    /// to its last whole line). Must be called inside the Tokio runtime.
    pub fn open(path: PathBuf, floor: FloorServices) -> Self {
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
                floor,
                path: path.clone(),
                file_id,
                sent,
                retry: retry.filter(|_| sent < len),
            })),
            path,
            pending: Vec::new(),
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
        id.clone_into(&mut self.session);
    }

    pub fn prompt(&mut self, blocks: &impl serde::Serialize) {
        let v = serde_json::to_value(blocks).unwrap_or(Value::Null);
        self.line("prompt", "prompt", v);
    }

    pub fn update(&mut self, update: &impl serde::Serialize) {
        let v = serde_json::to_value(update).unwrap_or(Value::Null);
        self.line("update", "update", v);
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
        let line = shape(&now_rfc3339(), self.turn, &self.session, kind, field, value);
        self.written += line.len() as u64;
        self.pending.extend_from_slice(line.as_bytes());
    }

    /// Hands the turn's lines to the writer and sends what floor-services does not have yet, in
    /// the background: the turn goes on at once. Uploads run one at a time, in order.
    pub fn send(&mut self) {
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
        if let Some(h) = self.sending.take()
            && tokio::time::timeout(self.finish_within, h).await.is_err()
        {
            tracing::warn!(
                within_seconds = self.finish_within.as_secs_f32(),
                "the last part of the transcript was not sent in time"
            );
        }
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
        while self.sent < end {
            // a part that was not answered goes again as it was
            let to = self.retry.map_or(end, |n| end.min(self.sent + n));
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
            // noted before the upload: whatever happens to it, a runner started again sends this
            // very part again, so that a part kept already is not mistaken for a longer one
            if self.retry != Some(n) {
                self.retry = Some(n);
                self.note().await;
            }
            let sent = self
                .floor
                .transcript(turn, attempt, &self.file_id, self.sent, part)
                .await;
            match sent {
                Ok(()) => {
                    tracing::debug!(turn, bytes = n, "sent a part of the transcript");
                    self.sent += n;
                    self.retry = None;
                    self.note().await;
                }
                Err(TranscriptError::Skip(e)) => {
                    tracing::warn!(turn, bytes = n, error = %e, "floor-services will not keep this part of the transcript; going on without it");
                    self.sent += n;
                    self.retry = None;
                    self.note().await;
                }
                Err(TranscriptError::Retry(e)) => {
                    tracing::warn!(turn, bytes = n, error = %e, "could not send the transcript; trying again after the next turn");
                    return;
                }
            }
        }
    }

    /// Notes on disk how much floor-services has (and the part to send again), by a rename so
    /// that a crash leaves the old note or the new one.
    async fn note(&self) {
        let (path, text) = (
            sent_path(&self.path),
            match self.retry {
                Some(n) => format!("{} {n}", self.sent),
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
fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let tmp = sibling(path, ".tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

/// What the note says: the bytes floor-services has, and the length of the part to send again.
fn read_sent(path: &Path) -> (u64, Option<u64>) {
    let text = std::fs::read_to_string(sent_path(path)).unwrap_or_default();
    let mut it = text.split_whitespace().map(|t| t.parse::<u64>().ok());
    (
        it.next().flatten().unwrap_or(0),
        it.next().flatten().filter(|n| *n > 0),
    )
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

/// The bytes of `path` from `from`, up to `end`, at most [`PART_MAX`] and, JSON-escaped, at most
/// [`ESCAPED_MAX`], ending at a line end unless a single line is longer than that.
fn read_part(path: &Path, from: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(from))?;
    let want = end.saturating_sub(from).min(PART_MAX as u64);
    let mut buf = Vec::with_capacity(want as usize);
    f.take(want).read_to_end(&mut buf)?;
    if from + (buf.len() as u64) < end {
        let all = buf.len();
        cut_to_line_end(&mut buf, all);
    }
    while escaped_len(&buf) > ESCAPED_MAX {
        let before = buf.len();
        cut_to_line_end(&mut buf, before / 2);
        if buf.len() == before {
            break;
        }
    }
    Ok(buf)
}

/// `buf` cut to its last line end at or before `limit` bytes, when it has one.
fn cut_to_line_end(buf: &mut Vec<u8>, limit: usize) {
    if let Some(i) = buf[..limit.min(buf.len())]
        .iter()
        .rposition(|b| *b == b'\n')
    {
        buf.truncate(i + 1);
    }
}

/// The length of `bytes` as a JSON string, quotes included.
fn escaped_len(bytes: &[u8]) -> usize {
    2 + bytes
        .iter()
        .map(|b| match b {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum::<usize>()
}

/// One line of the transcript, with its strings cut to size.
fn shape(at: &str, turn: u64, session: &str, kind: &str, field: &str, mut value: Value) -> String {
    let tool = matches!(
        value.get("sessionUpdate").and_then(Value::as_str),
        Some("tool_call" | "tool_call_update")
    );
    if let Value::Object(m) = &mut value {
        for (k, v) in m.iter_mut() {
            let max = if tool && matches!(k.as_str(), "content" | "rawInput" | "rawOutput") {
                TOOL_STRING_MAX
            } else {
                STRING_MAX
            };
            cut_strings(v, max);
        }
    } else {
        cut_strings(&mut value, STRING_MAX);
    }
    let mut line = Map::new();
    line.insert("at".into(), json!(at));
    line.insert("turn".into(), json!(turn));
    line.insert("session".into(), json!(session));
    line.insert("kind".into(), json!(kind));
    line.insert(field.into(), value);
    let mut s = Value::Object(line.clone()).to_string();
    if s.len() > LINE_MAX {
        let update = line
            .get(field)
            .and_then(|v| v.get("sessionUpdate"))
            .cloned()
            .unwrap_or(Value::Null);
        line.insert(
            field.into(),
            json!({"sessionUpdate": update, "cut": format!("[matarunner cut this {kind} of {} bytes]", s.len())}),
        );
        s = Value::Object(line).to_string();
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
    if s.len() <= max {
        return;
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    let total = s.len();
    s.truncate(i);
    s.push_str(&format!("…[matarunner cut {} of {total} bytes]", total - i));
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
        query: String,
        body: Vec<u8>,
    }

    struct Server {
        url: String,
        seen: Arc<StdMutex<Vec<Seen>>>,
    }

    /// A floor-services that answers the uploads with `answers` in turn, then 201, or never.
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
                    let query = request
                        .split_whitespace()
                        .nth(1)
                        .and_then(|t| t.split_once('?'))
                        .map_or(String::new(), |q| q.1.to_owned());
                    log.lock().unwrap().push(Seen { query, body });
                    if hang {
                        std::thread::sleep(Duration::from_secs(60));
                    }
                    let status = answers.lock().unwrap().pop().unwrap_or(201);
                    let mut out = stream;
                    let _ = write!(
                        out,
                        "HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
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
        Transcript::open(path.to_owned(), FloorServices::new(&s.url, "item").unwrap())
    }

    fn query(s: &Server, i: usize) -> (String, u64) {
        let seen = s.seen.lock().unwrap();
        let q: std::collections::HashMap<_, _> = seen[i]
            .query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .collect();
        (q["file"].to_owned(), q["from"].parse().unwrap())
    }

    fn turn_of(t: &mut Transcript, turn: u64, text: &str) -> u64 {
        t.turn = turn;
        t.update(&json!({"sessionUpdate": "agent_message_chunk", "text": text}));
        t.turn_end(json!({"stop_reason": "end_turn"}));
        t.send();
        t.written
    }

    #[tokio::test]
    async fn a_restarted_runner_sends_the_rest_and_a_part_that_was_not_answered_as_it_was() {
        let d = dir("restart");
        let path = d.join("i.jsonl");
        let first = serve(&[201, 500, 500], false);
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
            format!("{n1} {}", n2 - n1)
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
            format!("0 {n1}")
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
        let server = serve(&[422, 201, 201], false);
        let mut t = open(&path, &server);
        t.turn = 1;
        for _ in 0..8 {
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

    #[test]
    fn a_part_is_cut_by_its_escaped_size_and_ids_are_uuids() {
        let d = dir("escaped");
        let path = d.join("t.jsonl");
        let line = format!("{}\n", "\"".repeat(100 * 1024));
        std::fs::write(&path, line.repeat(8)).unwrap();
        let end = (line.len() * 8) as u64;
        let part = read_part(&path, 0, end).unwrap();
        assert!(!part.is_empty() && part.ends_with(b"\n"));
        assert!(escaped_len(&part) <= ESCAPED_MAX, "{}", escaped_len(&part));
        assert_eq!(
            escaped_len(&part),
            serde_json::to_string(std::str::from_utf8(&part).unwrap())
                .unwrap()
                .len()
        );
        let (a, b) = (new_file_id(), new_file_id());
        assert_ne!(a, b);
        assert!(a.len() == 36 && a.as_bytes()[14] == b'4');
        std::fs::remove_dir_all(&d).unwrap();
    }
}
