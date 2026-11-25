//! Transcript reducer: a Rust port of the SDK's stream transform and
//! `createTranscriptAccumulator()` (client-entry.js L9340–9479 for
//! `transformStreamDelta`, L12506–12898 for the accumulator).
//!
//! One ordered row store. Text joins by family + `otid` with same-family
//! `uuid` fallback; replayed `seq_id`s per run are dropped; tool arguments and
//! results merge by tool call id. `rebase()` folds a history page into the
//! same rows: history keys first in history order, live-only rows after.

use serde_json::Value;
use std::collections::HashMap;

const MAX_TRACKED_RUNS: usize = 64;

/// SDK-normalized message (the subset the accumulator and the turn tracker read).
#[derive(Debug, Clone, PartialEq)]
pub enum SdkMsg {
    Text { kind: Kind, text: String, uuid: Option<String>, otid: Option<String>, run_id: Option<String>, seq_id: Option<i64> },
    ToolCall { tool_call_id: String, tool_name: String, input: Option<Value>, raw: Option<String>, uuid: Option<String>, run_id: Option<String>, seq_id: Option<i64> },
    ToolResult { tool_call_id: String, content: String, is_error: bool, run_id: Option<String>, seq_id: Option<i64> },
    /// `terminal: false` is a `loop_error` with `is_terminal: false`: the
    /// server will retry, so the turn stays open.
    Error { message: String, stop_reason: String, run_id: Option<String>, terminal: bool },
    Retry { reason: String, attempt: i64, max_attempts: i64, run_id: Option<String> },
    /// Unrecognized delta; forwarded so telemetry can read `usage_statistics`.
    StreamEvent(Value),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    User,
    Assistant,
    Reasoning,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::User => "user",
            Kind::Assistant => "assistant",
            Kind::Reasoning => "reasoning",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ToolStatus {
    Streaming,
    Ready,
    Complete,
    /// Settled by a terminal failure with no result.
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    Text { kind: Kind, text: String, otid: Option<String> },
    Tool {
        tool_call_id: String,
        tool_name: String,
        input: Value,
        raw_arguments: Option<String>,
        arguments_complete: bool,
        result: Option<(String, bool)>,
        status: ToolStatus,
    },
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_string)
}

/// SDK `extractTextFromContent`.
pub fn text_from_content(content: &Value) -> Option<String> {
    match content {
        Value::String(t) => Some(t.clone()),
        Value::Array(parts) => {
            let joined: String = parts
                .iter()
                .filter_map(|p| match p {
                    Value::String(t) => Some(t.as_str()),
                    Value::Object(_) => p.get("text").and_then(Value::as_str),
                    _ => None,
                })
                .collect();
            (!joined.is_empty()).then_some(joined)
        }
        Value::Object(_) => content.get("text").and_then(Value::as_str).map(str::to_string),
        _ => None,
    }
}

/// SDK `firstToolCall`: `tool_calls[0]` | `tool_calls` object | `tool_call`.
fn first_tool_call(d: &Value) -> Option<&Value> {
    match d.get("tool_calls") {
        Some(Value::Array(a)) => a.first().filter(|v| v.is_object()),
        Some(v @ Value::Object(_)) => Some(v),
        _ => d.get("tool_call").filter(|v| v.is_object()),
    }
}

fn first_tool_return(d: &Value) -> Option<&Value> {
    d.get("tool_returns").and_then(Value::as_array).and_then(|a| a.first()).filter(|v| v.is_object())
}

fn tool_call_parts(tc: &Value) -> (Option<String>, Option<String>, Option<&Value>) {
    let f = tc.get("function").filter(|v| v.is_object());
    let id = s(tc, "tool_call_id").or_else(|| s(tc, "id"));
    let name = s(tc, "name").or_else(|| f.and_then(|f| s(f, "name")));
    let args = tc.get("arguments").or_else(|| f.and_then(|f| f.get("arguments")));
    (id, name, args)
}

