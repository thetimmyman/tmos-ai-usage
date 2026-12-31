//! Streaming PilotDeck parser: line classification, session grouping, and one-to-one
//! nearest-timestamp matching between gateway calls and egress requests.

use crate::pilotdeck::digest::{digest_json, log_key};
use crate::pilotdeck::model::{
    CallType, LedgerRecord, ModelSource, Outcome, ParserCounts, PilotDeckError, Rejection,
    RejectionCode, Role, SourceEntry, Tokens, HIDDEN_WINDOW_MS, MATCH_WINDOW_MS, MAX_LINE_BYTES,
};
use crate::private_file::resolve_path;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

const CONTROL_KINDS: [&str; 6] = [
    "hello_ok",
    "tmos_receipt",
    "marker",
    "conn",
    "socket_closed",
    "receipt",
];
const UNATTRIBUTED_DETAIL: &str = "no session on the request and no turn window claims it; import it with the driver log of the session it belongs to, or put a sessionKey on the request line";

type EgressOrdinalKey = (Option<String>, u64, Option<i64>, String, String);

#[derive(Debug, Clone)]
pub struct ParseOptions {
    pub session_id: Option<String>,
    pub session_per_log: bool,
    pub hidden_window_ms: u64,
    pub match_window_ms: u64,
    pub max_line_bytes: usize,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            session_id: None,
            session_per_log: false,
            hidden_window_ms: HIDDEN_WINDOW_MS,
            match_window_ms: MATCH_WINDOW_MS,
            max_line_bytes: MAX_LINE_BYTES,
        }
    }
}

pub struct ParseOutput {
    pub sources: Vec<SourceEntry>,
    pub records: Vec<LedgerRecord>,
    pub rejections: Vec<Rejection>,
    pub unattributed: Vec<Rejection>,
    pub counts: ParserCounts,
}

struct LineErr(RejectionCode, String);

struct EgressLine {
    session_id: Option<String>,
    started_at_ms: u64,
    method: String,
    label: Option<String>,
    label_source: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    tokens: Tokens,
    call_hash: String,
    source: String,
    sha256: String,
    line: usize,
}

#[derive(Default)]
struct TurnState {
    run_id: Option<String>,
    started_at_ms: u64,
    finished_at_ms: Option<u64>,
    tokens: Option<Tokens>,
    outcome: Outcome,
    finished: bool,
    models: Vec<String>,
    providers: Vec<String>,
    errors: usize,
}

#[derive(Default)]
struct SessionState {
    turns: BTreeMap<String, TurnState>,
    open_turn_key: Option<String>,
    model_requests: Vec<u64>,
    turn_rows: HashMap<String, usize>,
    subagent_rows: HashMap<String, usize>,
}

struct HashingReader<'a, R> {
    inner: R,
    hasher: &'a mut Sha256,
}

impl<R: Read> Read for HashingReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        if let Some(bytes) = buf.get(..count) {
            self.hasher.update(bytes);
        }
        Ok(count)
    }
}

fn read_bounded_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> io::Result<Option<(Vec<u8>, bool)>> {
    let (mut buf, mut total, mut too_long) = (Vec::new(), 0usize, false);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((total > 0).then_some((buf, too_long)));
        }
        let (consume, done) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        total = total.saturating_add(consume);
        if total > max_bytes {
            too_long = true;
            buf.clear();
        } else if !too_long {
            if let Some(slice) = available.get(..consume) {
                buf.extend_from_slice(slice);
            }
        }
        reader.consume(consume);
        if done {
            return Ok(Some((buf, too_long)));
        }
    }
}

fn unterminated(text: &str) -> bool {
    let (mut depth, mut in_str, mut esc) = (0i32, false, false);
    for ch in text.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' | '[' => depth = depth.saturating_add(1),
            '}' | ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth > 0 || in_str
}

pub(crate) fn parse_milliseconds(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64().or_else(|| {
            let f = n.as_f64()?;
            (f.is_finite() && f >= 0.0 && f < u64::MAX as f64).then_some(f.trunc() as u64)
        }),
        Value::String(s) => {
            u64::try_from(crate::schema::parse_utc_aware(s)?.timestamp_millis()).ok()
        }
        _ => None,
    }
}

fn get_key<'a>(
    a: &'a Map<String, Value>,
    b: Option<&'a Map<String, Value>>,
    key: &str,
) -> Option<&'a Value> {
    if a.contains_key(key) {
        a.get(key)
    } else {
        b.and_then(|m| m.get(key))
    }
}

