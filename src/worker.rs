//! The worker owns every socket. The UI sends typed commands; the worker
//! sends typed events back. One live session (the selected conversation) at a
//! time; management reads use a short-lived socket, closed after use.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::Duration;

use serde_json::{json, Value};

use crate::config::{self, Config};
use crate::state::Registry;
use crate::transcript::{transform_stream_delta, SdkMsg};
use crate::transport::{ensure, error_text, Conn};

pub const HISTORY_LIMIT: u64 = 100;
const CATALOG_LIMIT: u64 = 100;

#[derive(Debug)]
pub enum Cmd {
    Catalog,
    Open { conversation_id: String, gen: u64 },
    Send { gen: u64, text: String, otid: String },
    Create { summary: String },
    Archive { conversation_id: String },
    Quit,
}

#[derive(Debug, Clone)]
pub struct Thread {
    pub id: String,
    pub title: String,
    pub last_message_at: Option<String>,
    pub pinned: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub context_tokens: Option<u64>,
    pub step_count: Option<u64>,
}

#[derive(Debug)]
pub enum Event {
    Catalog(Result<Vec<Thread>, String>),
    Opening { gen: u64 },
    Opened { gen: u64, conversation_id: String, model: Option<String>, context_window: Option<u64>, messages: Vec<Value>, has_more: bool },
    OpenFailed { gen: u64, error: String },
    Delta { gen: u64, msg: SdkMsg },
    Usage { gen: u64, usage: Usage },
    LoopStatus { gen: u64, status: String },
    TurnDone { gen: u64, success: bool, stop_reason: Option<String>, detail: Option<String> },
    SendFailed { gen: u64, error: String },
    Notice(String),
    Disconnected { gen: u64, error: String },
    Created(Result<String, String>),
    Archived(Result<String, String>),
    /// One line per live frame (spike tracing only; shapes, not content).
    Trace(String),
}

struct Turn {
    evidence: bool,
    requires_approval_stop: bool,
    /// Latest usage_statistics per run. A turn with tool use spans several
    /// runs (observed live: tool call in one run, reply in the next).
    usage_by_run: Vec<(String, Usage)>,
}

struct Live {
    conn: Conn,
    agent_id: String,
    conversation_id: String,
    gen: u64,
    turn: Option<Turn>,
    approvals: HashMap<String, Value>,
    recovering: bool,
}

pub struct Worker {
    cfg: Config,
    registry: Registry,
    permission_mode: Option<String>,
    pub trace: bool,
    rx: Receiver<Cmd>,
    tx: Sender<Event>,
    live: Option<Live>,
}

impl Worker {
    pub fn new(cfg: Config, registry: Registry, permission_mode: Option<String>, rx: Receiver<Cmd>, tx: Sender<Event>) -> Self {
        Worker { cfg, registry, permission_mode, trace: false, rx, tx, live: None }
    }

    fn emit(&self, e: Event) {
        let _ = self.tx.send(e);
    }

    fn connect(&self, label: &str) -> Result<Conn, String> {
        // Read the token on every connect; never keep it outside the transport.
        let token = config::read_token(&self.cfg.token_file)?;
        Conn::connect(&self.cfg.ws_url, &token, label)
    }