fn tool_return_parts(d: &Value) -> Option<(String, String, bool)> {
    let tr = first_tool_return(d).unwrap_or(d);
    let id = s(d, "tool_call_id").or_else(|| s(tr, "tool_call_id"))?;
    let content = d
        .get("tool_return")
        .or_else(|| tr.get("tool_return"))
        .or_else(|| tr.get("content"))
        .and_then(text_from_content)
        .unwrap_or_default();
    let status = s(d, "status").or_else(|| s(tr, "status"));
    Some((id, content, status.as_deref() == Some("error")))
}

/// SDK `transformStreamDelta`. `None` for `stop_reason`, `ping`, and deltas
/// that carry nothing renderable.
pub fn transform_stream_delta(d: &Value) -> Option<SdkMsg> {
    let mt = d.get("message_type").and_then(Value::as_str);
    let run_id = s(d, "run_id");
    let otid = s(d, "otid");
    let seq_id = d.get("seq_id").and_then(Value::as_i64);
    let uuid = s(d, "id");
    match mt {
        Some("assistant_message") => {
            let text = d.get("content").and_then(text_from_content).filter(|t| !t.is_empty())?;
            Some(SdkMsg::Text { kind: Kind::Assistant, text, uuid, otid, run_id, seq_id })
        }
        Some("reasoning_message") => {
            let text = d
                .get("reasoning")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| d.get("content").and_then(text_from_content))
                .filter(|t| !t.is_empty())?;
            Some(SdkMsg::Text { kind: Kind::Reasoning, text, uuid, otid, run_id, seq_id })
        }
        Some("tool_call_message") | Some("approval_request_message") => {
            let tc = first_tool_call(d)?;
            let (id, name, args) = tool_call_parts(tc);
            let Some(tool_call_id) = id else {
                return Some(SdkMsg::Error {
                    message: format!("Missing tool_call_id in {}", mt.unwrap_or("")),
                    stop_reason: "protocol_error".into(),
                    run_id,
                    terminal: true,
                });
            };
            // SDK toolInputFromArguments.
            let (input, raw) = match args {
                Some(v @ Value::Object(_)) => (Some(v.clone()), None),
                Some(Value::String(r)) if !r.is_empty() => {
                    match serde_json::from_str::<Value>(r).ok().filter(Value::is_object) {
                        Some(parsed) => (Some(parsed), Some(r.clone())),
                        None => (Some(serde_json::json!({ "raw": r })), Some(r.clone())),
                    }
                }
                _ => (Some(serde_json::json!({})), None),
            };
            Some(SdkMsg::ToolCall { tool_call_id, tool_name: name.unwrap_or_else(|| "?".into()), input, raw, uuid, run_id, seq_id })
        }
        Some("tool_return_message") => {
            let (tool_call_id, content, is_error) = tool_return_parts(d)?;
            Some(SdkMsg::ToolResult { tool_call_id, content, is_error, run_id, seq_id })
        }
        Some("error_message") | Some("loop_error") => {
            let message = s(d, "detail").or_else(|| s(d, "message")).unwrap_or_else(|| "turn failed".into());
            let stop_reason = s(d, "stop_reason").or_else(|| s(d, "error_type")).unwrap_or_else(|| "error".into());
            // Server: `loop_error` settles only when `is_terminal !== false`
            // (letta-code app-server-openai-turn.ts:331-340).
            let terminal = mt != Some("loop_error") || d.get("is_terminal").and_then(Value::as_bool) != Some(false);
            Some(SdkMsg::Error { message, stop_reason, run_id, terminal })
        }
        Some("retry") => Some(SdkMsg::Retry {
            reason: s(d, "reason").unwrap_or_else(|| "error".into()),
            attempt: d.get("attempt").and_then(Value::as_i64).unwrap_or(0),
            max_attempts: d.get("max_attempts").and_then(Value::as_i64).unwrap_or(0),
            run_id,
        }),
        Some("stop_reason") | Some("ping") => None,
        _ => Some(SdkMsg::StreamEvent(d.clone())),
    }
}