fn str_val(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_string)
}

fn trimmed_str(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn normalize_label(candidates: &[Option<&Value>]) -> Option<String> {
    candidates.iter().flatten().find_map(|v| {
        let s = v.as_str()?.trim();
        (!s.is_empty()).then(|| s.to_lowercase().replace([' ', '-'], "_"))
    })
}

fn short_text(v: Option<&Value>) -> Option<String> {
    trimmed_str(v).map(|s| s.chars().take(64).collect())
}

fn parse_tokens(usage: Option<&Value>) -> Result<Tokens, LineErr> {
    let Some(val) = usage.filter(|v| !v.is_null()) else {
        return Ok(Tokens::default());
    };
    let Some(map) = val.as_object() else {
        return Err(LineErr(
            RejectionCode::InvalidUsage,
            "usage: expected an object".into(),
        ));
    };
    let col = |camel: &str, snake: &str| -> Result<Option<u64>, LineErr> {
        let raw = if map.contains_key(camel) {
            map.get(camel)
        } else {
            map.get(snake)
        };
        match raw {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                LineErr(
                    RejectionCode::InvalidUsage,
                    format!("usage.{camel}: expected a nonnegative integer or null"),
                )
            }),
        }
    };
    Ok(Tokens {
        input_tokens: col("inputTokens", "input_tokens")?,
        output_tokens: col("outputTokens", "output_tokens")?,
        cache_read_tokens: col("cacheReadTokens", "cache_read_tokens")?,
        cache_write_tokens: col("cacheWriteTokens", "cache_write_tokens")?,
        reasoning_tokens: col("reasoningTokens", "reasoning_tokens")?,
    })
}