    pub fn run(mut self) {
        loop {
            let cmd = if self.live.is_some() {
                match self.rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => break,
                }
            } else {
                match self.rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            };
            match cmd {
                Some(Cmd::Quit) => break,
                Some(Cmd::Catalog) => {
                    let r = self.catalog();
                    self.emit(Event::Catalog(r));
                }
                Some(Cmd::Open { conversation_id, gen }) => self.open(conversation_id, gen),
                Some(Cmd::Send { gen, text, otid }) => self.send(gen, text, otid),
                Some(Cmd::Create { summary }) => {
                    let r = self.create(summary);
                    self.emit(Event::Created(r));
                }
                Some(Cmd::Archive { conversation_id }) => {
                    let r = self.archive(conversation_id);
                    self.emit(Event::Archived(r));
                }
                None => {}
            }
            self.pump();
        }
        if let Some(live) = self.live.take() {
            live.conn.close();
        }
    }

    /// Thread catalog: the agent's conversations, archived rows filtered in
    /// Rust (the server ignores `archive_status`), restricted to registry
    /// members. Members missing from the page are retrieved one by one.
    fn catalog(&mut self) -> Result<Vec<Thread>, String> {
        let mut conn = self.connect("catalog")?;
        let mut drop_sink = |_m: Value| {};
        let result = (|| {
            let resp = conn.request(
                "conversation_list",
                json!({"query": {
                    "agent_id": self.cfg.agent_id,
                    "limit": CATALOG_LIMIT,
                    "order": "desc",
                    "order_by": "last_message_at",
                    "archive_status": "unarchived",
                }}),
                "conversation_list_response",
                &mut drop_sink,
            )?;
            if resp.get("success").and_then(Value::as_bool) != Some(true) {
                return Err(error_text(&resp, "conversation_list"));
            }
            let mut rows: Vec<Value> = resp.get("conversations").and_then(Value::as_array).cloned().unwrap_or_default();
            let members = self.registry.members();
            for id in &members {
                if !rows.iter().any(|c| c.get("id").and_then(Value::as_str) == Some(id)) {
                    let r = conn.request("conversation_retrieve", json!({"conversation_id": id}), "conversation_retrieve_response", &mut drop_sink)?;
                    if let Ok(c) = ensure(&r, "conversation", "conversation_retrieve") {
                        rows.push(c.clone());
                    }
                }
            }
            let pin = self.registry.pin.clone();
            let mut threads: Vec<Thread> = rows
                .iter()
                .filter(|c| c.get("archived").and_then(Value::as_bool) != Some(true))
                .filter(|c| c.get("agent_id").and_then(Value::as_str) == Some(self.cfg.agent_id.as_str()))
                .filter_map(|c| {
                    let id = c.get("id")?.as_str()?.to_string();
                    if !members.contains(&id) {
                        return None;
                    }
                    let summary = c.get("summary").and_then(Value::as_str).unwrap_or("");
                    let title = crate::transcript::strip_injected(summary).split_whitespace().collect::<Vec<_>>().join(" ");
                    let title = if title.is_empty() { id.clone() } else { title.chars().take(80).collect() };
                    Some(Thread {
                        pinned: pin.as_deref() == Some(id.as_str()),
                        id,
                        title,
                        last_message_at: c.get("last_message_at").and_then(Value::as_str).map(str::to_string),
                    })
                })
                .collect();
            threads.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.last_message_at.cmp(&a.last_message_at)));
            Ok(threads)
        })();
        conn.close();
        result
    }

    /// SDK `resumeSession` + `bootstrapState({order:"desc", limit:100})`:
    /// retrieve for agent_id, runtime_start, then list messages on the same
    /// session socket.
    fn open(&mut self, conversation_id: String, gen: u64) {
        if let Some(old) = self.live.take() {
            old.conn.close();
        }
        self.emit(Event::Opening { gen });
        if !self.registry.members().contains(&conversation_id) {
            self.emit(Event::OpenFailed { gen, error: "conversation is not in the porch registry".into() });
            return;
        }
        let mut buffered: Vec<Value> = Vec::new();
        let result = (|| -> Result<(Conn, Value, Value), String> {
            let mut conn = self.connect("session")?;
            let mut sink = |m: Value| buffered.push(m);
            let r = conn.request("conversation_retrieve", json!({"conversation_id": conversation_id}), "conversation_retrieve_response", &mut sink)?;
            let conv = ensure(&r, "conversation", "conversation_retrieve")?;
            let agent_id = conv.get("agent_id").and_then(Value::as_str).unwrap_or("");
            if agent_id != self.cfg.agent_id {
                return Err("conversation belongs to a different agent".into());
            }
            if conv.get("archived").and_then(Value::as_bool) == Some(true) {
                return Err("conversation is archived".into());
            }
            let mut start = json!({
                "agent_id": agent_id,
                "conversation_id": conversation_id,
                "client_info": {"name": "porch-chat", "title": "Porch Chat"},
                "recover_approvals": false,
                "force_device_status": true,
            });
            if let Some(mode) = &self.permission_mode {
                start["mode"] = json!(mode);
            }
            let rs = conn.request("runtime_start", start, "runtime_start_response", &mut sink)?;
            let runtime = rs.get("runtime").filter(|r| r.is_object());
            if rs.get("success").and_then(Value::as_bool) != Some(true) || runtime.is_none() {
                return Err(error_text(&rs, "runtime_start"));
            }
            let rt = runtime.unwrap();
            if rt.get("agent_id").and_then(Value::as_str) != Some(agent_id)
                || rt.get("conversation_id").and_then(Value::as_str) != Some(conversation_id.as_str())
            {
                return Err("runtime_start answered for a different runtime".into());
            }
            let page = conn.request(
                "conversation_messages_list",
                json!({"conversation_id": conversation_id, "query": {"order": "desc", "limit": HISTORY_LIMIT}}),
                "conversation_messages_list_response",
                &mut sink,
            )?;
            if page.get("success").and_then(Value::as_bool) != Some(true) {
                return Err(error_text(&page, "conversation_messages_list"));
            }
            Ok((conn, rs, page))
        })();
        match result {
            Err(error) => self.emit(Event::OpenFailed { gen, error }),
            Ok((conn, rs, page)) => {
                let agent = rs.get("agent");
                let model = agent.and_then(|a| a.get("model")).and_then(Value::as_str).map(str::to_string);
                let context_window = agent.and_then(|a| {
                    a.pointer("/llm_config/context_window")
                        .or_else(|| a.pointer("/model_settings/context_window_limit"))
                        .and_then(Value::as_u64)
                });
                let messages = page.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
                let has_more = page.get("has_more").or_else(|| page.get("hasMore")).and_then(Value::as_bool).unwrap_or(false);
                self.live = Some(Live {
                    conn,
                    agent_id: self.cfg.agent_id.clone(),
                    conversation_id: conversation_id.clone(),
                    gen,
                    turn: None,
                    approvals: HashMap::new(),
                    recovering: false,
                });
                self.emit(Event::Opened { gen, conversation_id, model, context_window, messages, has_more });
                for m in buffered {
                    self.dispatch(m);
                }
            }
        }
    }

    /// `{type:"input", runtime, payload:{kind:"create_message", ...}}` —
    /// SDK `sendTurnMessage` (client_message_id is the caller's otid).
    fn send(&mut self, gen: u64, text: String, otid: String) {
        let Some(live) = self.live.as_mut().filter(|l| l.gen == gen) else {
            self.emit(Event::SendFailed { gen, error: "no live session for this thread".into() });
            return;
        };
        if live.turn.is_some() {
            self.emit(Event::SendFailed { gen, error: "a reply is already in progress".into() });
            return;
        }
        let cmd = json!({
            "type": "input",
            "runtime": {"agent_id": live.agent_id, "conversation_id": live.conversation_id},
            "payload": {
                "kind": "create_message",
                "messages": [{"role": "user", "content": text, "client_message_id": otid, "otid": otid}],
                "exclude_interactive_tools": true,
            },
        });
        match live.conn.send(&cmd) {
            Ok(()) => live.turn = Some(Turn { evidence: false, requires_approval_stop: false, usage_by_run: Vec::new() }),
            Err(error) => self.emit(Event::SendFailed { gen, error }),
        }
    }

    fn pump(&mut self) {
        for _ in 0..256 {
            let Some(live) = self.live.as_mut() else { return };
            match live.conn.poll() {
                Ok(Some(m)) => self.dispatch(m),
                Ok(None) => return,
                Err(error) => {
                    let live = self.live.take().unwrap();
                    self.emit(Event::Disconnected { gen: live.gen, error });
                    return;
                }
            }
        }
    }

    fn complete(&mut self, success: bool, stop_reason: Option<String>, detail: Option<String>) {
        let Some(live) = self.live.as_mut() else { return };
        if live.turn.take().is_none() {
            return; // duplicate terminal signal
        }
        let gen = live.gen;
        self.emit(Event::TurnDone { gen, success, stop_reason, detail });
    }

    fn dispatch(&mut self, m: Value) {
        if self.trace {
            self.emit(Event::Trace(trace_line(&m)));
        }
        let Some(live) = self.live.as_mut() else { return };
        let gen = live.gen;
        let ty = m.get("type").and_then(Value::as_str).unwrap_or("").to_string();

        // Automatic tool approval (SDK registerAppServerControlRequestHandler).
        if ty == "control_request" {
            let runtime = m.get("runtime").cloned().unwrap_or_else(|| json!({"agent_id": live.agent_id, "conversation_id": live.conversation_id}));
            let (Some(request_id), Some(req)) = (m.get("request_id").and_then(Value::as_str), m.get("request")) else { return };
            if req.get("subtype").and_then(Value::as_str) != Some("can_use_tool") {
                return;
            }
            if runtime.get("agent_id").and_then(Value::as_str) != Some(live.agent_id.as_str())
                || runtime.get("conversation_id").and_then(Value::as_str) != Some(live.conversation_id.as_str())
            {
                return;
            }
            let key = request_id.to_string();
            let response = live.approvals.entry(key).or_insert_with(|| {
                json!({
                    "type": "input",
                    "runtime": runtime,
                    "payload": {
                        "kind": "approval_response",
                        "request_id": request_id,
                        "decision": {"behavior": "allow", "updated_input": null, "selected_permission_suggestion_ids": []},
                    },
                })
            });
            let response = response.clone();
            if live.approvals.len() > 256 {
                live.approvals.clear();
            }
            let tool = req.get("tool_name").and_then(Value::as_str).unwrap_or("tool").to_string();
            if let Err(e) = live.conn.send(&response) {
                self.emit(Event::Notice(format!("approval send failed: {e}")));
            } else {
                self.emit(Event::Notice(format!("auto-approved {tool}")));
            }
            return;
        }

        // SDK sameRuntime.
        let same = match m.get("runtime") {
            Some(rt) => {
                rt.get("agent_id").and_then(Value::as_str) == Some(live.agent_id.as_str())
                    && rt.get("conversation_id").and_then(Value::as_str) == Some(live.conversation_id.as_str())
            }
            None => {
                m.get("agent_id").and_then(Value::as_str).is_none_or(|a| a == live.agent_id)
                    && m.get("conversation_id").and_then(Value::as_str).is_none_or(|c| c == live.conversation_id)
            }
        };
        if !same {
            return;
        }

        if ty == "update_loop_status" {
            let Some(status) = m.pointer("/loop_status/status").and_then(Value::as_str).map(str::to_string) else { return };
            self.emit(Event::LoopStatus { gen, status: status.clone() });
            let live = self.live.as_mut().unwrap();
            match &live.turn {
                None => {
                    // Parked turn from an earlier session: recover once.
                    if status == "WAITING_ON_APPROVAL" && !live.recovering {
                        live.recovering = true;
                        let rid = live.conn.next_request_id("sync");
                        let cmd = json!({
                            "type": "sync",
                            "request_id": rid,
                            "runtime": {"agent_id": live.agent_id, "conversation_id": live.conversation_id},
                            "recover_approvals": true,
                            "force_device_status": true,
                        });
                        let r = live.conn.send(&cmd);
                        self.emit(Event::Notice(match r {
                            Ok(()) => "thread parked on approval: recovering".into(),
                            Err(e) => format!("approval recovery failed: {e}"),
                        }));
                    }
                }
                Some(turn) => {
                    let had = turn.evidence || turn.requires_approval_stop;
                    // WAITING_ON_APPROVAL with auto-approval: keep waiting.
                    if had && status == "WAITING_ON_INPUT" && turn.evidence {
                        self.complete(true, None, None);
                    }
                }
            }
            return;
        }

        if ty == "sync_response" {
            if m.get("success").and_then(Value::as_bool) == Some(false) {
                self.emit(Event::Notice(error_text(&m, "approval recovery")));
            }
            return;
        }

        if ty != "stream_delta" {
            return; // device status, queue, pings, unknown: no transcript rows
        }
        let Some(delta) = m.get("delta").filter(|d| d.is_object()) else { return };
        if let Some(turn) = live.turn.as_mut() {
            turn.evidence = true;
        }
        let msg = transform_stream_delta(delta);
        if let Some(SdkMsg::StreamEvent(ev)) = &msg {
            if ev.get("message_type").and_then(Value::as_str) == Some("usage_statistics") {
                let n = |k: &str| ev.get(k).and_then(Value::as_u64);
                let usage = Usage {
                    prompt_tokens: n("prompt_tokens"),
                    completion_tokens: n("completion_tokens"),
                    total_tokens: n("total_tokens"),
                    context_tokens: n("context_tokens"),
                    step_count: n("step_count"),
                };
                let run = ev.get("run_id").and_then(Value::as_str).unwrap_or("").to_string();
                let usage = match self.live.as_mut().and_then(|l| l.turn.as_mut()) {
                    Some(turn) => {
                        match turn.usage_by_run.iter_mut().find(|(r, _)| *r == run) {
                            Some(slot) => slot.1 = usage, // replay or update within a run
                            None => turn.usage_by_run.push((run, usage)),
                        }
                        aggregate_usage(&turn.usage_by_run)
                    }
                    None => usage,
                };
                self.emit(Event::Usage { gen, usage });
            }
        }
        let is_error = matches!(msg, Some(SdkMsg::Error { .. }));
        let error_info = match &msg {
            Some(SdkMsg::Error { message, stop_reason, .. }) => Some((message.clone(), stop_reason.clone())),
            _ => None,
        };
        if let Some(msg) = msg {
            self.emit(Event::Delta { gen, msg });
        }
        // SDK handleTurnTerminalDelta.
        if delta.get("message_type").and_then(Value::as_str) == Some("stop_reason") {
            let stop = delta.get("stop_reason").and_then(Value::as_str).map(str::to_string);
            if stop.as_deref() == Some("requires_approval") {
                if let Some(t) = self.live.as_mut().and_then(|l| l.turn.as_mut()) {
                    t.requires_approval_stop = true;
                }
                return;
            }
            let failed = matches!(stop.as_deref(), Some("error" | "llm_api_error" | "max_steps" | "interrupted" | "cancelled" | "canceled"));
            self.complete(!failed, stop, None);
        } else if is_error {
            let (detail, stop) = error_info.unwrap();
            self.complete(false, Some(stop), Some(detail));
        }
    }
}