#[derive(Default)]
pub struct Accumulator {
    order: Vec<String>,
    rows: HashMap<String, Row>,
    /// Per-row identity bookkeeping (otid/uuid/run) for text rows.
    meta: HashMap<String, (Option<String>, Option<String>)>,
    alias_otid: HashMap<String, String>,
    alias_uuid: HashMap<String, String>,
    seq: Vec<(String, i64)>,
    /// Run that produced each live row, so a retry can forget its thresholds.
    row_run: HashMap<String, String>,
    anon: u64,
}

impl Accumulator {
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.order.iter().filter_map(|k| self.rows.get(k))
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn reset(&mut self) {
        *self = Accumulator::default();
    }

    fn set(&mut self, key: &str, row: Row) {
        if !self.rows.contains_key(key) {
            self.order.push(key.to_string());
        }
        self.rows.insert(key.to_string(), row);
    }

    fn remember_seq(&mut self, run: &str, seq: i64) {
        if let Some(e) = self.seq.iter_mut().find(|(r, _)| r == run) {
            if e.1 < seq {
                e.1 = seq;
            }
            return;
        }
        self.seq.push((run.to_string(), seq));
        while self.seq.len() > MAX_TRACKED_RUNS {
            self.seq.remove(0);
        }
    }

    fn is_replay(&mut self, run: Option<&str>, seq: Option<i64>) -> bool {
        let Some(seq) = seq else { return false };
        let run = run.unwrap_or("");
        if let Some((_, t)) = self.seq.iter().find(|(r, _)| r == run) {
            if seq <= *t {
                return true;
            }
        }
        self.remember_seq(run, seq);
        false
    }

    fn resolve_text_key(&mut self, kind: Kind, uuid: Option<&str>, otid: Option<&str>) -> String {
        let oa = otid.map(|o| format!("{}:otid:{o}", kind.tag()));
        let ua = uuid.map(|u| format!("{}:uuid:{u}", kind.tag()));
        let from_o = oa.as_ref().and_then(|a| self.alias_otid.get(a).cloned());
        let from_u = ua.as_ref().and_then(|a| self.alias_uuid.get(a).cloned());
        let mut key = from_o.clone().or(from_u);
        if let (Some(k), None, Some(o)) = (&key, &from_o, otid) {
            if let Some((Some(existing), _)) = self.meta.get(k) {
                if existing != o {
                    key = None;
                }
            }
        }
        let key = key.unwrap_or_else(|| {
            oa.clone().or_else(|| ua.clone()).unwrap_or_else(|| {
                self.anon += 1;
                format!("{}:auto:{}", kind.tag(), self.anon)
            })
        });
        if let Some(a) = oa {
            self.alias_otid.insert(a, key.clone());
        }
        if let Some(a) = ua {
            self.alias_uuid.insert(a, key.clone());
        }
        key
    }

    fn write_text(&mut self, kind: Kind, text: &str, uuid: Option<&str>, otid: Option<&str>, append: bool) -> String {
        let key = self.resolve_text_key(kind, uuid, otid);
        let prev = match self.rows.get(&key) {
            Some(Row::Text { kind: k, text, .. }) if *k == kind => Some(text.clone()),
            _ => None,
        };
        let (prev_otid, prev_uuid) = self.meta.get(&key).cloned().unwrap_or_default();
        let otid = otid.map(str::to_string).or(prev_otid);
        let new_text = if append { prev.unwrap_or_default() + text } else { text.to_string() };
        self.meta.insert(key.clone(), (otid.clone(), prev_uuid.or(uuid.map(str::to_string))));
        self.set(&key, Row::Text { kind, text: new_text, otid });
        key
    }