fn mode_by_first(items: &[String]) -> Option<String> {
    items
        .iter()
        .map(|c| (c, items.iter().filter(|x| *x == c).count()))
        .reduce(|best, cur| if cur.1 > best.1 { cur } else { best })
        .map(|(s, _)| s.clone())
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

pub fn with_offsets(mut records: Vec<LedgerRecord>) -> Vec<LedgerRecord> {
    let mut earliest: HashMap<String, u64> = HashMap::new();
    for r in &records {
        earliest
            .entry(r.session_id.clone())
            .and_modify(|e| *e = (*e).min(r.started_at_ms))
            .or_insert(r.started_at_ms);
    }
    for r in &mut records {
        r.session_offset_ms = r.started_at_ms.saturating_sub(
            earliest
                .get(&r.session_id)
                .copied()
                .unwrap_or(r.started_at_ms),
        );
    }
    records.sort_by(|a, b| {
        a.session_id
            .cmp(&b.session_id)
            .then_with(|| a.session_offset_ms.cmp(&b.session_offset_ms))
            .then_with(|| a.call_hash.cmp(&b.call_hash))
    });
    records
}

pub struct PilotDeckParser {
    options: ParseOptions,
    sources: Vec<SourceEntry>,
    rejections: Vec<Rejection>,
    unattributed: Vec<Rejection>,
    counts: ParserCounts,
    sessions: BTreeMap<String, SessionState>,
    rows: Vec<LedgerRecord>,
    user_calls: Vec<LedgerRecord>,
    egress: Vec<EgressLine>,
    call_ordinals: HashMap<(String, u64, CallType), u64>,
    egress_ordinals: HashMap<EgressOrdinalKey, u64>,
}

impl PilotDeckParser {
    pub fn new(options: ParseOptions) -> Self {
        Self {
            options,
            sources: Vec::new(),
            rejections: Vec::new(),
            unattributed: Vec::new(),
            counts: ParserCounts::default(),
            sessions: BTreeMap::new(),
            rows: Vec::new(),
            user_calls: Vec::new(),
            egress: Vec::new(),
            call_ordinals: HashMap::new(),
            egress_ordinals: HashMap::new(),
        }
    }

    pub fn read_file(&mut self, path: &Path) -> Result<(), PilotDeckError> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "log".into());
        let file = File::open(path).map_err(|e| PilotDeckError::CannotReadLog {
            name: name.clone(),
            kind: e.kind(),
        })?;
        let key = log_key(
            &resolve_path(path)
                .unwrap_or_else(|_| path.to_path_buf())
                .to_string_lossy(),
        );
        self.read_stream(file, &name, Some(key))
            .map_err(|e| PilotDeckError::CannotReadLog {
                name,
                kind: e.kind(),
            })
    }

    pub fn read_stream(
        &mut self,
        stream: impl Read,
        label: &str,
        source_key: Option<String>,
    ) -> io::Result<()> {
        let key = source_key.unwrap_or_else(|| log_key(&format!("stream:{label}")));
        let fallback = (self.options.session_per_log && !label.is_empty())
            .then(|| {
                Path::new(label)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .flatten()
            .filter(|s| !s.is_empty());
        let (rej_before, user_before, eg_before) = (
            self.rejections.len(),
            self.user_calls.len(),
            self.egress.len(),
        );
        let (mut touched, mut file_lines) = (Vec::new(), 0usize);

        let mut hasher = Sha256::new();
        {
            let mut reader = BufReader::new(HashingReader {
                inner: stream,
                hasher: &mut hasher,
            });
            let mut pending = read_bounded_line(&mut reader, self.options.max_line_bytes)?;
            while let Some((raw, too_long)) = pending {
                let next = read_bounded_line(&mut reader, self.options.max_line_bytes)?;
                file_lines += 1;
                self.counts.lines += 1;
                self.process_line(
                    &raw,
                    too_long,
                    label,
                    file_lines,
                    next.is_none(),
                    fallback.as_deref(),
                    &mut touched,
                );
                pending = next;
            }
        }
        let mut sha256 = String::with_capacity(64);
        for byte in hasher.finalize() {
            let _ = write!(sha256, "{byte:02x}");
        }
        for idx in touched {
            if let Some(row) = self.rows.get_mut(idx) {
                row.source_sha256 = sha256.clone();
            }
        }
        for row in self.user_calls.get_mut(user_before..).into_iter().flatten() {
            row.source_sha256 = sha256.clone();
        }
        for req in self.egress.get_mut(eg_before..).into_iter().flatten() {
            req.sha256 = sha256.clone();
        }
        let fresh = self.rejections.get(rej_before..).unwrap_or(&[]);
        self.sources.push(SourceEntry {
            source_key: key,
            sha256,
            label: label.to_string(),
            lines: file_lines,
            rejected: fresh.len(),
            truncated: fresh
                .iter()
                .any(|r| r.code == RejectionCode::TruncatedJsonAtEof),
            supersedes: Vec::new(),
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn process_line(
        &mut self,
        raw: &[u8],
        too_long: bool,
        label: &str,
        line_no: usize,
        at_eof: bool,
        fallback: Option<&str>,
        touched: &mut Vec<usize>,
    ) {
        if too_long {
            return self.reject(
                label,
                line_no,
                RejectionCode::LineTooLong,
                format!("line exceeds {} bytes", self.options.max_line_bytes),
            );
        }
        let decoded = String::from_utf8_lossy(raw);
        let text = decoded.trim().trim_start_matches('\u{feff}');
        if text.is_empty() {
            self.counts.blank += 1;
            return;
        }
        let value: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(err) => {
                let (code, detail) = if unterminated(text) && at_eof {
                    (
                        RejectionCode::TruncatedJsonAtEof,
                        "the writer stopped mid-record".into(),
                    )
                } else if unterminated(text) {
                    (
                        RejectionCode::InvalidJson,
                        "unterminated record before end of file".into(),
                    )
                } else {
                    (
                        RejectionCode::InvalidJson,
                        format!("invalid JSON syntax at column {}", err.column()),
                    )
                };
                return self.reject(label, line_no, code, detail);
            }
        };
        let Some(rec) = value.as_object() else {
            return self.reject(
                label,
                line_no,
                RejectionCode::NotAnObject,
                "expected a JSON object".into(),
            );
        };
        let result = if let Some(ev) = rec.get("event").and_then(Value::as_object) {
            self.handle_gateway(rec, ev, fallback, touched)
        } else if rec.contains_key("method") && rec.contains_key("path") {
            self.handle_egress(rec, label, line_no, fallback)
        } else if is_truthy(rec.get("call_type")) {
            self.handle_declared(rec, fallback, touched)
        } else if rec
            .get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| CONTROL_KINDS.contains(&k))
            || rec.contains_key("marker")
            || rec.contains_key("conn")
        {
            self.counts.control += 1;
            Ok(())
        } else {
            Err(LineErr(
                RejectionCode::UnsupportedRecord,
                "neither a gateway event, an egress request, a call record nor a control line"
                    .into(),
            ))
        };
        if let Err(LineErr(code, detail)) = result {
            self.reject(label, line_no, code, detail);
        }
    }

    fn reject(&mut self, source: &str, line: usize, code: RejectionCode, detail: String) {
        self.rejections.push(Rejection {
            source: source.into(),
            line,
            code,
            detail,
        });
    }

    fn resolve_session(
        &self,
        rec: &Map<String, Value>,
        ev: Option<&Map<String, Value>>,
        fallback: Option<&str>,
        required: bool,
        allow_default: bool,
    ) -> Result<Option<String>, LineErr> {
        let found = ["sessionKey", "session_id", "session", "sessionId"]
            .into_iter()
            .find_map(|k| trimmed_str(rec.get(k)))
            .or_else(|| {
                ev.and_then(|e| {
                    ["sessionKey", "sessionId", "session"]
                        .into_iter()
                        .find_map(|k| trimmed_str(e.get(k)))
                })
            });
        if let (Some(seen), Some(expected)) = (found.as_deref(), self.options.session_id.as_deref())
        {
            if seen != expected {
                return Err(LineErr(
                    RejectionCode::SessionIdConflict,
                    "record session id conflicts with the configured session id".into(),
                ));
            }
        }
        let resolved = found.or_else(|| {
            allow_default
                .then(|| {
                    fallback
                        .or(self.options.session_id.as_deref())
                        .map(str::to_string)
                })
                .flatten()
        });
        if resolved.is_none() && required {
            return Err(LineErr(
                RejectionCode::MissingSessionId,
                "no session id on the record and none given for this log".into(),
            ));
        }
        Ok(resolved)
    }

    fn instant(rec: &Map<String, Value>, ev: Option<&Map<String, Value>>) -> Result<u64, LineErr> {
        let primary = if rec.contains_key("at") {
            rec.get("at")
        } else if rec.contains_key("timestamp") {
            rec.get("timestamp")
        } else {
            rec.get("startedAt")
        };
        let val = match primary {
            Some(v) if !v.is_null() => Some(v),
            _ => ev.and_then(|e| {
                if e.contains_key("at") {
                    e.get("at")
                } else {
                    e.get("timestamp")
                }
            }),
        };
        val.and_then(parse_milliseconds).ok_or_else(|| {
            LineErr(
                RejectionCode::MissingTimestamp,
                "no usable ISO-8601 or epoch-millisecond timestamp on the record".into(),
            )
        })
    }

    fn handle_gateway(
        &mut self,
        rec: &Map<String, Value>,
        ev: &Map<String, Value>,
        fallback: Option<&str>,
        touched: &mut Vec<usize>,
    ) -> Result<(), LineErr> {
        let kind = ev.get("type").and_then(Value::as_str);
        if matches!(kind, Some("hello_ok" | "socket_closed")) {
            self.counts.control += 1;
            return Ok(());
        }
        let req_session = |this: &Self| -> Result<String, LineErr> {
            Ok(this
                .resolve_session(rec, Some(ev), fallback, true, true)?
                .unwrap_or_default())
        };
        match kind {
            Some("turn_started") => {
                let session = req_session(self)?;
                let run_id = str_val(ev.get("runId")).filter(|s| !s.is_empty());
                let at_ms = Self::instant(rec, Some(ev))?;
                let key = run_id.clone().unwrap_or_else(|| format!("@{at_ms}"));
                let state = self.sessions.entry(session).or_default();
                state.turns.insert(
                    key.clone(),
                    TurnState {
                        run_id,
                        started_at_ms: at_ms,
                        ..Default::default()
                    },
                );
                state.open_turn_key = Some(key);
            }
            Some("model_request_started") => {
                let session = req_session(self)?;
                let at_ms = Self::instant(rec, Some(ev))?;
                let state = self.sessions.entry(session).or_default();
                state.model_requests.push(at_ms);
                if let Some(turn) = state
                    .open_turn_key
                    .as_deref()
                    .and_then(|k| state.turns.get_mut(k))
                {
                    if let Some(m) = str_val(ev.get("model")).filter(|s| !s.trim().is_empty()) {
                        turn.models.push(m);
                    }
                    if let Some(p) = str_val(ev.get("provider")).filter(|s| !s.is_empty()) {
                        turn.providers.push(p);
                    }
                }
            }
            Some("model_selection_changed") => {
                let session = req_session(self)?;
                let model = str_val(ev.get("model")).filter(|s| !s.trim().is_empty());
                let state = self.sessions.entry(session).or_default();
                if let (Some(m), Some(turn)) = (
                    model,
                    state
                        .open_turn_key
                        .as_deref()
                        .and_then(|k| state.turns.get_mut(k)),
                ) {
                    if turn.models.is_empty() {
                        turn.models.push(m);
                    }
                }
            }
            Some("error") => {
                let session = req_session(self)?;
                let state = self.sessions.entry(session).or_default();
                if let Some(turn) = state
                    .open_turn_key
                    .as_deref()
                    .and_then(|k| state.turns.get_mut(k))
                {
                    turn.errors += 1;
                }
            }
            Some("turn_completed") => {
                let session = req_session(self)?;
                let at_ms = Self::instant(rec, Some(ev))?;
                let run_id = str_val(ev.get("runId")).filter(|s| !s.is_empty());
                let tokens = parse_tokens(get_key(ev, Some(rec), "usage"))?;
                let reason = str_val(ev.get("finishReason")).filter(|s| !s.is_empty());
                let is_final = rec.get("final").and_then(Value::as_bool) == Some(true);
                let state = self.sessions.entry(session.clone()).or_default();
                let key = run_id
                    .as_ref()
                    .filter(|r| state.turns.contains_key(*r))
                    .cloned()
                    .or_else(|| state.open_turn_key.clone())
                    .or_else(|| run_id.clone())
                    .unwrap_or_else(|| format!("@{at_ms}"));
                let turn = state.turns.entry(key).or_insert_with(|| TurnState {
                    run_id,
                    started_at_ms: at_ms,
                    ..Default::default()
                });
                turn.finished_at_ms = Some(at_ms);
                turn.tokens = Some(tokens);
                turn.outcome = match reason.as_deref() {
                    Some("completed") if turn.errors == 0 => Outcome::Success,
                    Some(_) => Outcome::Error,
                    None => Outcome::Unknown,
                };
                turn.finished = true;

                let hash_key = turn
                    .run_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("@{}", turn.started_at_ms));
                let call_hash = digest_json(&json!(["pilotdeck-turn-v1", &session, &hash_key]));
                let mut row = LedgerRecord::new(
                    session,
                    CallType::UserDirect,
                    call_hash.clone(),
                    Role::Main,
                    turn.started_at_ms,
                );
                row.finished_at_ms = turn.finished_at_ms;
                row.duration_ms = turn
                    .finished_at_ms
                    .and_then(|end| end.checked_sub(turn.started_at_ms));
                row.apply_tokens(turn.tokens);
                row.model = mode_by_first(&turn.models);
                row.model_source = Some(ModelSource::Gateway);
                row.provider = mode_by_first(&turn.providers);
                row.outcome = turn.outcome;
                row.final_event_missing = !is_final;
                let row = row.finalize();

                if let Some(&idx) = state.turn_rows.get(&call_hash) {
                    if let Some(existing) = self.rows.get_mut(idx) {
                        if !is_final && !existing.final_event_missing {
                            return Ok(());
                        }
                        *existing = row;
                        touched.push(idx);
                    }
                } else {
                    let idx = self.rows.len();
                    self.rows.push(row);
                    state.turn_rows.insert(call_hash, idx);
                    touched.push(idx);
                }
            }
            Some("agent_status") => {
                let Some(name) =
                    normalize_label(&[ev.get("event")]).filter(|n| n.starts_with("subagent"))
                else {
                    return Ok(());
                };
                let session = req_session(self)?;
                let detail = ev.get("detail").and_then(Value::as_object);
                let sub_id = detail
                    .and_then(|d| str_val(d.get("subagentId")))
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        LineErr(
                            RejectionCode::UnsupportedRecord,
                            "subagent event missing subagentId".into(),
                        )
                    })?;
                let at_ms = Self::instant(rec, Some(ev))?;
                let finished = matches!(name.as_str(), "subagent_completed" | "subagent_failed");
                let usage = detail
                    .and_then(|d| d.contains_key("usage").then(|| d.get("usage")).flatten())
                    .or_else(|| ev.get("usage"));
                let tokens = parse_tokens(usage)?;
                let success = detail
                    .and_then(|d| d.get("success"))
                    .and_then(Value::as_bool)
                    == Some(true);
                let outcome = if !finished {
                    Outcome::Unknown
                } else if success {
                    Outcome::Success
                } else {
                    Outcome::Error
                };
                let duration_ms = detail
                    .and_then(|d| d.get("durationMs"))
                    .and_then(Value::as_u64);
                let sub_type = detail.and_then(|d| str_val(d.get("subagentType")));
                let call_hash = digest_json(&json!(["pilotdeck-subagent-v1", &session, &sub_id]));
                let state = self.sessions.entry(session.clone()).or_default();

                let existing_idx = state.subagent_rows.get(&sub_id).copied();
                if existing_idx.is_some() && !finished {
                    return Ok(());
                }
                let (started_at_ms, kept_type) = existing_idx
                    .and_then(|idx| self.rows.get(idx))
                    .map(|prev| (prev.started_at_ms, prev.subagent_type.clone()))
                    .unwrap_or((at_ms, sub_type));
                let mut row = LedgerRecord::new(
                    session,
                    CallType::SubagentCall,
                    call_hash,
                    Role::Subagent,
                    started_at_ms,
                );
                row.finished_at_ms = finished.then_some(at_ms);
                row.duration_ms = duration_ms;
                row.apply_tokens(tokens.any_nonzero().then_some(tokens));
                row.subagent_type = kept_type;
                row.label = Some(name);
                row.outcome = outcome;
                row.final_event_missing = !finished;
                let row = row.finalize();
                if let Some(idx) = existing_idx {
                    if let Some(slot) = self.rows.get_mut(idx) {
                        *slot = row;
                        touched.push(idx);
                    }
                } else {
                    let idx = self.rows.len();
                    self.rows.push(row);
                    state.subagent_rows.insert(sub_id, idx);
                    touched.push(idx);
                }
            }
            _ => {
                let mapped = kind.and_then(CallType::from_event_kind);
                if mapped.is_none() && !ev.get("usage").is_some_and(|u| !u.is_null()) {
                    return Ok(());
                }
                let mut merged = rec.clone();
                let label_name =
                    mapped.map(|ct| ct.as_str().to_string()).unwrap_or_else(|| {
                        match ev.get("type") {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) => other.to_string(),
                            None => "None".to_string(),
                        }
                    });
                merged.insert("call_type".into(), Value::String(label_name));
                merged.insert(
                    "callId".into(),
                    get_key(ev, None, "callId")
                        .or_else(|| ev.get("id"))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
                let fallback_rec = mapped.is_some().then_some(rec);
                for field in ["usage", "model", "provider"] {
                    let val = get_key(ev, fallback_rec, field)
                        .cloned()
                        .unwrap_or(Value::Null);
                    merged.insert(field.into(), val);
                }
                self.handle_declared(&merged, fallback, touched)?;
            }
        }
        Ok(())
    }

    fn handle_declared(
        &mut self,
        rec: &Map<String, Value>,
        fallback: Option<&str>,
        touched: &mut Vec<usize>,
    ) -> Result<(), LineErr> {
        let session = self
            .resolve_session(rec, None, fallback, true, true)?
            .unwrap_or_default();
        let at_ms = Self::instant(rec, None)?;
        let raw_label =
            normalize_label(&[rec.get("call_type"), rec.get("label"), rec.get("purpose")]);
        let tokens = parse_tokens(rec.get("usage"))?;
        let known = raw_label.as_deref().and_then(CallType::from_label);
        let call_type = known.unwrap_or(CallType::HiddenCall);
        let id_val = if rec.contains_key("callId") {
            rec.get("callId")
        } else {
            rec.get("id")
        };
        let call_hash = if let Some(id) = trimmed_str(id_val) {
            digest_json(&json!([
                "pilotdeck-call-v1",
                &session,
                call_type.as_str(),
                id
            ]))
        } else {
            let ord = self
                .call_ordinals
                .entry((session.clone(), at_ms, call_type))
                .and_modify(|c| *c += 1)
                .or_insert(0);
            digest_json(&json!([
                "pilotdeck-call-v1",
                &session,
                call_type.as_str(),
                at_ms,
                *ord
            ]))
        };
        if known.is_none() {
            self.counts.unlabelled_calls += 1;
        }
        let model = str_val(rec.get("model"));
        let role = if call_type == CallType::UserDirect {
            Role::Main
        } else {
            Role::Background
        };
        let mut row = LedgerRecord::new(session, call_type, call_hash, role, at_ms);
        row.finished_at_ms = rec.get("finishedAt").and_then(parse_milliseconds);
        row.apply_tokens(tokens.any_nonzero().then_some(tokens));
        row.model_source = model.as_ref().map(|_| ModelSource::Driver);
        row.model = model;
        row.provider = str_val(rec.get("provider"));
        row.label = raw_label;
        row.label_source = short_text(rec.get("label_source")).or_else(|| Some("driver".into()));
        row.outcome = if rec.get("outcome").and_then(Value::as_str) == Some("success") {
            Outcome::Success
        } else {
            Outcome::Unknown
        };
        let row = row.finalize();
        if call_type == CallType::UserDirect {
            self.user_calls.push(row);
        } else {
            let idx = self.rows.len();
            self.rows.push(row);
            touched.push(idx);
        }
        Ok(())
    }

    fn handle_egress(
        &mut self,
        rec: &Map<String, Value>,
        label: &str,
        line: usize,
        fallback: Option<&str>,
    ) -> Result<(), LineErr> {
        let (Some(method), Some(path)) = (
            rec.get("method").and_then(Value::as_str),
            rec.get("path").and_then(Value::as_str),
        ) else {
            return Err(LineErr(
                RejectionCode::UnsupportedRecord,
                "egress request needs a method and a path".into(),
            ));
        };
        let at_ms = Self::instant(rec, None)?;
        let session_id = self.resolve_session(rec, None, fallback, false, false)?;
        let tokens = parse_tokens(rec.get("usage"))?;
        let port = rec.get("port").and_then(Value::as_i64);
        let method_upper = method.to_uppercase();
        let ord_key = (
            session_id.clone(),
            at_ms,
            port,
            method_upper.clone(),
            path.to_string(),
        );
        let ord = self
            .egress_ordinals
            .entry(ord_key)
            .and_modify(|c| *c += 1)
            .or_insert(0);
        let call_hash = digest_json(&json!([
            "pilotdeck-egress-v1",
            session_id,
            at_ms,
            port,
            method_upper,
            path,
            *ord
        ]));
        self.counts.egress_requests += 1;
        self.egress.push(EgressLine {
            session_id,
            started_at_ms: at_ms,
            method: method_upper,
            label: normalize_label(&[rec.get("call_type"), rec.get("label"), rec.get("purpose")]),
            label_source: short_text(rec.get("label_source")),
            model: str_val(rec.get("model")),
            provider: str_val(rec.get("provider")),
            tokens,
            call_hash,
            source: label.to_string(),
            sha256: String::new(),
            line,
        });
        Ok(())
    }

    fn session_spans(&self) -> BTreeMap<String, (i128, i128)> {
        let pad = i128::from(self.options.hidden_window_ms);
        self.sessions
            .iter()
            .filter_map(|(session, state)| {
                let (min_s, max_e) =
                    state
                        .turns
                        .values()
                        .fold(None, |acc: Option<(u64, u64)>, t| {
                            let end = t.finished_at_ms.unwrap_or(t.started_at_ms);
                            Some(match acc {
                                Some((lo, hi)) => (lo.min(t.started_at_ms), hi.max(end)),
                                None => (t.started_at_ms, end),
                            })
                        })?;
                Some((
                    session.clone(),
                    (i128::from(min_s) - pad, i128::from(max_e) + pad),
                ))
            })
            .collect()
    }

    fn window_session<'a>(
        &self,
        at_ms: u64,
        spans: &'a BTreeMap<String, (i128, i128)>,
    ) -> Option<&'a str> {
        let instant = i128::from(at_ms);
        spans
            .iter()
            .filter(|(_, (start, end))| (*start..=*end).contains(&instant))
            .map(|(session, (start, _))| {
                let dist = self
                    .sessions
                    .get(session.as_str())
                    .and_then(|st| {
                        st.model_requests
                            .iter()
                            .map(|&s| u128::from(at_ms.abs_diff(s)))
                            .min()
                    })
                    .unwrap_or_else(|| instant.abs_diff(*start));
                (dist, session.as_str())
            })
            .min()
            .map(|(_, session)| session)
    }

    fn claimed_by_gateway(&self, session: &str, requests: &[&EgressLine]) -> HashSet<String> {
        let Some(st) = self.sessions.get(session) else {
            return HashSet::new();
        };
        if st.model_requests.is_empty() || requests.is_empty() {
            return HashSet::new();
        }
        let mut stamps = st.model_requests.clone();
        stamps.sort_unstable();
        let times: Vec<u64> = requests.iter().map(|r| r.started_at_ms).collect();
        let mut claimed = HashSet::new();
        for stamp in stamps {
            let idx = times.partition_point(|&t| t < stamp);
            let best = [
                idx.checked_sub(1),
                Some(idx),
                idx.checked_add(1),
                idx.checked_sub(2),
                idx.checked_add(2),
            ]
            .into_iter()
            .flatten()
            .filter(|c| !claimed.contains(c))
            .filter_map(|c| {
                let dist = times.get(c)?.abs_diff(stamp);
                (dist <= self.options.match_window_ms).then_some((dist, c))
            })
            .reduce(|a, b| if b.0 < a.0 { b } else { a });
            if let Some((_, chosen)) = best {
                claimed.insert(chosen);
            }
        }
        claimed
            .into_iter()
            .filter_map(|i| requests.get(i).map(|r| r.call_hash.clone()))
            .collect()
    }

    fn attribute_egress(&mut self) -> Vec<LedgerRecord> {
        let mut ordered = std::mem::take(&mut self.egress);
        ordered.sort_by(|a, b| {
            a.started_at_ms
                .cmp(&b.started_at_ms)
                .then_with(|| a.call_hash.cmp(&b.call_hash))
        });
        let spans = self.session_spans();
        let mut placed: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, req) in ordered.iter().enumerate() {
            if req.method != "POST" {
                self.counts.control += 1;
                continue;
            }
            match req.session_id.clone().or_else(|| {
                self.window_session(req.started_at_ms, &spans)
                    .map(str::to_string)
            }) {
                Some(session) => placed.entry(session).or_default().push(idx),
                None => self.unattributed.push(Rejection {
                    source: req.source.clone(),
                    line: req.line,
                    code: RejectionCode::UnattributedEgress,
                    detail: UNATTRIBUTED_DETAIL.into(),
                }),
            }
        }
        let mut rows = Vec::new();
        for (session, indices) in placed {
            let group: Vec<&EgressLine> = indices.iter().filter_map(|&i| ordered.get(i)).collect();
            let claimed = self.claimed_by_gateway(&session, &group);
            for req in group {
                if claimed.contains(&req.call_hash) {
                    self.counts.egress_matched += 1;
                    continue;
                }
                let call_type = match req.label.as_deref().and_then(CallType::from_label) {
                    Some(CallType::UserDirect) => {
                        self.counts.labelled_user_direct += 1;
                        continue;
                    }
                    Some(ct) => ct,
                    None => {
                        self.counts.unlabelled_calls += 1;
                        CallType::HiddenCall
                    }
                };
                let mut row = LedgerRecord::new(
                    session.clone(),
                    call_type,
                    req.call_hash.clone(),
                    Role::Background,
                    req.started_at_ms,
                );
                row.apply_tokens(req.tokens.any_nonzero().then_some(req.tokens));
                row.model_source = req
                    .model
                    .as_deref()
                    .filter(|m| !m.is_empty())
                    .map(|_| ModelSource::Driver);
                row.model = req.model.clone();
                row.provider = req.provider.clone();
                row.label = req.label.clone();
                row.label_source = req.label_source.clone();
                let mut row = row.finalize();
                row.source_sha256 = req.sha256.clone();
                rows.push(row);
            }
        }
        rows
    }

    pub fn finish(mut self) -> ParseOutput {
        let mut finished_sessions = HashSet::new();
        for (session, state) in &self.sessions {
            for turn in state.turns.values() {
                if turn.finished {
                    finished_sessions.insert(session.clone());
                } else {
                    self.counts.turns_without_usage += 1;
                }
            }
        }
        for row in std::mem::take(&mut self.user_calls) {
            if finished_sessions.contains(&row.session_id) {
                self.counts.labelled_user_direct += 1;
            } else {
                self.rows.push(row);
            }
        }
        let egress_rows = self.attribute_egress();
        self.rows.extend(egress_rows);
        self.counts.sources_read = self.sources.len();
        self.counts.sources_truncated = self.sources.iter().filter(|s| s.truncated).count();
        ParseOutput {
            sources: self.sources,
            records: with_offsets(self.rows),
            rejections: self.rejections,
            unattributed: self.unattributed,
            counts: self.counts,
        }
    }
}