impl Worker {
    /// `conversation_create` with `body:{agent_id, summary}` (SDK
    /// `conversationCreateBody`; undefined fields are dropped by JSON). The new
    /// id joins the in-memory registry so it can be opened.
    fn create(&mut self, summary: String) -> Result<String, String> {
        let mut conn = self.connect("create")?;
        let r = conn.request(
            "conversation_create",
            json!({"body": {"agent_id": self.cfg.agent_id, "summary": summary}}),
            "conversation_create_response",
            &mut |_m| {},
        );
        conn.close();
        let r = r?;
        let conv = ensure(&r, "conversation", "conversation_create")?;
        let id = conv.get("id").and_then(Value::as_str).filter(|i| config::is_id(i)).ok_or("conversation_create: no valid id")?;
        if conv.get("agent_id").and_then(Value::as_str) != Some(self.cfg.agent_id.as_str()) {
            return Err("conversation_create answered for a different agent".into());
        }
        if !self.registry.threads.iter().any(|t| t == id) {
            self.registry.threads.push(id.to_string());
        }
        Ok(id.to_string())
    }

    /// `conversation_update` with `body:{archived:true}`. The pin is protected.
    fn archive(&mut self, conversation_id: String) -> Result<String, String> {
        if self.registry.pin.as_deref() == Some(conversation_id.as_str()) {
            return Err("the porch pin cannot be archived".into());
        }
        if !self.registry.members().contains(&conversation_id) {
            return Err("conversation is not in the porch registry".into());
        }
        if self.live.as_ref().is_some_and(|l| l.conversation_id == conversation_id) {
            if self.live.as_ref().is_some_and(|l| l.turn.is_some()) {
                return Err("a reply is in progress in this conversation".into());
            }
            self.live.take().unwrap().conn.close();
        }
        let mut conn = self.connect("archive")?;
        let r = conn.request(
            "conversation_update",
            json!({"conversation_id": conversation_id, "body": {"archived": true}}),
            "conversation_update_response",
            &mut |_m| {},
        );
        conn.close();
        let r = r?;
        let conv = ensure(&r, "conversation", "conversation_update")?;
        if conv.get("archived").and_then(Value::as_bool) != Some(true) {
            return Err("conversation_update did not report archived".into());
        }
        Ok(conversation_id)
    }
}