    /// The optimistic user row for a send; history replaces it by `otid`.
    pub fn add_user(&mut self, text: &str, otid: &str) {
        self.write_text(Kind::User, text, None, Some(otid), false);
    }

    /// Row index just after a sent message.
    pub fn after_user(&self, otid: &str) -> Option<usize> {
        let key = self.alias_otid.get(&format!("{}:otid:{otid}", Kind::User.tag()))?;
        self.order.iter().position(|k| k == key).map(|i| i + 1)
    }

    /// Take back an optimistic user row whose message was never sent.
    pub fn remove_user(&mut self, otid: &str) {
        let alias = format!("{}:otid:{otid}", Kind::User.tag());
        if let Some(key) = self.alias_otid.remove(&alias) {
            self.rows.remove(&key);
            self.meta.remove(&key);
            self.order.retain(|k| *k != key);
        }
    }

    fn merge_tool_call(&mut self, id: &str, name: Option<&str>, input: Option<&Value>, raw: Option<&str>, whole: bool) -> String {
        let key = format!("tool_call:id:{id}");
        let (p_name, p_input, p_raw, p_done, p_result) = match self.rows.get(&key) {
            Some(Row::Tool { tool_name, input, raw_arguments, arguments_complete, result, .. }) => {
                (Some(tool_name.clone()), input.clone(), raw_arguments.clone(), *arguments_complete, result.clone())
            }
            _ => (None, serde_json::json!({}), None, false, None),
        };
        // SDK mergeToolArguments.
        let wrapped = input
            .and_then(Value::as_object)
            .map(|o| o.len() == 1 && o.get("raw").and_then(Value::as_str).is_some_and(|w| raw.is_none_or(|r| r == w)))
            .unwrap_or(false);
        let (mut raw_args, mut tool_input, mut done) = (p_raw.clone(), p_input.clone(), p_done);
        match raw.filter(|r| !r.is_empty()) {
            Some(frag) => {
                if let Some(whole_obj) = parse_obj(frag) {
                    raw_args = Some(frag.to_string());
                    tool_input = whole_obj;
                    done = true;
                } else if !p_done {
                    if whole {
                        raw_args = p_raw.or(Some(frag.to_string()));
                    } else {
                        let joined = p_raw.unwrap_or_default() + frag;
                        if let Some(parsed) = parse_obj(&joined) {
                            tool_input = parsed;
                            done = true;
                        }
                        raw_args = Some(joined);
                    }
                }
            }
            None => {
                if let (false, Some(obj)) = (wrapped, input.and_then(Value::as_object)) {
                    if !obj.is_empty() {
                        tool_input = Value::Object(obj.clone());
                        done = true;
                    } else if raw_args.is_none() {
                        done = true;
                    }
                }
            }
        }
        let tool_name = match name {
            Some(n) if n != "?" => n.to_string(),
            _ => p_name.or(name.map(str::to_string)).unwrap_or_else(|| "?".into()),
        };
        let status = if p_result.is_some() {
            ToolStatus::Complete
        } else if done {
            ToolStatus::Ready
        } else {
            ToolStatus::Streaming
        };
        self.set(&key, Row::Tool { tool_call_id: id.into(), tool_name, input: tool_input, raw_arguments: raw_args, arguments_complete: done, result: p_result, status });
        key
    }

    fn merge_tool_result(&mut self, id: &str, content: &str, is_error: bool) -> String {
        let key = format!("tool_call:id:{id}");
        let (name, input, raw, done) = match self.rows.get(&key) {
            Some(Row::Tool { tool_name, input, raw_arguments, arguments_complete, .. }) => {
                (tool_name.clone(), input.clone(), raw_arguments.clone(), *arguments_complete)
            }
            _ => ("?".into(), serde_json::json!({}), None, false),
        };
        self.set(&key, Row::Tool { tool_call_id: id.into(), tool_name: name, input, raw_arguments: raw, arguments_complete: done, result: Some((content.into(), is_error)), status: ToolStatus::Complete });
        key
    }

