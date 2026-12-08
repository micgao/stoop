//! The worker owns every socket. The UI sends typed commands; the worker
//! sends typed events back. One live session (the selected conversation) at a
//! time; management reads use a short-lived socket, closed after use.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::approval::{Approvals, Handled};
use crate::config::{self, Config};
use crate::lease::{Lease, LeaseError};
use crate::state::{parse_iso_utc_ms, LocalState, PendingCreate, Registry};
use crate::transcript::{transform_stream_delta, SdkMsg};
use crate::transport::{ensure, error_text, Conn};

pub const HISTORY_LIMIT: u64 = 100;
const CATALOG_LIMIT: u64 = 100;

/// One request on the catalog socket waits at most this long.
#[cfg(not(test))]
pub const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(test)]
pub const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_millis(1000);
/// A whole catalog fetch (connect, every page, every retrieve) ends by this;
/// the worker loop is never held longer.
#[cfg(not(test))]
pub const CATALOG_DEADLINE: Duration = Duration::from_secs(30);
#[cfg(test)]
pub const CATALOG_DEADLINE: Duration = Duration::from_millis(2000);

#[derive(Debug)]
pub enum Cmd {
    Catalog,
    Open { conversation_id: String, gen: u64 },
    Send { gen: u64, text: String, otid: String },
    Create { summary: String },
    Archive { conversation_id: String },
    Rename { conversation_id: String, summary: String },
    ResolveCreate { intent: PendingCreate },
    /// Load Older: re-fetch one larger newest-first page (`limit`).
    LoadOlder { gen: u64, limit: u64 },
    /// Stop the running turn (`abort_message`, SDK `AppServerClient.abort`).
    Interrupt { gen: u64 },
    /// Drop the live session (new-thread mode).
    Close,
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
    pub cached_input_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    /// Authoritative per-step cost when the server provides it.
    pub api_cost_usd: Option<f64>,
}

#[derive(Debug)]
pub enum Event {
    Catalog(Result<Vec<Thread>, String>),
    Opening { gen: u64 },
    Opened { gen: u64, conversation_id: String, model: Option<String>, context_window: Option<u64>, messages: Vec<Value>, has_more: bool },
    /// `kept`: the previous connection to this same thread is still live and
    /// now answers to `gen`; the value says whether a turn is running on it.
    OpenFailed { gen: u64, error: String, kept: Option<bool> },
    Delta { gen: u64, msg: SdkMsg },
    Usage { gen: u64, usage: Usage },
    LoopStatus { gen: u64, status: String },
    TurnDone { gen: u64, success: bool, stop_reason: Option<String>, detail: Option<String> },
    SendFailed { gen: u64, error: String },
    Notice(String),
    Disconnected { gen: u64, error: String },
    Created(Result<String, CreateFailure>),
    /// Outcome of resolving an uncertain create: `Some(id)` found, `None` not created.
    CreateResolved(Result<Option<String>, String>),
    Archived(Result<String, String>),
    Renamed(Result<(String, String), String>),
    History { gen: u64, conversation_id: String, limit: u64, result: Result<(Vec<Value>, bool), String> },
    /// One line per live frame (spike tracing only; shapes, not content).
    Trace(String),
}

/// A parked approval is the worker's recovery path, not a running reply: it
/// does not block sending.
pub fn loop_busy(status: &str) -> bool {
    !matches!(status, "WAITING_ON_INPUT" | "WAITING_ON_APPROVAL")
}

struct Turn {
    evidence: bool,
    requires_approval_stop: bool,
    /// The server acknowledged that it aborted this turn.
    aborted: bool,
    /// The loop went idle while an abort was still unacknowledged.
    idle: bool,
}

/// Per-turn usage ledger. One entry per `usage_statistics` step, deduped by
/// `(run_id, seq_id)`; it outlives the turn's terminal signal because the
/// server can drain `usage_statistics` after `stop_reason`, and is reset only
/// by the next send or a thread switch.
#[derive(Default, Debug)]
pub struct TurnUsage {
    steps: Vec<(String, Option<i64>, Usage)>,
}

impl TurnUsage {
    pub fn add(&mut self, run: &str, seq: Option<i64>, u: Usage) {
        if let Some(s) = seq {
            if let Some(slot) = self.steps.iter_mut().find(|(r, q, _)| r == run && *q == Some(s)) {
                slot.2 = u; // replayed frame
                return;
            }
        }
        self.steps.push((run.to_string(), seq, u));
    }

    /// Retry: drop the abandoned attempt's run (or the latest run if the
    /// retry names none).
    pub fn drop_run(&mut self, run: Option<&str>) {
        let target = run.map(str::to_string).or_else(|| self.steps.last().map(|(r, _, _)| r.clone()));
        if let Some(t) = target {
            self.steps.retain(|(r, _, _)| *r != t);
        }
    }

    /// Sums per-step spend (prompt, completion, cache, cost, steps); total and
    /// context are the latest reading (occupancy, observed live).
    pub fn aggregate(&self) -> Usage {
        let us: Vec<&Usage> = self.steps.iter().map(|(_, _, u)| u).collect();
        fn sum(us: &[&Usage], f: fn(&Usage) -> Option<u64>) -> Option<u64> {
            let v: Vec<u64> = us.iter().filter_map(|u| f(u)).collect();
            (!v.is_empty()).then(|| v.iter().sum())
        }
        let cost: Vec<f64> = us.iter().filter_map(|u| u.api_cost_usd).collect();
        let last = us.last().map(|u| (*u).clone()).unwrap_or_default();
        Usage {
            prompt_tokens: sum(&us, |u| u.prompt_tokens),
            completion_tokens: sum(&us, |u| u.completion_tokens),
            cached_input_tokens: sum(&us, |u| u.cached_input_tokens),
            cache_write_tokens: sum(&us, |u| u.cache_write_tokens),
            step_count: (!us.is_empty()).then(|| us.iter().map(|u| u.step_count.unwrap_or(1)).sum()),
            api_cost_usd: (!cost.is_empty()).then(|| cost.iter().sum()),
            total_tokens: last.total_tokens,
            context_tokens: last.context_tokens,
        }
    }
}

pub fn usage_from_delta(ev: &Value) -> Usage {
    let n = |k: &str| ev.get(k).and_then(Value::as_u64);
    Usage {
        prompt_tokens: n("prompt_tokens"),
        completion_tokens: n("completion_tokens"),
        total_tokens: n("total_tokens"),
        context_tokens: n("context_tokens"),
        step_count: n("step_count"),
        cached_input_tokens: n("cached_input_tokens"),
        cache_write_tokens: n("cache_write_tokens"),
        api_cost_usd: ev.get("api_cost_usd").and_then(Value::as_f64),
    }
}

struct Live {
    conn: Conn,
    agent_id: String,
    conversation_id: String,
    gen: u64,
    turn: Option<Turn>,
    usage: Option<TurnUsage>,
    /// Pending approval-recovery `sync` request id.
    recovery: Option<String>,
    recovering: bool,
    /// Cross-instance send lease, held through a turn or a recovery.
    lease: Option<Lease>,
    /// The running turn is one we sent before a reconnect (`turn` is gone).
    owned: bool,
    /// The loop reported activity which has not since settled.
    busy: bool,
    /// An `abort_message` awaiting its response.
    abort: Option<(String, Instant)>,
}

#[derive(Default)]
struct TurnHandoff {
    lease: Option<Lease>,
    owned: bool,
    busy: bool,
}

impl Live {
    fn take_handoff(&mut self) -> TurnHandoff {
        TurnHandoff { lease: self.lease.take(), owned: self.owned || self.turn.is_some(), busy: self.busy }
    }
}

/// How long an unanswered abort may hold back an idle turn's outcome.
const ABORT_ACK_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Worker {
    cfg: Config,
    registry: Registry,
    permission_mode: Option<String>,
    approvals: Arc<Mutex<Approvals>>,
    pub trace: bool,
    rx: Receiver<Cmd>,
    tx: Sender<Event>,
    live: Option<Live>,
    lock_dir: std::path::PathBuf,
    /// Ids the last catalog listed (bound agent, unarchived). Kept apart
    /// from the registry so uncertain-create resolution, which excludes
    /// registry members, is unaffected by a catalog refresh.
    listed: Vec<String>,
}

impl Worker {
    pub fn new(cfg: Config, registry: Registry, permission_mode: Option<String>, rx: Receiver<Cmd>, tx: Sender<Event>) -> Self {
        let lock_dir = crate::lease::lock_dir(&cfg.state_file);
        Worker { cfg, registry, permission_mode, approvals: Arc::default(), trace: false, rx, tx, live: None, lock_dir, listed: Vec::new() }
    }

    fn emit(&self, e: Event) {
        let _ = self.tx.send(e);
    }

    fn connect(&self, label: &str) -> Result<Conn, String> {
        Self::connect_to(&self.cfg, label)
    }

    fn connect_to(cfg: &Config, label: &str) -> Result<Conn, String> {
        // Read the token on every connect; never keep it outside the transport.
        let token = config::read_token(&cfg.token_file)?;
        Conn::connect(&cfg.ws_url, &token, label)
    }

    /// Independent socket I/O must leave the subscribed socket able to answer
    /// pings and process turn events. The worker still owns the live socket.
    fn while_servicing_live<T: Send>(
        &mut self,
        task: impl FnOnce() -> T + Send,
        mut on_disconnect: impl FnMut(TurnHandoff),
    ) -> T {
        if self.live.is_none() {
            return task();
        }
        std::thread::scope(|scope| {
            let request = scope.spawn(task);
            while self.live.is_some() && !request.is_finished() {
                if let Some(handoff) = self.pump() {
                    on_disconnect(handoff);
                }
            }
            request.join().expect("App Server request thread panicked")
        })
    }