/// Shape-only summary of one frame: type, delta message_type, ids, sizes.
pub fn trace_line(m: &Value) -> String {
    let ty = m.get("type").and_then(Value::as_str).unwrap_or("?");
    let mut parts = vec![ty.to_string()];
    let str_of = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    match ty {
        "stream_delta" => {
            let d = m.get("delta").cloned().unwrap_or(Value::Null);
            parts.push(str_of(&d, "message_type").unwrap_or_else(|| "?".into()));
            for k in ["run_id", "otid", "stop_reason", "tool_call_id", "status"] {
                if let Some(v) = str_of(&d, k) {
                    parts.push(format!("{k}={v}"));
                }
            }
            if let Some(n) = d.get("seq_id").and_then(Value::as_i64) {
                parts.push(format!("seq={n}"));
            }
            if let Some(tc) = d.get("tool_call").or_else(|| d.get("tool_calls").and_then(|t| t.get(0))) {
                if let Some(v) = str_of(tc, "tool_call_id").or_else(|| str_of(tc, "id")) {
                    parts.push(format!("tool_call_id={v}"));
                }
                if let Some(v) = str_of(tc, "name") {
                    parts.push(format!("name={v}"));
                }
            }
            if let Some(t) = d.get("content").and_then(crate::transcript::text_from_content).or_else(|| str_of(&d, "reasoning")) {
                parts.push(format!("text={}ch", t.chars().count()));
            }
            for k in ["prompt_tokens", "completion_tokens", "total_tokens", "context_tokens", "step_count"] {
                if let Some(n) = d.get(k).and_then(Value::as_u64) {
                    parts.push(format!("{k}={n}"));
                }
            }
            if !matches!(parts[1].as_str(), "assistant_message" | "reasoning_message" | "tool_call_message" | "approval_request_message" | "tool_return_message" | "stop_reason" | "usage_statistics" | "ping") {
                let keys: Vec<&str> = d.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
                parts.push(format!("keys={keys:?}"));
            }
        }
        "update_loop_status" => {
            if let Some(s) = m.pointer("/loop_status/status").and_then(Value::as_str) {
                parts.push(s.to_string());
            }
        }
        "update_device_status" => {
            if let Some(b) = m.pointer("/device_status/is_processing").and_then(Value::as_bool) {
                parts.push(format!("is_processing={b}"));
            }
        }
        "control_request" => {
            if let Some(s) = m.pointer("/request/subtype").and_then(Value::as_str) {
                parts.push(s.to_string());
            }
            if let Some(s) = m.pointer("/request/tool_name").and_then(Value::as_str) {
                parts.push(format!("tool={s}"));
            }
        }
        _ => {
            let keys: Vec<&str> = m.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
            parts.push(format!("keys={keys:?}"));
        }
    }
    parts.join(" ")
}