    /// Accumulator `apply` for one live SDK message. `Retry`/`Error` are the
    /// consumer's job (see `App`), as in the SDK. Tool frames are checked
    /// against the same per-run replay thresholds as text, so a replayed
    /// argument fragment is not concatenated twice.
    pub fn apply(&mut self, m: &SdkMsg) {
        let (key, run) = match m {
            SdkMsg::Text { kind, text, uuid, otid, run_id, seq_id } => {
                if self.is_replay(run_id.as_deref(), *seq_id) {
                    return;
                }
                (self.write_text(*kind, text, uuid.as_deref(), otid.as_deref(), true), run_id)
            }
            SdkMsg::ToolCall { tool_call_id, tool_name, input, raw, run_id, seq_id, .. } => {
                if self.is_replay(run_id.as_deref(), *seq_id) {
                    return;
                }
                (self.merge_tool_call(tool_call_id, Some(tool_name), input.as_ref(), raw.as_deref(), false), run_id)
            }
            SdkMsg::ToolResult { tool_call_id, content, is_error, run_id, seq_id } => {
                if self.is_replay(run_id.as_deref(), *seq_id) {
                    return;
                }
                (self.merge_tool_result(tool_call_id, content, *is_error), run_id)
            }
            _ => return,
        };
        if let Some(r) = run {
            self.row_run.insert(key, r.clone());
        }
    }

    /// Fold one history page. `descending` is the order it was fetched in.
    pub fn rebase(&mut self, page: &[Value], descending: bool) {
        let msgs: Vec<&Value> = if descending && page.len() >= 2 { page.iter().rev().collect() } else { page.iter().collect() };
        let mut keys: Vec<String> = Vec::new();
        for m in msgs {
            if let Some(k) = self.apply_history(m) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        if keys.is_empty() {
            return;
        }
        let mut order = keys.clone();
        order.extend(self.order.iter().filter(|k| !keys.contains(k)).cloned());
        self.order = order;
    }

    fn apply_history(&mut self, m: &Value) -> Option<String> {
        let mt = s(m, "message_type")?;
        let uuid = s(m, "id");
        let otid = s(m, "otid");
        if let Some(seq) = m.get("seq_id").and_then(Value::as_i64) {
            let run = s(m, "run_id").unwrap_or_default();
            self.remember_seq(&run, seq);
        }
        match mt.as_str() {
            "user_message" | "assistant_message" => {
                let mut text = m.get("content").and_then(text_from_content)?;
                let kind = if mt == "user_message" { Kind::User } else { Kind::Assistant };
                if kind == Kind::User {
                    text = strip_injected(&text).trim().to_string();
                }
                Some(self.write_text(kind, &text, uuid.as_deref(), otid.as_deref(), false))
            }
            "reasoning_message" => {
                let text = m.get("reasoning").and_then(Value::as_str).map(str::to_string).or_else(|| m.get("content").and_then(text_from_content))?;
                Some(self.write_text(Kind::Reasoning, &text, uuid.as_deref(), otid.as_deref(), false))
            }
            "tool_call_message" | "approval_request_message" => {
                let tc = first_tool_call(m)?;
                let (id, name, args) = tool_call_parts(tc);
                let id = id?;
                let input = args.filter(|a| a.is_object());
                let raw = args.and_then(Value::as_str);
                Some(self.merge_tool_call(&id, name.as_deref(), input, raw, true))
            }
            "tool_return_message" => {
                let (id, content, is_error) = tool_return_parts(m)?;
                Some(self.merge_tool_result(&id, &content, is_error))
            }
            _ => None,
        }
    }

    /// Terminal settle for the turn's own rows (index >= `mark`): unresolved
    /// tools become complete (success) or failed. Older history rows keep
    /// their unresolved status.
    pub fn settle(&mut self, mark: usize, success: bool) {
        let keys: Vec<String> = self.order.iter().skip(mark).cloned().collect();
        for k in keys {
            if let Some(Row::Tool { status, result, .. }) = self.rows.get_mut(&k) {
                if result.is_none() && *status != ToolStatus::Failed {
                    *status = if success { ToolStatus::Complete } else { ToolStatus::Failed };
                }
            }
        }
    }

    /// Retry: drop rows the abandoned attempt produced (non-user rows added
    /// since `mark`), keep the user row and history, and forget the seq
    /// thresholds of the runs those rows came from so the replayed attempt
    /// renders again.
    pub fn truncate_attempt(&mut self, mark: usize) {
        let removed: Vec<String> = self
            .order
            .iter()
            .skip(mark)
            .filter(|k| !matches!(self.rows.get(*k), Some(Row::Text { kind: Kind::User, .. })))
            .cloned()
            .collect();
        let mut runs: Vec<String> = Vec::new();
        for k in &removed {
            self.rows.remove(k);
            self.meta.remove(k);
            if let Some(r) = self.row_run.remove(k) {
                if !runs.contains(&r) {
                    runs.push(r);
                }
            }
        }
        self.seq.retain(|(r, _)| !runs.contains(r));
        self.alias_otid.retain(|_, v| !removed.contains(v));
        self.alias_uuid.retain(|_, v| !removed.contains(v));
        self.order.retain(|k| !removed.contains(k));
    }
}

fn parse_obj(raw: &str) -> Option<Value> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(t).ok().filter(Value::is_object)
}