    /// Open, rename, and archive targets: registry members (pin, threads this
    /// client created) or a thread the last catalog listed.
    fn is_member(&self, id: &str) -> bool {
        self.registry.members().iter().chain(&self.listed).any(|m| m == id)
    }

    fn approval_notice(&self, h: &Handled) {
        let verb = if h.allowed { "auto-approved" } else { "denied" };
        let replay = if h.replay { " (replayed)" } else { "" };
        self.emit(Event::Notice(format!("{verb} {}{replay}", h.tool)));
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
                Some(Cmd::Close) => {
                    if let Some(live) = self.live.take() {
                        live.conn.close();
                    }
                }
                Some(Cmd::Catalog) => {
                    let r = self.catalog();
                    self.emit(Event::Catalog(r));
                }
                Some(Cmd::Open { conversation_id, gen }) => self.open(conversation_id, gen),
                Some(Cmd::Send { gen, text, otid }) => self.send(gen, text, otid),
                Some(Cmd::Interrupt { gen }) => self.interrupt(gen),
                Some(Cmd::Create { summary }) => {
                    let r = self.create(summary);
                    self.emit(Event::Created(r));
                }
                Some(Cmd::ResolveCreate { intent }) => {
                    let r = self.resolve_create(intent);
                    self.emit(Event::CreateResolved(r));
                }
                Some(Cmd::Rename { conversation_id, summary }) => {
                    let r = self.rename(conversation_id, summary);
                    self.emit(Event::Renamed(r));
                }
                Some(Cmd::LoadOlder { gen, limit }) => self.load_older(gen, limit),
                Some(Cmd::Archive { conversation_id }) => {
                    let r = self.archive(conversation_id);
                    self.emit(Event::Archived(r));
                }
                None => {}
            }
            drop(self.pump());
        }
        if let Some(live) = self.live.take() {
            live.conn.close();
        }
    }

    /// Thread catalog: every unarchived conversation of the bound agent,
    /// paged and filtered in Rust (the server ignores `archive_status`).
    /// Registry members (the pin, threads this client created) missing from
    /// the pages are retrieved one by one. Listed ids are remembered so open,
    /// rename, and archive accept what the list shows; open still re-validates
    /// agent and archive state on retrieve.
    ///
    /// Bounded by `CATALOG_DEADLINE`: the fetch runs on a detached thread
    /// (not a scoped one, which would have to be joined), so a server that
    /// accepts and never answers costs the worker loop the deadline and no
    /// more. A late result is dropped; its socket ends at the same deadline.
    fn catalog(&mut self) -> Result<Vec<Thread>, String> {
        let cfg = self.cfg.clone();
        let registry = self.registry.clone();
        let deadline = Instant::now() + CATALOG_DEADLINE;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(Self::fetch_catalog(&cfg, &registry, deadline));
        });
        let gone = || "the thread list fetch stopped unexpectedly".to_string();
        let r = loop {
            if self.live.is_some() {
                match rx.try_recv() {
                    Ok(r) => break r,
                    Err(TryRecvError::Disconnected) => break Err(gone()),
                    Err(TryRecvError::Empty) if Instant::now() >= deadline => break Err(catalog_timeout()),
                    // Keep the subscribed socket answering pings meanwhile.
                    Err(TryRecvError::Empty) => drop(self.pump()),
                }
            } else {
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(200))) {
                    Ok(r) => break r,
                    Err(RecvTimeoutError::Disconnected) => break Err(gone()),
                    Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => break Err(catalog_timeout()),
                    Err(RecvTimeoutError::Timeout) => {}
                }
            }
        };
        // What the list just showed: open, rename, and archive accept these
        // even when they are not registry members.
        if let Ok(threads) = &r {
            self.listed = threads.iter().map(|t| t.id.clone()).collect();
        }
        r
    }

    fn fetch_catalog(cfg: &Config, registry: &Registry, deadline: Instant) -> Result<Vec<Thread>, String> {
        let mut conn = Self::connect_to(cfg, "catalog")?;
        conn.set_request_timeout(CATALOG_REQUEST_TIMEOUT);
        conn.set_deadline(deadline);
        let mut drop_sink = |_m: Value| -> Option<Value> { None };
        let result = (|| {
            let (mut rows, _pages) = list_agent_catalog(&mut conn, &cfg.agent_id, &mut drop_sink)?;
            for id in &registry.members() {
                if !rows.iter().any(|c| c.get("id").and_then(Value::as_str) == Some(id)) {
                    let r = conn.request("conversation_retrieve", json!({"conversation_id": id}), "conversation_retrieve_response", &mut drop_sink)?;
                    if let Ok(c) = ensure(&r, "conversation", "conversation_retrieve") {
                        rows.push(c.clone());
                    }
                }
            }
            let rows = filter_catalog_rows(&rows, &cfg.agent_id);
            Ok(catalog_threads(&rows, registry.pin.as_deref()))
        })();
        conn.close();
        // A request cut short by the shared deadline says so, not just "timed out after 0.4s".
        result.map_err(|e| if Instant::now() >= deadline { format!("{} ({e})", catalog_timeout()) } else { e })
    }

    /// SDK `resumeSession` + `bootstrapState({order:"desc", limit:100})`:
    /// retrieve for agent_id, runtime_start, then list messages on the same
    /// session socket.
    fn open(&mut self, conversation_id: String, gen: u64) {
        // Make before break: the server cancels a running turn when its last
        // subscribed connection closes, and fails it over to another
        // subscriber otherwise (letta-code cleanupListenerConnection). So a
        // reconnect to the same thread keeps the old socket until the new one
        // has subscribed (runtime_start).
        if self.live.as_ref().is_some_and(|o| o.conversation_id != conversation_id) {
            self.live.take().unwrap().conn.close();
        }
        self.emit(Event::Opening { gen });
        if !self.is_member(&conversation_id) {
            self.open_failed(gen, "conversation is not in the porch catalog".into());
            return;
        }
        let mut buffered: Vec<Value> = Vec::new();
        let mut handled: Vec<Handled> = Vec::new();
        let approvals = Arc::clone(&self.approvals);
        let cfg = self.cfg.clone();
        let mode = self.permission_mode.clone();
        let mut disconnected = TurnHandoff::default();
        let result = self.while_servicing_live(|| -> Result<(Conn, Value, Value), String> {
            let mut conn = Self::connect_to(&cfg, "session")?;
            // The control handler is live from the first frame: approvals that
            // arrive during retrieve / runtime_start / history are answered at
            // once, not after the history page.
            let mut sink = |m: Value| -> Option<Value> {
                if let Some(h) = approvals.lock().unwrap().handle(&m, (&cfg.agent_id, &conversation_id), mode.as_deref()) {
                    let reply = h.response.clone();
                    handled.push(h);
                    return Some(reply);
                }
                buffered.push(m);
                None
            };
            let r = conn.request("conversation_retrieve", json!({"conversation_id": conversation_id}), "conversation_retrieve_response", &mut sink)?;
            let conv = ensure(&r, "conversation", "conversation_retrieve")?;
            let agent_id = conv.get("agent_id").and_then(Value::as_str).unwrap_or("");
            if agent_id != cfg.agent_id {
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
            if let Some(mode) = &mode {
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
        }, |handoff| disconnected = handoff);
        for h in &handled {
            self.approval_notice(h);
        }
        // A turn still running keeps this copy's send lease across the swap;
        // it is released when the server reports the thread idle.
        match result {
            Err(error) => {
                drop(disconnected);
                self.open_failed(gen, error);
            }
            Ok((conn, rs, page)) => {
                // Carry ownership through any number of reconnects: after the
                // first one there is no `turn` left to infer it from.
                let TurnHandoff { lease, owned, busy } = match self.live.take() {
                    Some(mut old) => {
                        let handoff = old.take_handoff();
                        old.conn.close();
                        handoff
                    }
                    None => disconnected,
                };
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
                    usage: None,
                    recovery: None,
                    recovering: false,
                    lease,
                    owned,
                    busy,
                    abort: None,
                });
                self.emit(Event::Opened { gen, conversation_id, model, context_window, messages, has_more });
                for m in buffered {
                    self.dispatch(m);
                }
            }
        }
    }

    /// A failed reconnect must not cost the running turn: the old socket may be
    /// its last subscriber, so it stays, answering to the new generation.
    fn open_failed(&mut self, gen: u64, error: String) {
        let kept = self.live.as_mut().map(|old| {
            old.gen = gen;
            old.turn.is_some() || old.owned || old.busy
        });
        self.emit(Event::OpenFailed { gen, error, kept });
    }

    /// `{type:"input", runtime, payload:{kind:"create_message", ...}}` —
    /// SDK `sendTurnMessage` (client_message_id is the caller's otid).
    fn send(&mut self, gen: u64, text: String, otid: String) {
        let Some(live) = self.live.as_mut().filter(|l| l.gen == gen) else {
            self.emit(Event::SendFailed { gen, error: "no live session for this thread".into() });
            return;
        };
        if live.turn.is_some() || live.owned || live.busy {
            self.emit(Event::SendFailed { gen, error: "a reply is already in progress".into() });
            return;
        }
        // One live doorway: take this conversation's lease (or keep the one a
        // recovery holds) before writing anything.
        if live.lease.is_none() {
            match crate::lease::acquire(&self.lock_dir, &live.conversation_id) {
                Ok(l) => live.lease = Some(l),
                Err(e) => {
                    let error = e.to_string();
                    self.emit(Event::SendFailed { gen, error });
                    return;
                }
            }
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
            Ok(()) => {
                live.turn = Some(Turn { evidence: false, requires_approval_stop: false, aborted: false, idle: false });
                live.usage = Some(TurnUsage::default());
                live.recovering = false;
                live.owned = false;
                live.abort = None;
            }
            Err(error) => {
                // Drop the socket without flushing: a half-written frame must
                // not complete later, after the draft went back to the user.
                self.live = None;
                self.emit(Event::SendFailed { gen, error: error.clone() });
                self.emit(Event::Disconnected { gen, error });
            }
        }
    }

    fn interrupt(&mut self, gen: u64) {
        let Some(live) = self.live.as_mut().filter(|l| l.gen == gen) else { return };
        if live.turn.is_none() && !live.owned {
            self.emit(Event::Notice("no reply of ours is running to stop".into()));
            return;
        }
        if live.abort.is_some() {
            return; // one at a time: its answer is still to come
        }
        let rid = live.conn.next_request_id("abort");
        let cmd = json!({
            "type": "abort_message",
            "request_id": rid,
            "runtime": {"agent_id": live.agent_id, "conversation_id": live.conversation_id},
        });
        match live.conn.send(&cmd) {
            Ok(()) => live.abort = Some((rid, Instant::now())),
            Err(e) => self.emit(Event::Notice(format!("could not stop the reply: {e}"))),
        }
    }

    /// Settle a turn whose idle status arrived while an abort was pending.
    fn abort_answered(&mut self, aborted: bool) {
        let Some(live) = self.live.as_mut() else { return };
        live.abort = None;
        let Some(t) = live.turn.as_mut() else { return };
        t.aborted = aborted;
        if t.idle {
            self.idle();
        }
    }

    /// SDK handleLoopStatusMessage: the loop is idle, so the turn is over.
    fn idle(&mut self) {
        let aborted = self.live.as_ref().and_then(|l| l.turn.as_ref()).is_some_and(|t| t.aborted);
        self.complete(!aborted, aborted.then(|| "interrupted".into()), None);
    }

    fn pump(&mut self) -> Option<TurnHandoff> {
        if self.live.as_ref().and_then(|l| l.abort.as_ref()).is_some_and(|(_, at)| at.elapsed() > ABORT_ACK_TIMEOUT) {
            self.emit(Event::Notice("the server did not answer the stop request".into()));
            self.abort_answered(false);
        }
        for _ in 0..256 {
            let live = self.live.as_mut()?;
            match live.conn.poll() {
                Ok(Some(m)) => self.dispatch(m),
                Ok(None) => return None,
                Err(error) => {
                    let mut dead = self.live.take().unwrap();
                    let gen = dead.gen;
                    let handoff = dead.take_handoff();
                    drop(dead);
                    self.emit(Event::Disconnected { gen, error });
                    return Some(handoff);
                }
            }
        }
        None
    }

    fn complete(&mut self, success: bool, stop_reason: Option<String>, detail: Option<String>) {
        let Some(live) = self.live.as_mut() else { return };
        if live.turn.take().is_none() {
            return; // duplicate terminal signal
        }
        live.abort = None;
        // The terminal frame can precede the next loop-status broadcast.
        live.busy = false;
        if live.recovery.is_none() {
            live.lease = None; // release after the turn's final cleanup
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

        if ty == "control_request" {
            let scope = (live.agent_id.clone(), live.conversation_id.clone());
            let Some(h) = self.approvals.lock().unwrap().handle(&m, (&scope.0, &scope.1), self.permission_mode.as_deref()) else { return };
            let live = self.live.as_mut().unwrap();
            if let Err(e) = live.conn.send(&h.response) {
                self.emit(Event::Notice(format!("approval send failed: {e}")));
            } else {
                self.approval_notice(&h);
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
            live.busy = loop_busy(&status);
            match live.turn.as_mut() {
                None => {
                    if status == "WAITING_ON_INPUT" && live.recovery.is_none() {
                        live.lease = None; // a carried-over turn is over
                    }
                    if status == "WAITING_ON_INPUT" {
                        live.owned = false;
                        live.abort = None;
                    }
                    // Parked turn from an earlier session: recover once.
                    if status == "WAITING_ON_APPROVAL" && !live.recovering {
                        live.recovering = true;
                        // Never drive approvals while another copy owns the send.
                        if live.lease.is_none() {
                            match crate::lease::acquire(&self.lock_dir, &live.conversation_id) {
                                Ok(l) => live.lease = Some(l),
                                Err(e) => {
                                    let text = format!("thread parked on approval; not recovering: {e}");
                                    self.emit(Event::Notice(text));
                                    return;
                                }
                            }
                        }
                        let rid = live.conn.next_request_id("sync");
                        let cmd = json!({
                            "type": "sync",
                            "request_id": rid,
                            "runtime": {"agent_id": live.agent_id, "conversation_id": live.conversation_id},
                            "recover_approvals": true,
                            "force_device_status": true,
                        });
                        match live.conn.send(&cmd) {
                            Ok(()) => {
                                live.recovery = Some(rid);
                                self.emit(Event::Notice("thread parked on approval: recovering".into()));
                            }
                            Err(e) => {
                                live.recovering = false; // a later park may retry
                                if !live.owned {
                                    live.lease = None;
                                }
                                self.emit(Event::Notice(format!("approval recovery failed: {e}")));
                            }
                        }
                    }
                }
                Some(turn) => {
                    // WAITING_ON_APPROVAL: keep waiting for the approval path.
                    if status == "WAITING_ON_INPUT" && turn.evidence {
                        if live.abort.is_some() {
                            turn.idle = true; // the abort's answer says which it was
                        } else {
                            self.idle();
                        }
                    }
                }
            }
            return;
        }

        if ty == "abort_message_response" {
            let rid = m.get("request_id").and_then(Value::as_str);
            if rid.is_none() || live.abort.as_ref().map(|(r, _)| r.as_str()) != rid {
                return; // an earlier turn's abort
            }
            if m.get("success").and_then(Value::as_bool) != Some(true) {
                let text = error_text(&m, "stop");
                self.emit(Event::Notice(text));
            } else if m.get("aborted").and_then(Value::as_bool) != Some(true) {
                self.emit(Event::Notice("nothing was running to stop".into()));
            }
            let ok = |k: &str| m.get(k).and_then(Value::as_bool) == Some(true);
            self.abort_answered(ok("success") && ok("aborted"));
            return;
        }

        if ty == "sync_response" {
            let rid = m.get("request_id").and_then(Value::as_str);
            if rid.is_none() || live.recovery.as_deref() != rid {
                return; // not our recovery request
            }
            live.recovery = None;
            if live.turn.is_none() && !live.owned {
                live.lease = None;
            }
            if m.get("success").and_then(Value::as_bool) != Some(true) {
                live.recovering = false;
                let text = error_text(&m, "approval recovery");
                self.emit(Event::Notice(text));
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
        match &msg {
            Some(SdkMsg::StreamEvent(ev)) if ev.get("message_type").and_then(Value::as_str) == Some("usage_statistics") => {
                // Folded into the turn's ledger even after its terminal signal.
                if let Some(ledger) = live.usage.as_mut() {
                    let run = ev.get("run_id").and_then(Value::as_str).unwrap_or("");
                    ledger.add(run, ev.get("seq_id").and_then(Value::as_i64), usage_from_delta(ev));
                    let usage = ledger.aggregate();
                    self.emit(Event::Usage { gen, usage });
                }
            }
            Some(SdkMsg::Retry { run_id, .. }) => {
                if let Some(ledger) = live.usage.as_mut() {
                    ledger.drop_run(run_id.as_deref());
                    let usage = ledger.aggregate();
                    self.emit(Event::Usage { gen, usage });
                }
            }
            _ => {}
        }
        let terminal_error = match &msg {
            Some(SdkMsg::Error { message, stop_reason, terminal: true, .. }) => Some((message.clone(), stop_reason.clone())),
            _ => None,
        };
        if let Some(msg) = msg {
            self.emit(Event::Delta { gen, msg });
        }
        // SDK handleTurnTerminalDelta. A non-terminal loop_error leaves the
        // turn in place for the server's retry.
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
        } else if let Some((detail, stop)) = terminal_error {
            self.complete(false, Some(stop), Some(detail));
        }
    }
}

impl Worker {
    /// `conversation_create` with `body:{agent_id, summary}` (SDK
    /// `conversationCreateBody`). The new id joins the in-memory registry.
    /// A failure is *uncertain* when the request reached the server but no
    /// answer came back: the thread may exist, so the caller must resolve it
    /// through the catalog before creating again.
    fn create(&mut self, summary: String) -> Result<String, CreateFailure> {
        let certain = |error: String| CreateFailure { error, uncertain: false };
        let mut conn = self.connect("create").map_err(certain)?;
        let r = conn.request(
            "conversation_create",
            json!({"body": {"agent_id": self.cfg.agent_id, "summary": summary}}),
            "conversation_create_response",
            &mut |_m| None,
        );
        conn.close();
        let r = r.map_err(|error| {
            let uncertain = !error.starts_with("send failed");
            CreateFailure { error, uncertain }
        })?;
        if r.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(certain(error_text(&r, "conversation_create")));
        }
        let conv = r.get("conversation").filter(|c| c.is_object());
        let id = conv
            .and_then(|c| c.get("id"))
            .and_then(Value::as_str)
            .filter(|i| config::is_id(i))
            .ok_or(CreateFailure { error: "conversation_create: no valid id".into(), uncertain: true })?;
        if conv.and_then(|c| c.get("agent_id")).and_then(Value::as_str) != Some(self.cfg.agent_id.as_str()) {
            return Err(certain("conversation_create answered for a different agent".into()));
        }
        if !self.registry.threads.iter().any(|t| t == id) {
            self.registry.threads.push(id.to_string());
        }
        Ok(id.to_string())
    }

    /// Resolve an uncertain create through the catalog: the agent's newest
    /// conversations, matched against the recorded intent only.
    fn resolve_create(&mut self, intent: PendingCreate) -> Result<Option<String>, String> {
        let mut conn = self.connect("resolve")?;
        let r = conn.request(
            "conversation_list",
            json!({"query": {"agent_id": self.cfg.agent_id, "limit": 100, "order": "desc", "order_by": "created_at"}}),
            "conversation_list_response",
            &mut |_m| None,
        );
        conn.close();
        let r = r?;
        if r.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(error_text(&r, "conversation_list"));
        }
        let rows = r.get("conversations").and_then(Value::as_array).cloned().unwrap_or_default();
        // Other instances' threads are not ours to adopt: neither the ones they
        // registered since we started, nor one they may be creating right now.
        let disk = LocalState::load(&self.cfg.state_file);
        for other in disk.pending_creates.iter().filter(|p| p.id != intent.id && p.title == intent.title) {
            if matches!(crate::lease::acquire(&self.lock_dir, &other.lease_name()), Err(LeaseError::Held)) {
                return Err("another porch-chat is creating a thread with the same title".into());
            }
        }
        let mut members = self.registry.members();
        members.extend(disk.created_conversation_ids);
        let found = resolve_intent(&rows, &self.cfg.agent_id, &members, &intent, crate::state::now_ms())?;
        if let Some(id) = &found {
            if !self.registry.threads.contains(id) {
                self.registry.threads.push(id.clone());
            }
        }
        Ok(found)
    }

    /// `conversation_update` with `body:{archived:true}`. The pin is protected.
    fn archive(&mut self, conversation_id: String) -> Result<String, String> {
        if self.registry.pin.as_deref() == Some(conversation_id.as_str()) {
            return Err("the porch pin cannot be archived".into());
        }
        if !self.is_member(&conversation_id) {
            return Err("conversation is not in the porch catalog".into());
        }
        if self.live.as_ref().is_some_and(|l| l.conversation_id == conversation_id) {
            if self.live.as_ref().is_some_and(|l| l.turn.is_some() || l.owned) {
                return Err("a reply is in progress in this conversation".into());
            }
            self.live.take().unwrap().conn.close();
        }
        let mut conn = self.connect("archive")?;
        let r = conn.request(
            "conversation_update",
            json!({"conversation_id": conversation_id, "body": {"archived": true}}),
            "conversation_update_response",
            &mut |_m| None,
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

#[derive(Debug, Clone, PartialEq)]
pub struct CreateFailure {
    pub error: String,
    pub uncertain: bool,
}

/// Window around the recorded intent in which a created thread can be ours.
const RESOLVE_SKEW_MS: i64 = 10_000;

/// Match an uncertain create against the catalog using only the recorded
/// intent: same agent, unarchived, not already a registry member, exactly the
/// minted title, created inside [intent start - skew, now + skew]. One match
/// is ours; none means it was not created; several is ambiguous and is
/// refused rather than guessed (never adopt by title alone, never the
/// agent's latest).
pub fn resolve_intent(rows: &[Value], agent_id: &str, members: &[String], intent: &PendingCreate, now_ms: i64) -> Result<Option<String>, String> {
    let hits: Vec<String> = rows
        .iter()
        .filter(|c| c.get("agent_id").and_then(Value::as_str) == Some(agent_id))
        .filter(|c| c.get("archived").and_then(Value::as_bool) != Some(true))
        .filter(|c| c.get("summary").and_then(Value::as_str) == Some(intent.title.as_str()))
        .filter(|c| {
            c.get("created_at")
                .and_then(Value::as_str)
                .and_then(parse_iso_utc_ms)
                .is_some_and(|t| t >= intent.started_at_ms - RESOLVE_SKEW_MS && t <= now_ms + RESOLVE_SKEW_MS)
        })
        .filter_map(|c| c.get("id").and_then(Value::as_str).filter(|i| config::is_id(i)).map(str::to_string))
        .filter(|id| !members.contains(id))
        .collect();
    match hits.len() {
        0 => Ok(None),
        1 => Ok(hits.into_iter().next()),
        n => Err(format!("{n} threads match the unresolved creation; not adopting any")),
    }
}

/// The error a catalog fetch ends with when `CATALOG_DEADLINE` passes.
fn catalog_timeout() -> String {
    format!("timed out after {} (whole thread list)", crate::transport::secs(CATALOG_DEADLINE))
}

/// Catalog paging bound: at most this many `conversation_list` pages.
const CATALOG_MAX_PAGES: usize = 10;

/// The catalog filter, applied in Rust because the deployed App Server
/// ignores `archive_status`: keep rows for `agent_id` that are not archived
/// and carry a valid id, first occurrence wins. Order is preserved.
pub fn filter_catalog_rows(rows: &[Value], agent_id: &str) -> Vec<Value> {
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for c in rows {
        let Some(id) = c.get("id").and_then(Value::as_str).filter(|i| config::is_id(i)) else { continue };
        if c.get("archived").and_then(Value::as_bool) == Some(true)
            || c.get("agent_id").and_then(Value::as_str) != Some(agent_id)
            || seen.contains(&id)
        {
            continue;
        }
        seen.push(id);
        out.push(c.clone());
    }
    out
}

/// Every unarchived conversation of the bound agent, newest activity first.
/// Returns the filtered rows and the number of pages fetched.
pub fn list_agent_catalog(conn: &mut Conn, agent_id: &str, sink: &mut dyn FnMut(Value) -> Option<Value>) -> Result<(Vec<Value>, usize), String> {
    let (rows, pages) = page_catalog(|after| {
        let mut query = json!({
            "agent_id": agent_id,
            "limit": CATALOG_LIMIT,
            "order": "desc",
            "order_by": "last_message_at",
            "archive_status": "unarchived",
        });
        if let Some(a) = after {
            query["after"] = json!(a);
        }
        let resp = conn.request("conversation_list", json!({"query": query}), "conversation_list_response", sink)?;
        if resp.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(error_text(&resp, "conversation_list"));
        }
        Ok(resp.get("conversations").and_then(Value::as_array).cloned().unwrap_or_default())
    })?;
    Ok((filter_catalog_rows(&rows, agent_id), pages))
}

/// The paging loop behind `list_agent_catalog`, over any page source.
/// Pages with `after` (the last id of the previous page) because the server
/// returns archived rows inside each page (42 of the first 100 live), which
/// crowded active threads out of a single page. Stops on a short page, a
/// page that adds no new id (a server that ignores `after`), or
/// `CATALOG_MAX_PAGES`. Rows are deduplicated by id, unfiltered.
pub fn page_catalog(mut fetch: impl FnMut(Option<&str>) -> Result<Vec<Value>, String>) -> Result<(Vec<Value>, usize), String> {
    let mut all: Vec<Value> = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    while pages < CATALOG_MAX_PAGES {
        let page = fetch(after.as_deref())?;
        pages += 1;
        let before = all.len();
        for c in &page {
            let id = c.get("id").and_then(Value::as_str);
            if !all.iter().any(|a| a.get("id").and_then(Value::as_str) == id) {
                all.push(c.clone());
            }
        }
        let last = page.last().and_then(|c| c.get("id")).and_then(Value::as_str).map(str::to_string);
        if (page.len() as u64) < CATALOG_LIMIT || all.len() == before || last.is_none() {
            break;
        }
        after = last;
    }
    Ok((all, pages))
}

/// Filtered catalog rows to sidebar threads: pin first, then newest
/// activity; titles stripped of injected tags and capped at 80 chars.
pub fn catalog_threads(rows: &[Value], pin: Option<&str>) -> Vec<Thread> {
    let mut threads: Vec<Thread> = rows
        .iter()
        .filter_map(|c| {
            let id = c.get("id")?.as_str()?.to_string();
            let summary = c.get("summary").and_then(Value::as_str).unwrap_or("");
            let title = crate::transcript::strip_injected(summary).split_whitespace().collect::<Vec<_>>().join(" ");
            let title = if title.is_empty() { id.clone() } else { title.chars().take(80).collect() };
            Some(Thread {
                pinned: pin == Some(id.as_str()),
                id,
                title,
                last_message_at: c.get("last_message_at").and_then(Value::as_str).map(str::to_string),
            })
        })
        .collect();
    threads.sort_by(|a, b| b.pinned.cmp(&a.pinned).then(b.last_message_at.cmp(&a.last_message_at)));
    threads
}

pub const HISTORY_CAP: u64 = 1000;

/// Web parity (`historyLimit`): one larger page per Load Older, 100 more
/// each time, never past the cap.
pub fn next_history_limit(current: u64) -> u64 {
    (current.max(HISTORY_LIMIT) + HISTORY_LIMIT).min(HISTORY_CAP)
}

/// Title for rename: injected tags stripped, whitespace collapsed, 1–80 chars.
pub fn clean_summary(raw: &str) -> Option<String> {
    let t = crate::transcript::strip_injected(raw).split_whitespace().collect::<Vec<_>>().join(" ");
    let t: String = t.chars().take(80).collect();
    (!t.is_empty()).then_some(t)
}

impl Worker {
    /// `conversation_update` with `body:{summary}` for a registry member.
    fn rename(&mut self, conversation_id: String, summary: String) -> Result<(String, String), String> {
        if !self.is_member(&conversation_id) {
            return Err("conversation is not in the porch catalog".into());
        }
        let summary = clean_summary(&summary).ok_or("a title is required")?;
        let mut conn = self.connect("rename")?;
        let r = conn.request(
            "conversation_update",
            json!({"conversation_id": conversation_id, "body": {"summary": summary}}),
            "conversation_update_response",
            &mut |_m| None,
        );
        conn.close();
        let r = r?;
        let conv = ensure(&r, "conversation", "conversation_update")?;
        if conv.get("agent_id").and_then(Value::as_str) != Some(self.cfg.agent_id.as_str()) {
            return Err("conversation_update answered for a different agent".into());
        }
        let title = conv.get("summary").and_then(Value::as_str).map(str::to_string).unwrap_or(summary);
        Ok((conversation_id, title))
    }

    /// Load Older on the live session socket (it already owns this thread;
    /// works mid-turn). Stream frames that arrive meanwhile are dispatched
    /// after the page, approvals are answered at once. The app rebases the
    /// page, fenced by generation and conversation.
    fn load_older(&mut self, gen: u64, limit: u64) {
        let limit = limit.clamp(HISTORY_LIMIT, HISTORY_CAP);
        let mut buffered: Vec<Value> = Vec::new();
        let mut handled: Vec<Handled> = Vec::new();
        let (conversation_id, result) = {
            let Worker { live, approvals, permission_mode, .. } = self;
            let Some(live) = live.as_mut().filter(|l| l.gen == gen) else {
                return; // stale: the thread changed
            };
            let scope = (live.agent_id.clone(), live.conversation_id.clone());
            let mode = permission_mode.clone();
            let mut sink = |m: Value| -> Option<Value> {
                if let Some(h) = approvals.lock().unwrap().handle(&m, (&scope.0, &scope.1), mode.as_deref()) {
                    let reply = h.response.clone();
                    handled.push(h);
                    return Some(reply);
                }
                buffered.push(m);
                None
            };
            let r = live.conn.request(
                "conversation_messages_list",
                json!({"conversation_id": scope.1, "query": {"order": "desc", "limit": limit}}),
                "conversation_messages_list_response",
                &mut sink,
            );
            let result = r.and_then(|page| {
                if page.get("success").and_then(Value::as_bool) != Some(true) {
                    return Err(error_text(&page, "conversation_messages_list"));
                }
                let messages = page.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
                let has_more = page.get("has_more").or_else(|| page.get("hasMore")).and_then(Value::as_bool).unwrap_or(false);
                Ok((messages, has_more))
            });
            (scope.1, result)
        };
        for h in &handled {
            self.approval_notice(h);
        }
        // A dead socket surfaces on the next pump as Disconnected.
        self.emit(Event::History { gen, conversation_id, limit, result });
        for m in buffered {
            self.dispatch(m);
        }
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
            for k in ["prompt_tokens", "completion_tokens", "total_tokens", "context_tokens", "step_count", "cached_input_tokens", "cache_write_tokens", "reasoning_tokens"] {
                if let Some(n) = d.get(k).and_then(Value::as_u64) {
                    parts.push(format!("{k}={n}"));
                }
            }
            if let Some(c) = d.get("api_cost_usd") {
                parts.push(format!("api_cost_usd={c}"));
            }
            if parts[1] == "usage_statistics" {
                let keys: Vec<&str> = d.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
                parts.push(format!("keys={keys:?}"));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn u(p: u64, c: u64, ctx: u64) -> Usage {
        Usage { prompt_tokens: Some(p), completion_tokens: Some(c), total_tokens: Some(ctx), context_tokens: Some(ctx), step_count: Some(1), ..Default::default() }
    }

    #[test]
    fn usage_sums_runs_and_keeps_latest_occupancy() {
        // Shape seen live on local-conv-379 (runs 402 then 403).
        let mut l = TurnUsage::default();
        l.add("local-run-402", Some(15), u(26620, 41, 26661));
        l.add("local-run-403", Some(8), u(112, 12, 26684));
        let a = l.aggregate();
        assert_eq!((a.prompt_tokens, a.completion_tokens, a.context_tokens, a.step_count), (Some(26732), Some(53), Some(26684), Some(2)));
    }

    #[test]
    fn two_steps_in_one_run_both_count_and_replays_dedupe() {
        let mut l = TurnUsage::default();
        l.add("r1", Some(5), u(1000, 10, 1010));
        l.add("r1", Some(9), u(200, 20, 1230));
        l.add("r1", Some(9), u(200, 20, 1230)); // replayed frame
        let a = l.aggregate();
        assert_eq!((a.prompt_tokens, a.completion_tokens, a.step_count, a.context_tokens), (Some(1200), Some(30), Some(2), Some(1230)));
    }

    #[test]
    fn retry_drops_the_abandoned_run() {
        let mut l = TurnUsage::default();
        l.add("r1", Some(3), u(500, 5, 505));
        l.drop_run(Some("r1"));
        l.add("r2", Some(3), u(510, 7, 517));
        let a = l.aggregate();
        assert_eq!((a.prompt_tokens, a.completion_tokens, a.step_count), (Some(510), Some(7), Some(1)));
        l.drop_run(None); // unnamed retry: latest run
        assert_eq!(l.aggregate().prompt_tokens, None);
    }

    #[test]
    fn cost_and_cache_fields_sum() {
        let mut l = TurnUsage::default();
        l.add("r1", Some(1), Usage { api_cost_usd: Some(0.0125), cached_input_tokens: Some(900), ..u(1000, 10, 1010) });
        l.add("r2", Some(1), Usage { api_cost_usd: Some(0.0025), cache_write_tokens: Some(40), ..u(100, 5, 1115) });
        let a = l.aggregate();
        assert!((a.api_cost_usd.unwrap() - 0.015).abs() < 1e-9);
        assert_eq!((a.cached_input_tokens, a.cache_write_tokens), (Some(900), Some(40)));
    }

    #[test]
    fn rename_title_cleaning() {
        assert_eq!(clean_summary("  Porch \n  spike  ").as_deref(), Some("Porch spike"));
        assert_eq!(clean_summary("<system-reminder>x</system-reminder>   "), None);
        assert_eq!(clean_summary(&"a".repeat(100)).unwrap().len(), 80);
    }

    #[test]
    fn uncertain_create_resolution() {
        let intent = PendingCreate { id: "i".into(), title: "hello puck".into(), started_at_ms: 1_795_371_526_000 };
        let now = intent.started_at_ms + 30_000;
        let conv = |id: &str, title: &str, at: &str| json!({"id": id, "agent_id": "a", "summary": title, "created_at": at, "archived": false});
        let ours = conv("local-conv-9", "hello puck", "2026-11-22T18:18:47.000Z");
        let older_same_title = conv("local-conv-1", "hello puck", "2026-11-20T10:00:00.000Z");
        let other_title = conv("local-conv-8", "something else", "2026-11-22T18:18:47.500Z");
        let rows = vec![ours.clone(), older_same_title, other_title];
        assert_eq!(resolve_intent(&rows, "a", &[], &intent, now), Ok(Some("local-conv-9".into())));
        // Already registered (e.g. the pin or a known thread): never adopted.
        assert_eq!(resolve_intent(&rows, "a", &["local-conv-9".into()], &intent, now), Ok(None));
        // Wrong agent: no match.
        assert_eq!(resolve_intent(&rows, "b", &[], &intent, now), Ok(None));
        // Two candidates in the window: refuse.
        let twin = conv("local-conv-10", "hello puck", "2026-11-22T18:18:48.000Z");
        assert!(resolve_intent(&[ours, twin], "a", &[], &intent, now).is_err());
    }

    fn row(id: &str, agent: &str, archived: bool, at: Option<&str>) -> Value {
        json!({"id": id, "agent_id": agent, "archived": archived, "summary": format!("t {id}"), "last_message_at": at})
    }

    #[test]
    fn catalog_lists_every_unarchived_agent_thread_not_only_the_registry() {
        // The adoption repro: registry is just the pin (local-conv-361), and
        // the active thread local-conv-430 was never registered.
        let rows = vec![
            row("local-conv-430", "a", false, Some("2026-11-26T22:44:36.746Z")),
            row("local-conv-429", "a", true, Some("2026-11-26T22:00:00.000Z")),
            row("local-conv-426", "a", false, Some("2026-11-26T16:37:51.404Z")),
            row("local-conv-361", "a", false, Some("2026-11-25T01:50:51.032Z")),
            row("local-conv-999", "other-agent", false, Some("2026-11-26T23:00:00.000Z")),
            row("local-conv-402", "a", false, None),
            row("local-conv-430", "a", false, Some("2026-11-26T22:44:36.746Z")),
            json!({"id": "bad id!", "agent_id": "a", "archived": false}),
            json!({"agent_id": "a", "archived": false}),
        ];
        let kept = filter_catalog_rows(&rows, "a");
        let ids: Vec<&str> = kept.iter().map(|c| c["id"].as_str().unwrap()).collect();
        assert_eq!(ids, vec!["local-conv-430", "local-conv-426", "local-conv-361", "local-conv-402"]);
        let threads = catalog_threads(&kept, Some("local-conv-361"));
        let order: Vec<&str> = threads.iter().map(|t| t.id.as_str()).collect();
        // Pin first, then newest activity, never-messaged threads last.
        assert_eq!(order, vec!["local-conv-361", "local-conv-430", "local-conv-426", "local-conv-402"]);
        assert!(threads[0].pinned && !threads[1].pinned);
        assert_eq!(threads[1].title, "t local-conv-430");
    }

    #[test]
    fn catalog_pages_past_archived_rows() {
        // Page 1 is full (CATALOG_LIMIT rows), mostly archived; the thread we
        // need is on page 2, reached with `after` = page 1's last id.
        let n = CATALOG_LIMIT as usize;
        let page1: Vec<Value> = (0..n).map(|i| row(&format!("local-conv-{}", 1000 + i), "a", i % 2 == 0, None)).collect();
        let page2 = vec![row("local-conv-430", "a", false, None)];
        let mut seen_after: Vec<Option<String>> = Vec::new();
        let (rows, pages) = page_catalog(|after| {
            seen_after.push(after.map(str::to_string));
            Ok(if after.is_none() { page1.clone() } else { page2.clone() })
        })
        .unwrap();
        assert_eq!(pages, 2);
        assert_eq!(seen_after, vec![None, Some(format!("local-conv-{}", 1000 + n - 1))]);
        let kept = filter_catalog_rows(&rows, "a");
        assert_eq!(kept.len(), n / 2 + 1);
        assert!(kept.iter().any(|c| c["id"] == "local-conv-430"));
    }

    #[test]
    fn catalog_paging_stops_when_the_server_ignores_after() {
        let n = CATALOG_LIMIT as usize;
        let page: Vec<Value> = (0..n).map(|i| row(&format!("local-conv-{i}"), "a", false, None)).collect();
        let (rows, pages) = page_catalog(|_| Ok(page.clone())).unwrap();
        assert_eq!((rows.len(), pages), (n, 2), "same page twice adds nothing: stop");
        // A full page every time with fresh ids is still bounded.
        let mut k = 0;
        let (_, pages) = page_catalog(|_| {
            k += 1;
            Ok((0..n).map(|i| row(&format!("local-conv-{k}-{i}"), "a", false, None)).collect())
        })
        .unwrap();
        assert_eq!(pages, CATALOG_MAX_PAGES);
        // Errors propagate.
        assert!(page_catalog(|_| Err("conversation_list: boom".into())).is_err());
    }
}

/// The worker against a scripted loopback server.
#[cfg(test)]
mod fake_server {
    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
    use std::sync::{mpsc, Arc, Mutex};
    use tungstenite::{accept, Message};

    #[derive(Default)]
    struct Script {
        fail_history: AtomicBool,
        fail_start: AtomicBool,
        close_original_on_replacement: AtomicBool,
        original_closed: AtomicBool,
        watchdog: AtomicBool,
        pongs: AtomicUsize,
        /// Connections currently subscribed by `runtime_start`.
        subscribed: AtomicUsize,
        /// Lowest subscriber count seen after the first subscription.
        dropped_to_zero: AtomicBool,
        aborts: Mutex<Vec<String>>,
        outbox: Mutex<Vec<Value>>,
        rows: Mutex<Vec<Value>>,
        /// `conversation_list` is accepted and never answered.
        hang_list: AtomicBool,
        /// `conversation_list` answers full pages of new ids, this slowly (ms).
        slow_pages_ms: AtomicUsize,
        pages_served: AtomicUsize,
    }

    impl Script {
        // Hold the new request open while the original subscriber answers
        // three pings, or until the watchdog disconnects it.
        fn wait_for_heartbeat(&self) {
            if self.watchdog.load(SeqCst) {
                let deadline = Instant::now() + Duration::from_secs(2);
                while self.pongs.load(SeqCst) < 3 && !self.dropped_to_zero.load(SeqCst) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    fn serve(tcp: TcpStream, s: Arc<Script>) {
        let mut ws = accept(tcp).unwrap();
        ws.get_ref().set_read_timeout(Some(Duration::from_millis(5))).unwrap();
        let mut subscribed = false;
        let mut original = false;
        let mut closing = false;
        let mut ping_at = None;
        loop {
            if subscribed {
                if original && !closing && s.close_original_on_replacement.load(SeqCst)
                    && s.subscribed.load(SeqCst) > 1
                {
                    closing = true;
                    let _ = ws.close(None);
                }
                if s.watchdog.load(SeqCst) && s.pongs.load(SeqCst) < 3 {
                    match ping_at {
                        Some(at) if Instant::now() >= at => break,
                        None => {
                            if ws.send(Message::Ping(b"heartbeat".to_vec())).is_err() {
                                break;
                            }
                            ping_at = Some(Instant::now() + Duration::from_millis(350));
                        }
                        _ => {}
                    }
                }
                for m in s.outbox.lock().unwrap().drain(..) {
                    let _ = ws.send(Message::text(m.to_string()));
                }
            }
            let m: Value = match ws.read() {
                Ok(Message::Text(t)) => serde_json::from_str(&t).unwrap(),
                Ok(Message::Pong(payload)) if payload.as_slice() == b"heartbeat" && ping_at.take().is_some() => {
                    s.pongs.fetch_add(1, SeqCst);
                    continue;
                }
                Ok(Message::Close(_)) => break,
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                Err(_) => break,
            };
            let id = m["request_id"].clone();
            let reply = match m["type"].as_str().unwrap() {
                "conversation_retrieve" => json!({"type": "conversation_retrieve_response", "request_id": id, "success": true, "conversation": {"agent_id": "agent"}}),
                "runtime_start" if s.fail_start.load(SeqCst) => {
                    s.wait_for_heartbeat();
                    json!({"type": "runtime_start_response", "request_id": id, "success": false, "error": "no"})
                }
                "runtime_start" => {
                    subscribed = true;
                    original = s.subscribed.fetch_add(1, SeqCst) == 0;
                    json!({"type": "runtime_start_response", "request_id": id, "success": true, "runtime": {"agent_id": "agent", "conversation_id": "conv"}})
                }
                "conversation_messages_list" => {
                    if !original && s.close_original_on_replacement.load(SeqCst) {
                        let deadline = Instant::now() + Duration::from_secs(2);
                        while !s.original_closed.load(SeqCst) && Instant::now() < deadline {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    json!({"type": "conversation_messages_list_response", "request_id": id, "success": !s.fail_history.load(SeqCst), "messages": []})
                }
                "conversation_list" if s.hang_list.load(SeqCst) => continue,
                "conversation_list" if s.slow_pages_ms.load(SeqCst) > 0 => {
                    std::thread::sleep(Duration::from_millis(s.slow_pages_ms.load(SeqCst) as u64));
                    let n = s.pages_served.fetch_add(1, SeqCst);
                    let rows: Vec<Value> = (0..CATALOG_LIMIT).map(|i| json!({"id": format!("p{n}-{i}"), "agent_id": "agent"})).collect();
                    json!({"type": "conversation_list_response", "request_id": id, "success": true, "conversations": rows})
                }
                "conversation_list" => {
                    s.wait_for_heartbeat();
                    json!({"type": "conversation_list_response", "request_id": id, "success": true, "conversations": s.rows.lock().unwrap().clone()})
                }
                "abort_message" => {
                    s.aborts.lock().unwrap().push(id.as_str().unwrap().into());
                    continue;
                }
                _ => continue,
            };
            let _ = ws.send(Message::text(reply.to_string()));
        }
        if subscribed && s.subscribed.fetch_sub(1, SeqCst) == 1 {
            s.dropped_to_zero.store(true, SeqCst);
        }
        if closing {
            s.original_closed.store(true, SeqCst);
        }
    }

    struct Rig {
        s: Arc<Script>,
        w: Worker,
        rx: Receiver<Event>,
        _cmd: Sender<Cmd>,
        dir: std::path::PathBuf,
    }

    impl Rig {
        fn new(tag: &str) -> Rig {
            let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-state")).join(format!("fake-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("token"), "t").unwrap();
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let cfg = Config {
                profile: None,
                ws_url: format!("ws://{}/ws", l.local_addr().unwrap()),
                token_file: dir.join("token"),
                agent_id: "agent".into(),
                porch_conversation_id: None,
                registry_file: dir.join("none"),
                state_file: dir.join("state.json"),
                permission_mode: None,
            };
            let s = Arc::new(Script::default());
            let shared = s.clone();
            std::thread::spawn(move || {
                for c in l.incoming().flatten() {
                    let s = shared.clone();
                    std::thread::spawn(move || serve(c, s));
                }
            });
            let (_cmd, crx) = mpsc::channel();
            let (tx, rx) = mpsc::channel();
            let reg = Registry { pin: Some("conv".into()), threads: vec![] };
            let mut r = Rig { s, w: Worker::new(cfg, reg, None, crx, tx), rx, _cmd, dir };
            r.w.open("conv".into(), 1);
            assert!(r.events().iter().any(|e| matches!(e, Event::Opened { .. })));
            r
        }
        fn events(&self) -> Vec<Event> {
            self.rx.try_iter().collect()
        }
        fn push(&mut self, body: Value) -> Vec<Event> {
            let mut m = body;
            m["runtime"] = json!({"agent_id": "agent", "conversation_id": "conv"});
            self.s.outbox.lock().unwrap().push(m);
            self.settle()
        }
        /// Pump long enough for scripted frames to land.
        fn settle(&mut self) -> Vec<Event> {
            let end = Instant::now() + Duration::from_millis(200);
            while Instant::now() < end {
                drop(self.w.pump());
            }
            self.events()
        }
        fn status(&mut self, st: &str) -> Vec<Event> {
            self.push(json!({"type": "update_loop_status", "loop_status": {"status": st}}))
        }
        /// A turn of ours, streaming.
        fn turn(&mut self, gen: u64) {
            self.w.send(gen, "hi".into(), "o".into());
            self.status("PROCESSING_API_RESPONSE");
            self.push(json!({"type": "stream_delta", "delta": {"message_type": "assistant_message", "content": "x", "run_id": "r"}}));
        }
        fn leased(&self) -> bool {
            crate::lease::acquire(&self.w.lock_dir, "conv").is_err()
        }
        fn abort_reply(&mut self, n: usize, aborted: bool) -> Vec<Event> {
            let id = self.s.aborts.lock().unwrap()[n].clone();
            self.push(json!({"type": "abort_message_response", "request_id": id, "success": true, "aborted": aborted}))
        }
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn done(ev: &[Event]) -> Option<bool> {
        ev.iter().find_map(|e| if let Event::TurnDone { success, .. } = e { Some(*success) } else { None })
    }

    #[test]
    fn failed_reconnect_keeps_the_turn_and_its_socket() {
        let mut r = Rig::new("fail");
        r.turn(1);
        for (i, at_start) in [(2, true), (3, false)] {
            r.s.fail_start.store(at_start, SeqCst);
            r.s.fail_history.store(!at_start, SeqCst);
            r.w.open("conv".into(), i);
            assert!(r.events().iter().any(|e| matches!(e, Event::OpenFailed { kept: Some(true), .. })));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert!(!r.s.dropped_to_zero.load(SeqCst), "server lost its last subscriber");
        assert!(r.leased());
        let ev = r.status("WAITING_ON_INPUT");
        assert!(ev.iter().any(|e| matches!(e, Event::TurnDone { gen: 3, success: true, .. })), "{ev:?}");
        assert!(!r.leased());
    }

    #[test]
    fn slow_failed_reconnect_services_old_socket_watchdog() {
        let mut r = Rig::new("reconnect-watchdog");
        r.turn(1);
        r.s.fail_start.store(true, SeqCst);
        r.s.watchdog.store(true, SeqCst);
        r.w.open("conv".into(), 2);
        assert_eq!(r.s.pongs.load(SeqCst), 3);
        assert!(!r.s.dropped_to_zero.load(SeqCst));
        assert!(r.events().iter().any(|e| matches!(e, Event::OpenFailed { gen: 2, kept: Some(true), .. })));
        assert!(r.leased());
        let ev = r.status("WAITING_ON_INPUT");
        assert!(ev.iter().any(|e| matches!(e, Event::TurnDone { gen: 2, success: true, .. })));
    }

    #[test]
    fn replacement_inherits_lease_and_stop_rights_if_old_socket_dies() {
        let mut r = Rig::new("replacement-handoff");
        r.turn(1);
        r.s.close_original_on_replacement.store(true, SeqCst);
        r.w.open("conv".into(), 2);
        let events = r.events();
        assert!(events.iter().any(|e| matches!(e, Event::Disconnected { gen: 1, .. })));
        assert!(events.iter().any(|e| matches!(e, Event::Opened { gen: 2, .. })));
        assert!(!r.s.dropped_to_zero.load(SeqCst));
        assert!(r.leased());
        r.w.interrupt(2);
        r.settle();
        assert_eq!(r.s.aborts.lock().unwrap().len(), 1);
        r.status("WAITING_ON_INPUT");
        assert!(!r.leased());
    }

    #[test]
    fn failed_replacement_releases_lease_if_old_socket_dies() {
        let mut r = Rig::new("replacement-failed");
        r.turn(1);
        r.s.close_original_on_replacement.store(true, SeqCst);
        r.s.fail_history.store(true, SeqCst);
        r.w.open("conv".into(), 2);
        let events = r.events();
        assert!(events.iter().any(|e| matches!(e, Event::Disconnected { gen: 1, .. })));
        assert!(events.iter().any(|e| matches!(e, Event::OpenFailed { gen: 2, kept: None, .. })));
        assert!(!r.leased());
    }

    #[test]
    fn terminal_turn_allows_follow_up_before_idle_status() {
        let mut r = Rig::new("terminal-before-idle");
        r.turn(1);
        let events = r.push(json!({"type": "stream_delta", "delta": {
            "message_type": "stop_reason", "stop_reason": "end_turn"
        }}));
        assert_eq!(done(&events), Some(true));
        r.w.send(1, "follow-up".into(), "next".into());
        assert!(!r.events().iter().any(|e| matches!(e, Event::SendFailed { .. })));
        assert!(r.w.live.as_ref().unwrap().turn.is_some());
        assert!(r.leased());
    }

    #[test]
    fn slow_catalog_refresh_services_live_socket_watchdog() {
        let mut r = Rig::new("catalog-watchdog");
        r.turn(1);
        r.s.watchdog.store(true, SeqCst);
        r.w.catalog().unwrap();
        assert_eq!(r.s.pongs.load(SeqCst), 3);
        assert!(!r.s.dropped_to_zero.load(SeqCst));
        assert!(r.leased());
    }

    /// Hang test, worker half: a server that accepts and never answers
    /// `conversation_list` costs one request timeout, with or without a live
    /// session to keep servicing, and says it was a timeout and how long.
    #[test]
    fn hung_catalog_fails_within_the_deadline() {
        let mut r = Rig::new("catalog-hang");
        r.s.hang_list.store(true, SeqCst);
        for live in [true, false] {
            if !live {
                r.w.live.take().unwrap().conn.close();
            }
            let t = Instant::now();
            let e = r.w.catalog().unwrap_err();
            assert!(t.elapsed() < CATALOG_DEADLINE, "live={live}: took {:?}", t.elapsed());
            assert_eq!(e, "timed out after 1s waiting for conversation_list_response", "live={live}");
        }
    }

    /// A server that answers, but stalls mid-paging, is cut off at the
    /// overall deadline, not after ten slow pages.
    #[test]
    fn stalled_paging_ends_at_the_overall_deadline() {
        let mut r = Rig::new("catalog-stall");
        r.s.slow_pages_ms.store(700, SeqCst);
        let t = Instant::now();
        let e = r.w.catalog().unwrap_err();
        let took = t.elapsed();
        assert!(took >= CATALOG_DEADLINE - Duration::from_millis(100) && took < CATALOG_DEADLINE + Duration::from_millis(300), "took {took:?}");
        assert!(e.starts_with("timed out after 2s (whole thread list)"), "{e}");
        assert!((2..CATALOG_MAX_PAGES).contains(&r.s.pages_served.load(SeqCst)));
        assert!(r.w.live.is_some(), "the live session survived the slow fetch");
    }

    #[test]
    fn reattached_turn_keeps_lease_after_approval_sync() {
        let mut r = Rig::new("reattach-sync");
        r.turn(1);
        r.w.open("conv".into(), 2);
        r.status("WAITING_ON_APPROVAL");
        let rid = r.w.live.as_ref().unwrap().recovery.clone().unwrap();
        r.push(json!({"type": "sync_response", "request_id": rid, "success": true}));
        assert!(r.leased(), "approval acknowledgement released the reattached turn's lease");
        r.status("WAITING_ON_INPUT");
        assert!(!r.leased());
    }

    #[test]
    fn repeated_reconnects_keep_the_lease_and_the_right_to_stop() {
        let mut r = Rig::new("repeat");
        r.turn(1);
        for gen in 2..=4 {
            r.w.open("conv".into(), gen);
            assert!(r.leased(), "lease lost at reconnect {gen}");
        }
        assert!(!r.s.dropped_to_zero.load(SeqCst));
        r.status("PROCESSING_API_RESPONSE");
        r.w.interrupt(4);
        r.settle();
        assert_eq!(r.s.aborts.lock().unwrap().len(), 1);
        r.status("WAITING_ON_INPUT");
        assert!(!r.leased());
        r.w.interrupt(4);
        r.settle();
        assert_eq!(r.s.aborts.lock().unwrap().len(), 1, "stopped a turn that is not ours");
    }

    #[test]
    fn resolving_never_adopts_another_instances_thread() {
        let mut r = Rig::new("adopt");
        let path = r.w.cfg.state_file.clone();
        let mine = PendingCreate { id: "mine".into(), title: "t".into(), started_at_ms: 1_795_371_526_000 };
        *r.s.rows.lock().unwrap() = vec![json!({"id": "conv-x", "agent_id": "agent", "summary": "t", "created_at": "2026-11-22T18:18:47.000Z"})];
        // Someone else is creating the same title right now: undecidable.
        let other = PendingCreate::new("t".into());
        LocalState::add_intent(&path, &other).unwrap();
        let held = crate::lease::acquire(&r.w.lock_dir, &other.lease_name()).unwrap();
        assert!(r.w.resolve_create(mine.clone()).is_err());
        // It registered the thread: not ours.
        LocalState::default().register(&path, "conv-x", Some(&other.id)).unwrap();
        drop(held);
        assert_eq!(r.w.resolve_create(mine), Ok(None));
    }

    #[test]
    fn a_thread_whose_turn_outlived_a_reconnect_cannot_be_archived() {
        let mut r = Rig::new("archive");
        r.turn(1);
        r.w.open("conv".into(), 2);
        r.w.registry = Registry { pin: None, threads: vec!["conv".into()] };
        assert!(r.w.archive("conv".into()).unwrap_err().contains("in progress"));
    }

    #[test]
    fn abort_needs_an_owned_turn() {
        let mut r = Rig::new("foreign");
        r.status("PROCESSING_API_RESPONSE");
        r.w.interrupt(1);
        r.settle();
        assert!(r.s.aborts.lock().unwrap().is_empty());
    }

    #[test]
    fn only_an_acknowledged_abort_is_an_interruption() {
        // Refused, then ordinary idle: an ordinary success.
        let mut r = Rig::new("refused");
        r.turn(1);
        r.w.interrupt(1);
        r.settle();
        r.abort_reply(0, false);
        assert_eq!(done(&r.status("WAITING_ON_INPUT")), Some(true));
        // Idle first, answer second: the answer decides.
        for (n, aborted) in [(1, true), (2, false)] {
            r.turn(1);
            r.w.interrupt(1);
            r.settle();
            assert_eq!(done(&r.status("WAITING_ON_INPUT")), None);
            assert_eq!(done(&r.abort_reply(n, aborted)), Some(!aborted));
        }
        // A late answer to an earlier abort does not touch the next turn.
        r.turn(1);
        r.abort_reply(1, true);
        assert_eq!(done(&r.status("WAITING_ON_INPUT")), Some(true));
    }

    #[test]
    fn an_unanswered_abort_does_not_hold_the_turn_forever() {
        let mut r = Rig::new("unanswered");
        r.turn(1);
        r.w.interrupt(1);
        r.settle();
        assert_eq!(done(&r.status("WAITING_ON_INPUT")), None);
        r.w.live.as_mut().unwrap().abort.as_mut().unwrap().1 = Instant::now() - ABORT_ACK_TIMEOUT * 2;
        assert_eq!(done(&r.settle()), Some(true));
    }
}

/// Live checks against the real App Server, each in its own throwaway thread
/// which is archived afterwards. Run explicitly:
/// `PORCH_CHAT_STATE=/tmp/x/state.json cargo test live_ -- --ignored --nocapture --test-threads=1`
#[cfg(test)]
mod live {
    use super::*;
    use std::sync::mpsc;

    struct Rig {
        tx: Sender<Cmd>,
        rx: Receiver<Event>,
        id: String,
        t0: Instant,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Rig {
        fn new(title: &str) -> Rig {
            let cfg = Config::load(&config::Overrides::default()).unwrap();
            assert!(std::env::var_os("PORCH_CHAT_STATE").is_some(), "set PORCH_CHAT_STATE to a scratch file");
            let (tx, crx) = mpsc::channel();
            let (etx, rx) = mpsc::channel();
            let mut w = Worker::new(cfg, Registry::default(), Some("unrestricted".into()), crx, etx);
            w.trace = true;
            let handle = Some(std::thread::spawn(move || w.run()));
            tx.send(Cmd::Create { summary: title.into() }).unwrap();
            let mut r = Rig { tx, rx, id: String::new(), t0: Instant::now(), handle };
            let mut id = None;
            r.until(60, |e| {
                if let Event::Created(Ok(i)) = e { id = Some(i.clone()); }
                id.is_some()
            });
            r.id = id.expect("created");
            r
        }
        fn open(&mut self, gen: u64) {
            self.tx.send(Cmd::Open { conversation_id: self.id.clone(), gen }).unwrap();
            assert!(self.until(60, |e| matches!(e, Event::Opened { .. })));
        }
        fn send(&mut self, gen: u64, text: &str) {
            self.tx.send(Cmd::Send { gen, text: text.into(), otid: crate::app::new_otid() }).unwrap();
        }
        fn until(&mut self, secs: u64, mut f: impl FnMut(&Event) -> bool) -> bool {
            let end = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < end {
                if let Ok(e) = self.rx.recv_timeout(Duration::from_millis(100)) {
                    let show = match &e {
                        Event::Trace(t) if t.contains("loop_status") || t.contains("stop_reason") || t.contains("abort") || t.contains("turn_finished") => Some(t.clone()),
                        Event::TurnDone { .. } | Event::Notice(_) | Event::Disconnected { .. } | Event::SendFailed { .. } => Some(format!("{e:?}")),
                        _ => None,
                    };
                    if let Some(s) = show {
                        println!("{:>6.2}s {}", self.t0.elapsed().as_secs_f64(), s.chars().take(160).collect::<String>());
                    }
                    if f(&e) {
                        return true;
                    }
                }
            }
            false
        }
    }
    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = self.tx.send(Cmd::Archive { conversation_id: self.id.clone() });
            let ok = self.until(30, |e| matches!(e, Event::Archived(_)));
            println!("archived {} = {ok}", self.id);
            let _ = self.tx.send(Cmd::Quit);
            if let Some(h) = self.handle.take() { let _ = h.join(); }
        }
    }

    const LONG: &str = "porch-chat audit check, throwaway thread. Without using any tools, write the numbers from 1 to 400 in order, separated by spaces, then the word DONE-AUDIT. Nothing else.";

    #[test]
    #[ignore = "live App Server"]
    fn live_reconnect_mid_stream_keeps_the_turn() {
        let mut r = Rig::new("porch-chat audit: reconnect");
        r.open(1);
        r.send(1, LONG);
        let mut n = 0;
        assert!(r.until(120, |e| { if matches!(e, Event::Delta { msg: SdkMsg::Text { kind: crate::transcript::Kind::Assistant, .. }, .. }) { n += 1 } n > 20 }), "never streamed");
        println!("-- {:.2}s reconnecting mid-stream (Ctrl-R path)", r.t0.elapsed().as_secs_f64());
        r.open(2);
        let mut first = None;
        assert!(r.until(30, |e| { if let Event::LoopStatus { status, .. } = e { first = Some(status.clone()) } first.is_some() }));
        println!("-- {:.2}s first status after reopen: {first:?}", r.t0.elapsed().as_secs_f64());
        if first.as_deref() != Some("WAITING_ON_INPUT") {
            assert!(r.until(180, |e| matches!(e, Event::LoopStatus { status, .. } if status == "WAITING_ON_INPUT")), "turn never ended");
        }
        r.tx.send(Cmd::LoadOlder { gen: 2, limit: 100 }).unwrap();
        let mut text = String::new();
        r.until(30, |e| {
            if let Event::History { result: Ok((m, _)), .. } = e { text = serde_json::to_string(m).unwrap(); true } else { false }
        });
        let msgs: Vec<Value> = serde_json::from_str(&text).unwrap();
        for m in &msgs {
            let c = m.get("content").or_else(|| m.get("reasoning")).and_then(crate::transcript::text_from_content).unwrap_or_default();
            let c: Vec<char> = c.chars().collect();
            let cut = c.len().saturating_sub(120);
            println!("-- {} {}ch …{:?}", m["message_type"], c.len(), c[cut..].iter().collect::<String>());
        }
        assert!(text.contains("399 400"), "reply lost");
    }

    /// The whole App, real keys: two Ctrl-R mid-stream, then the reply is
    /// complete on screen and the next message can be sent.
    #[test]
    #[ignore = "live App Server"]
    fn live_app_reconnects_twice_mid_stream() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let r = Rig::new("porch-chat integration: app reconnect");
        let reg = Registry { pin: Some(r.id.clone()), threads: vec![] };
        let mut app = crate::app::App::new(r.tx.clone(), reg, LocalState::default(), None);
        fn drive(r: &Rig, app: &mut crate::app::App, secs: u64, stop: &mut dyn FnMut(&Event) -> bool) -> bool {
            let end = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < end {
                let Ok(e) = r.rx.recv_timeout(Duration::from_millis(100)) else { continue };
                if let Event::LoopStatus { gen, status } = &e { println!("{:>6.2}s gen {gen} {status}", r.t0.elapsed().as_secs_f64()) }
                if let Event::OpenFailed { error, .. } = &e { println!("open failed {error}") }
                let hit = stop(&e);
                app.on_event(e);
                if hit { return true }
            }
            false
        }
        fn text(e: &Event) -> bool {
            matches!(e, Event::Delta { msg: SdkMsg::Text { kind: crate::transcript::Kind::Assistant, .. }, .. })
        }
        app.start_in(&r.id);
        assert!(drive(&r, &mut app, 60, &mut |e| matches!(e, Event::Opened { .. })));
        app.submit(LONG);
        let mut n = 0;
        assert!(drive(&r, &mut app, 120, &mut |e| { n += text(e) as u32; n > 15 }), "never streamed");
        for i in 1..=2 {
            println!("-- {:.2}s Ctrl-R {i}", r.t0.elapsed().as_secs_f64());
            app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
            assert!(drive(&r, &mut app, 60, &mut |e| matches!(e, Event::Opened { .. })));
            let mut still = false;
            assert!(drive(&r, &mut app, 30, &mut |e| { if let Event::LoopStatus { status, .. } = e { still = loop_busy(status); true } else { false } }));
            println!("-- still running: {still}");
            assert!(still, "reply ended before reconnect {i}; not a mid-stream test");
        }
        assert!(crate::lease::acquire(&crate::lease::lock_dir(&Config::load(&config::Overrides::default()).unwrap().state_file), &r.id).is_err(), "lease lost");
        app.submit("must be refused");
        assert!(!app.replying());
        assert!(drive(&r, &mut app, 180, &mut |e| matches!(e, Event::History { .. })), "no reload after the turn");
        let all = format!("{:?}", app.rows());
        assert!(all.contains("399 400"), "reply lost");
        println!("-- complete, rows={}", app.rows().len());
        app.submit("porch-chat integration check: reply with one word, no tools.");
        let mut ok = false;
        assert!(drive(&r, &mut app, 120, &mut |e| { if let Event::TurnDone { success, .. } = e { ok = *success; true } else { false } }));
        assert!(ok);
    }

    #[test]
    #[ignore = "live App Server"]
    fn live_interrupt_stops_the_turn_and_the_next_send_works() {
        let mut r = Rig::new("porch-chat audit: interrupt");
        r.open(1);
        r.send(1, LONG);
        let mut n = 0;
        assert!(r.until(120, |e| { if matches!(e, Event::Delta { msg: SdkMsg::Text { .. }, .. }) { n += 1 } n > 20 }), "never streamed");
        println!("-- interrupt");
        r.tx.send(Cmd::Interrupt { gen: 1 }).unwrap();
        let mut done = None;
        assert!(r.until(60, |e| { if let Event::TurnDone { success, stop_reason, .. } = e { done = Some((*success, stop_reason.clone())) } done.is_some() }), "interrupt did not settle the turn");
        println!("-- done {done:?}");
        assert_eq!(done.map(|d| d.0), Some(false));
        assert!(r.until(20, |e| matches!(e, Event::LoopStatus { status, .. } if status == "WAITING_ON_INPUT")) || true);
        r.send(1, "porch-chat audit check: reply with one word, no tools.");
        let mut ok = false;
        assert!(r.until(120, |e| { if let Event::TurnDone { success, .. } = e { ok = *success; true } else { false } }));
        assert!(ok, "send after interrupt failed");
    }
}