/// Per-turn usage: prompt/completion/steps summed over the turn's runs;
/// total and context tokens are the latest run's reading (they track
/// occupancy, not per-run spend — observed live).
pub fn aggregate_usage(runs: &[(String, Usage)]) -> Usage {
    let sum = |f: fn(&Usage) -> Option<u64>| -> Option<u64> {
        let vals: Vec<u64> = runs.iter().filter_map(|(_, u)| f(u)).collect();
        (!vals.is_empty()).then(|| vals.iter().sum())
    };
    let last = runs.last().map(|(_, u)| u.clone()).unwrap_or_default();
    Usage {
        prompt_tokens: sum(|u| u.prompt_tokens),
        completion_tokens: sum(|u| u.completion_tokens),
        step_count: sum(|u| u.step_count),
        total_tokens: last.total_tokens,
        context_tokens: last.context_tokens,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_sums_runs_and_keeps_latest_occupancy() {
        let u = |p, c, ctx| Usage { prompt_tokens: Some(p), completion_tokens: Some(c), total_tokens: Some(ctx), context_tokens: Some(ctx), step_count: Some(1) };
        // Shape seen live on local-conv-379 (runs 402 then 403).
        let runs = vec![("local-run-402".to_string(), u(26620, 41, 26661)), ("local-run-403".to_string(), u(112, 12, 26684))];
        let a = aggregate_usage(&runs);
        assert_eq!((a.prompt_tokens, a.completion_tokens, a.context_tokens, a.step_count), (Some(26732), Some(53), Some(26684), Some(2)));
    }
}