/// Remove runtime-injected `<system-reminder>` / `<user_timestamp>` blocks
/// (Puck Chat `stripInjectedContext`): complete blocks, then an unterminated
/// opening through the end, then everything before a stray closing tag.
pub fn strip_injected(text: &str) -> String {
    const TAGS: [&str; 2] = ["system-reminder", "user_timestamp"];
    let lower = text.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0;
    'outer: while i < text.len() {
        for tag in TAGS {
            let open = format!("<{tag}");
            if lower[i..].starts_with(&open) {
                let after = &lower[i + open.len()..];
                if after.starts_with('>') || after.starts_with(char::is_whitespace) {
                    let close = format!("</{tag}>");
                    match lower[i..].find(&close) {
                        Some(j) => {
                            i += j + close.len();
                            while i < text.len() && text.as_bytes()[i].is_ascii_whitespace() {
                                i += 1;
                            }
                            continue 'outer;
                        }
                        None => break 'outer,
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    for tag in TAGS {
        let close = format!("</{tag}>");
        if let Some(j) = out.to_ascii_lowercase().rfind(&close) {
            out = out[j + close.len()..].to_string();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_joins_by_otid_and_drops_replays() {
        let mut a = Accumulator::default();
        for (t, seq) in [("Hel", 1), ("lo", 2), ("lo", 2)] {
            let d = json!({"message_type":"assistant_message","content":t,"otid":"o1","run_id":"r1","seq_id":seq,"id":"m1"});
            a.apply(&transform_stream_delta(&d).unwrap());
        }
        let rows: Vec<_> = a.rows().cloned().collect();
        assert_eq!(rows, vec![Row::Text { kind: Kind::Assistant, text: "Hello".into(), otid: Some("o1".into()) }]);
    }

    #[test]
    fn tool_args_stream_then_result() {
        let mut a = Accumulator::default();
        for frag in ["{\"q\":", "\"x\"}"] {
            let d = json!({"message_type":"tool_call_message","tool_call":{"tool_call_id":"t1","name":"web_search","arguments":frag}});
            a.apply(&transform_stream_delta(&d).unwrap());
        }
        let d = json!({"message_type":"tool_return_message","tool_call_id":"t1","tool_return":"ok","status":"success"});
        a.apply(&transform_stream_delta(&d).unwrap());
        match a.rows().next().unwrap() {
            Row::Tool { tool_name, input, result, status, .. } => {
                assert_eq!(tool_name, "web_search");
                assert_eq!(input, &json!({"q":"x"}));
                assert_eq!(result, &Some(("ok".into(), false)));
                assert_eq!(status, &ToolStatus::Complete);
            }
            r => panic!("{r:?}"),
        };
    }

    #[test]
    fn rebase_replaces_optimistic_user_row_and_keeps_live_rows_after() {
        let mut a = Accumulator::default();
        a.add_user("hi", "otid-1");
        a.apply(&transform_stream_delta(&json!({"message_type":"assistant_message","content":"live","otid":"x9"})).unwrap());
        let page = vec![
            json!({"message_type":"user_message","id":"m2","otid":"otid-1","content":[{"type":"text","text":"<system-reminder>secret names</system-reminder>\nhi"}]}),
            json!({"message_type":"assistant_message","id":"m1","content":[{"type":"text","text":"older"}]}),
        ];
        a.rebase(&page, true);
        let texts: Vec<String> = a.rows().map(|r| match r { Row::Text { text, .. } => text.clone(), _ => String::new() }).collect();
        assert_eq!(texts, vec!["older", "hi", "live"]);
    }

    #[test]
    fn approval_request_history_is_a_tool_row() {
        let mut a = Accumulator::default();
        a.rebase(&[json!({"message_type":"approval_request_message","id":"m","tool_call":{"tool_call_id":"t","name":"Bash","arguments":"{\"command\":\"ls\"}"}})], true);
        assert!(matches!(a.rows().next(), Some(Row::Tool { tool_name, arguments_complete: true, .. }) if tool_name == "Bash"));
    }

    #[test]
    fn retry_truncates_attempt_rows_only() {
        let mut a = Accumulator::default();
        a.add_user("q", "o");
        let mark = a.len();
        a.apply(&transform_stream_delta(&json!({"message_type":"assistant_message","content":"partial","id":"z"})).unwrap());
        a.truncate_attempt(mark);
        assert_eq!(a.len(), 1);
    }

    #[test]
    fn strip() {
        assert_eq!(strip_injected("<user_timestamp>t</user_timestamp> hello"), "hello");
        assert_eq!(strip_injected("a <system-reminder>never closes"), "a ");
        assert_eq!(strip_injected("plain"), "plain");
    }

    #[test]
    fn missing_tool_call_id_is_protocol_error() {
        let m = transform_stream_delta(&json!({"message_type":"tool_call_message","tool_call":{"name":"x"}}));
        assert!(matches!(m, Some(SdkMsg::Error { stop_reason, .. }) if stop_reason == "protocol_error"));
        assert_eq!(transform_stream_delta(&json!({"message_type":"ping"})), None);
    }

    // Review #3: a non-terminal loop_error must not settle the turn.
    #[test]
    fn loop_error_terminality() {
        let soft = transform_stream_delta(&json!({"message_type":"loop_error","message":"rate limited","is_terminal":false}));
        assert!(matches!(soft, Some(SdkMsg::Error { terminal: false, .. })));
        let hard = transform_stream_delta(&json!({"message_type":"loop_error","message":"boom"}));
        assert!(matches!(hard, Some(SdkMsg::Error { terminal: true, .. })));
        let em = transform_stream_delta(&json!({"message_type":"error_message","message":"x","is_terminal":false}));
        assert!(matches!(em, Some(SdkMsg::Error { terminal: true, .. })));
        let r = transform_stream_delta(&json!({"message_type":"retry","attempt":2,"max_attempts":3,"run_id":"r9"}));
        assert!(matches!(r, Some(SdkMsg::Retry { attempt: 2, run_id: Some(ref id), .. }) if id == "r9"));
    }

    // Review #4: after a retry truncation, the replayed run renders again.
    #[test]
    fn replay_after_retry_is_not_dropped() {
        let mut a = Accumulator::default();
        a.add_user("q", "o");
        let mark = a.len();
        for seq in 1..=3 {
            a.apply(&transform_stream_delta(&json!({"message_type":"assistant_message","content":"x","id":"m1","run_id":"r1","seq_id":seq})).unwrap());
        }
        a.truncate_attempt(mark);
        assert_eq!(a.len(), 1);
        for seq in 1..=3 {
            a.apply(&transform_stream_delta(&json!({"message_type":"assistant_message","content":"y","id":"m1","run_id":"r1","seq_id":seq})).unwrap());
        }
        let texts: Vec<String> = a.rows().filter_map(|r| match r { Row::Text { kind: Kind::Assistant, text, .. } => Some(text.clone()), _ => None }).collect();
        assert_eq!(texts, vec!["yyy"]);
    }

    // Review #5: settle touches only the turn's rows, not older history.
    #[test]
    fn settle_respects_mark() {
        let mut a = Accumulator::default();
        a.rebase(&[json!({"message_type":"approval_request_message","id":"h","tool_call":{"tool_call_id":"old","name":"Bash","arguments":"{}"}})], true);
        let mark = a.len();
        a.apply(&transform_stream_delta(&json!({"message_type":"tool_call_message","tool_call":{"tool_call_id":"new","name":"Bash","arguments":"{\"c\":1}"}})).unwrap());
        a.settle(mark, true);
        let statuses: Vec<(String, ToolStatus)> = a.rows().filter_map(|r| match r { Row::Tool { tool_call_id, status, .. } => Some((tool_call_id.clone(), status.clone())), _ => None }).collect();
        assert_eq!(statuses, vec![("old".into(), ToolStatus::Ready), ("new".into(), ToolStatus::Complete)]);
    }

    // Review #6: a replayed tool-argument fragment is not concatenated twice.
    #[test]
    fn replayed_tool_fragment_is_skipped() {
        let mut a = Accumulator::default();
        let frag = |f: &str, seq: i64| json!({"message_type":"tool_call_message","run_id":"r1","seq_id":seq,"tool_call":{"tool_call_id":"t1","name":"Bash","arguments":f}});
        a.apply(&transform_stream_delta(&frag("{\"command\":", 1)).unwrap());
        a.apply(&transform_stream_delta(&frag("{\"command\":", 1)).unwrap()); // replay
        a.apply(&transform_stream_delta(&frag("\"ls\"}", 2)).unwrap());
        match a.rows().next().unwrap() {
            Row::Tool { input, raw_arguments, arguments_complete, .. } => {
                assert_eq!(input, &json!({"command":"ls"}));
                assert_eq!(raw_arguments.as_deref(), Some("{\"command\":\"ls\"}"));
                assert!(*arguments_complete);
            }
            r => panic!("{r:?}"),
        };
    }

    // Load Older: a larger page rebased over the 100-page plus a live turn
    // puts the older row first, keeps the live row last, duplicates nothing.
    #[test]
    fn larger_page_rebase_keeps_live_rows() {
        let page = |ids: &[&str]| -> Vec<Value> {
            ids.iter().rev().map(|id| json!({"message_type":"assistant_message","id":id,"content":[{"type":"text","text":id}]})).collect()
        };
        let mut a = Accumulator::default();
        a.rebase(&page(&["m2", "m3"]), true);
        a.add_user("live q", "o-live");
        a.apply(&transform_stream_delta(&json!({"message_type":"assistant_message","content":"live a","id":"m-live","run_id":"r","seq_id":1})).unwrap());
        a.rebase(&page(&["m1", "m2", "m3"]), true);
        let texts: Vec<String> = a.rows().map(|r| match r { Row::Text { text, .. } => text.clone(), _ => String::new() }).collect();
        assert_eq!(texts, vec!["m1", "m2", "m3", "live q", "live a"]);
    }
}
