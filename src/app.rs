//! UI state and rendering: thread sidebar, transcript, composer, telemetry.

use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use crate::lease::Lease;
use crate::state::{choose_initial, LocalState, PendingCreate, Registry};
use crate::transcript::{Accumulator, Kind, Row, SdkMsg, ToolStatus};
use crate::worker::{Cmd, Event, Thread, Usage};

const CHARCOAL: Color = Color::Rgb(0x16, 0x18, 0x1a);
const CHARCOAL2: Color = Color::Rgb(0x1d, 0x1f, 0x22);
const CHARCOAL3: Color = Color::Rgb(0x26, 0x29, 0x2d);
const CREAM: Color = Color::Rgb(0xec, 0xe2, 0xd4);
const AMBER: Color = Color::Rgb(0xe2, 0xa6, 0x5c);
const DIM: Color = Color::Rgb(0x8a, 0x84, 0x7a);
const RED: Color = Color::Rgb(0xd8, 0x6a, 0x5c);

/// A sidebar action waiting for input.
#[derive(Debug, Clone, PartialEq)]
enum Prompt {
    Rename { id: String, buf: String },
    Archive { id: String, title: String },
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Focus {
    Sidebar,
    Composer,
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Conn {
    Connecting,
    Online,
    Offline,
}

/// What is known about the thread list. A state, not an event: a failure
/// stays visible until a fetch succeeds.
#[derive(Debug, Clone, PartialEq)]
enum Catalog {
    /// Nothing asked for yet.
    Unknown,
    /// No good list yet and a fetch is in flight; `retry` once the automatic
    /// startup retry is in play (including its backoff).
    Loading { since: Instant, retry: bool },
    Ready { at: Instant },
    /// No good list yet, and the last fetch failed.
    Failed { at: Instant, error: String },
    /// A refresh failed over an earlier good list, which stays shown;
    /// `since` is when that list was fetched.
    Stale { since: Instant, error: String },
}

/// Loading longer than this is said on the no-thread screen.
const CATALOG_SLOW: Duration = Duration::from_secs(3);
/// The one automatic retry of a failed startup fetch waits this long.
#[cfg(not(test))]
const CATALOG_RETRY_BACKOFF: Duration = Duration::from_secs(2);
#[cfg(test)]
const CATALOG_RETRY_BACKOFF: Duration = Duration::from_millis(200);

/// One half of a Ctrl-R reconnect.
#[derive(Debug, Clone, PartialEq)]
enum Half {
    Pending,
    Done,
    Failed(String),
}

/// A Ctrl-R in progress: it is not "reconnected" until both halves resolve,
/// and each is reported on its own.
#[derive(Debug)]
struct Reconnect {
    /// The reopen's generation and outcome; `None` when no thread was open.
    chat: Option<(u64, Half)>,
    /// The catalog request this reconnect sent (its `catalog_sent` number).
    threads_seq: u64,
    threads: Half,
}

/// A draft waiting for its new thread; it may only go to that thread.
struct FirstSend {
    text: String,
    otid: String,
    target: Option<String>,
}

impl FirstSend {
    fn new(text: String) -> FirstSend {
        FirstSend { text, otid: new_otid(), target: None }
    }
}

pub struct App {
    tx: Sender<Cmd>,
    registry: Registry,
    state: LocalState,
    state_path: Option<std::path::PathBuf>,
    threads: Vec<Thread>,
    list: ListState,
    focus: Focus,
    sidebar_visible: crate::display::SidebarVisibility,
    current: Option<String>,
    gen: u64,
    initial_open_done: bool,
    acc: Accumulator,
    attempt_mark: usize,
    composer: String,
    /// Byte offset of the caret in `composer`.
    cursor: usize,
    /// Explicit new-thread mode (Ctrl-N, or no pin configured). `current ==
    /// None` alone also means "the catalog has not answered yet".
    new_thread_mode: bool,
    /// A turn this client did not start (or lost track of on a reconnect) is
    /// running in the open thread, per the server's loop status.
    attached: bool,
    /// A turn we only partly saw ran here: history is reloaded once it ends.
    reconcile: bool,
    /// The attached turn is one we sent before a reconnect. Our connection is
    /// what keeps it alive on the server: leaving the thread would stop it.
    reattached: bool,
    /// First Ctrl-C with a draft or a running reply asks for a second one.
    quit_armed: bool,
    /// The message just handed to the worker, until it is known to be on the wire.
    in_flight: Option<(String, String)>,
    /// Transcript height at the last draw; `None` = do not anchor.
    last_total: Option<usize>,
    turn_running: bool,
    can_send: bool,
    has_more: bool,
    /// Size of the page currently shown (100, 200, … up to the cap).
    history_limit: u64,
    loading_history: bool,
    prompt: Option<Prompt>,
    /// First-send creation in flight, or an uncertain one being resolved.
    creating: bool,
    resolving: bool,
    /// The draft (and its otid) waiting for its new thread to open.
    first_send: Option<FirstSend>,
    /// This instance's recorded creation, and the lock that marks it owned.
    intent: Option<PendingCreate>,
    intent_lease: Option<Lease>,
    abandoned_checked: bool,
    /// Created on the server but not yet saved to local state.
    unregistered_id: Option<String>,
    conn: Conn,
    loop_status: Option<String>,
    model: Option<String>,
    context_window: Option<u64>,
    /// The worker's per-turn aggregate for the latest turn in this thread:
    /// "this turn" while replying, "last turn" once idle. Late usage after
    /// the terminal signal still folds into it.
    turn_usage: Option<Usage>,
    usage_stale: bool,
    notice: Option<(String, bool)>,
    scroll_back: usize,
    catalog: Catalog,
    /// `Cmd::Catalog`s sent and `Event::Catalog`s received. The worker
    /// answers each request once, in order, within its deadline.
    catalog_sent: u64,
    catalog_seen: u64,
    /// The automatic startup retry: when it fires, and whether it was used.
    catalog_retry_at: Option<Instant>,
    catalog_retried: bool,
    reconnect: Option<Reconnect>,
    /// Catalog label at the last draw; `tick` redraws when it changes.
    catalog_drawn: String,
    pub quit: bool,
}

impl App {
    pub fn new(tx: Sender<Cmd>, registry: Registry, state: LocalState, state_path: Option<std::path::PathBuf>) -> App {
        let initial_open_done = state_path.is_none();
        App {
            tx,
            registry,
            state,
            state_path,
            threads: Vec::new(),
            list: ListState::default(),
            focus: Focus::Composer,
            sidebar_visible: crate::display::SidebarVisibility::new(),
            current: None,
            gen: 0,
            initial_open_done,
            acc: Accumulator::default(),
            attempt_mark: 0,
            composer: String::new(),
            cursor: 0,
            new_thread_mode: false,
            attached: false,
            reconcile: false,
            reattached: false,
            quit_armed: false,
            in_flight: None,
            last_total: None,
            turn_running: false,
            can_send: false,
            has_more: false,
            history_limit: crate::worker::HISTORY_LIMIT,
            loading_history: false,
            prompt: None,
            creating: false,
            resolving: false,
            first_send: None,
            intent: None,
            intent_lease: None,
            abandoned_checked: false,
            unregistered_id: None,
            conn: Conn::Connecting,
            loop_status: None,
            model: None,
            context_window: None,
            turn_usage: None,
            usage_stale: false,
            notice: None,
            scroll_back: 0,
            catalog: Catalog::Unknown,
            catalog_sent: 0,
            catalog_seen: 0,
            catalog_retry_at: None,
            catalog_retried: false,
            reconnect: None,
            catalog_drawn: String::new(),
            quit: false,
        }
    }

    pub fn start(&mut self) {
        self.request_catalog();
    }

    /// Every catalog fetch goes through here, so the state machine sees it.
    fn request_catalog(&mut self) {
        self.catalog_sent += 1;
        // Any fetch supersedes a pending automatic retry.
        self.catalog_retry_at = None;
        if matches!(self.catalog, Catalog::Unknown | Catalog::Failed { .. }) {
            self.catalog = Catalog::Loading { since: Instant::now(), retry: false };
        }
        let _ = self.tx.send(Cmd::Catalog);
    }

    /// Time passing: fires the startup retry when its backoff is over, and
    /// says whether anything on screen changed (a retry, or a catalog label
    /// that shows an age).
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self.catalog_retry_at.is_some_and(|at| now >= at) {
            self.request_catalog();
            changed = true;
        }
        changed || self.catalog_label(now) != self.catalog_drawn
    }

    fn catalog_label(&self, now: Instant) -> String {
        let refreshing = self.catalog_seen < self.catalog_sent;
        match &self.catalog {
            Catalog::Unknown => "threads: —".into(),
            Catalog::Loading { since, retry } => {
                let base = if *retry { "threads: retrying" } else { "threads: loading" };
                let waited = now.saturating_duration_since(*since);
                if waited >= CATALOG_SLOW { format!("{base} {}", age(waited)) } else { base.into() }
            }
            Catalog::Ready { .. } => "threads: ok".into(),
            Catalog::Failed { .. } => "threads: failed — Ctrl-R retries".into(),
            Catalog::Stale { since, .. } if refreshing => format!("threads: stale {}, refreshing…", age(now.saturating_duration_since(*since))),
            Catalog::Stale { since, .. } => format!("threads: stale {} — Ctrl-R retries both", age(now.saturating_duration_since(*since))),
        }
    }

    /// The reconnect line: each half on its own, "reconnected" only once
    /// both resolved. Clears the reconnect when it is over.
    fn report_reconnect(&mut self) {
        let Some(r) = &self.reconnect else { return };
        let half = |h: &Half, ok: &str, busy: &str| match h {
            Half::Pending => busy.to_string(),
            Half::Done => ok.to_string(),
            Half::Failed(e) => format!("failed ({e})"),
        };
        let mut parts = Vec::new();
        if let Some((_, h)) = &r.chat {
            parts.push(format!("chat: {}", half(h, "reconnected", "reconnecting…")));
        }
        parts.push(format!("threads: {}", half(&r.threads, "ok", "loading…")));
        let halves: Vec<&Half> = r.chat.iter().map(|(_, h)| h).chain([&r.threads]).collect();
        let failed = halves.iter().any(|h| matches!(h, Half::Failed(_)));
        let done = halves.iter().all(|h| **h != Half::Pending);
        drop(halves);
        let mut line = parts.join(" · ");
        if failed {
            line.push_str(" — Ctrl-R retries");
        }
        self.note(line, failed);
        if done {
            self.reconnect = None;
        }
    }

    /// A catalog answer arrived (`catalog_seen` already counts it): if it is
    /// the one an in-progress reconnect asked for, that half resolved.
    fn reconnect_threads(&mut self, h: Half) {
        if let Some(r) = &mut self.reconnect {
            if r.threads == Half::Pending && self.catalog_seen >= r.threads_seq {
                r.threads = h;
                self.report_reconnect();
            }
        }
    }

    /// The reopen of an in-progress reconnect resolved.
    fn reconnect_chat(&mut self, gen: u64, h: Half) {
        if let Some(Reconnect { chat: Some((g, half)), .. }) = &mut self.reconnect {
            if *g == gen {
                *half = h;
                self.report_reconnect();
            }
        }
    }

    fn begin_intent(&mut self, title: String) -> Result<(), String> {
        let intent = PendingCreate::new(title);
        if let Some(path) = &self.state_path {
            // Lock first: a recorded intent without its lock reads as abandoned.
            let lease = crate::lease::acquire(&crate::lease::lock_dir(path), &intent.lease_name()).map_err(|e| e.to_string())?;
            if let Err(e) = LocalState::add_intent(path, &intent) {
                crate::lease::discard(&crate::lease::lock_dir(path), &intent.lease_name(), lease);
                return Err(e.kind().to_string());
            }
            self.intent_lease = Some(lease);
        }
        self.intent = Some(intent);
        Ok(())
    }

    /// Settle the recorded intent: it comes off disk before its lock goes.
    fn end_intent(&mut self) -> std::io::Result<()> {
        if let (Some(path), Some(intent)) = (&self.state_path, &self.intent) {
            LocalState::clear_intent(path, &intent.id)?;
        }
        self.drop_intent();
        Ok(())
    }

    fn drop_intent(&mut self) {
        let intent = self.intent.take();
        if let (Some(path), Some(intent), Some(lease)) = (&self.state_path, intent, self.intent_lease.take()) {
            crate::lease::discard(&crate::lease::lock_dir(path), &intent.lease_name(), lease);
        }
    }

    /// Take over an intent whose owner is gone. A live instance holds its own.
    fn claim_abandoned(&mut self) {
        let Some(path) = self.state_path.clone().filter(|_| self.intent.is_none()) else { return };
        let dir = crate::lease::lock_dir(&path);
        for intent in LocalState::load(&path).pending_creates {
            let Ok(lease) = crate::lease::acquire(&dir, &intent.lease_name()) else { continue };
            // Its owner may have settled it between our read and the lock.
            if LocalState::load(&path).pending_creates.contains(&intent) {
                self.intent = Some(intent);
                self.intent_lease = Some(lease);
                return;
            }
            crate::lease::discard(&dir, &intent.lease_name(), lease);
        }
    }

    /// Resolve creates left uncertain by earlier runs, one at a time.
    fn recover_abandoned(&mut self) {
        if self.creating || self.resolving || self.intent.is_some() {
            return;
        }
        self.claim_abandoned();
        self.resolve();
    }

    fn resolve(&mut self) {
        if let Some(intent) = self.intent.clone() {
            self.resolving = true;
            let _ = self.tx.send(Cmd::ResolveCreate { intent });
        }
    }

    /// Reload history after a turn we only partly saw. A page already on its
    /// way may predate the end of that turn, so it does not count.
    fn try_reconcile(&mut self) {
        if self.reconcile && !self.attached && self.can_send && !self.loading_history {
            self.reconcile = false;
            self.loading_history = true;
            let _ = self.tx.send(Cmd::LoadOlder { gen: self.gen, limit: self.history_limit });
        }
    }

    // Headless driver hooks (spike verification).
    pub fn submit(&mut self, text: &str) {
        self.set_composer(text.to_string());
        self.send();
    }
    #[cfg(test)]
    pub fn start_in(&mut self, id: &str) {
        self.open(id.to_string());
    }
    pub fn replying(&self) -> bool {
        self.turn_running
    }
    pub fn notice_text(&self) -> Option<String> {
        self.notice.as_ref().map(|n| n.0.clone())
    }
    pub fn thread_ids(&self) -> Vec<String> {
        self.threads.iter().map(|t| t.id.clone()).collect()
    }
    pub fn rows(&self) -> Vec<Row> {
        self.acc.rows().cloned().collect()
    }
    pub fn generation(&self) -> u64 {
        self.gen
    }
    pub fn current_id(&self) -> Option<String> {
        self.current.clone()
    }
    pub fn composer_empty(&self) -> bool {
        self.composer.is_empty()
    }
    pub fn pending_create_recorded(&self) -> bool {
        self.intent.is_some()
    }
    pub fn is_registered(&self, id: &str) -> bool {
        self.state.created_conversation_ids.iter().any(|c| c == id) && self.intent.is_none()
    }

    fn set_composer(&mut self, s: String) {
        self.cursor = s.len();
        self.composer = s;
    }

    /// Clear the composer only if it still holds what was sent; text typed
    /// while a thread was being created is not thrown away.
    fn clear_sent(&mut self, sent: &str) {
        if self.composer.trim() == sent {
            self.set_composer(String::new());
        }
    }

    fn open(&mut self, id: String) {
        if self.turn_running || (self.reattached && self.current.as_deref() != Some(id.as_str())) {
            self.note("a reply is in progress; switch threads when it finishes", true);
            return;
        }
        self.gen += 1;
        // A reconnect's reopen is superseded (Ctrl-R records a new one after this).
        self.reconnect = None;
        self.loading_history = false; // outstanding history belongs to the old generation
        if self.current.as_deref() != Some(id.as_str()) {
            // Another thread: its tokens are not this thread's.
            self.turn_usage = None;
        }
        self.current = Some(id.clone());
        self.new_thread_mode = false;
        self.attached = false;
        // The accumulator is reset when the page arrives (Opened), so a failed
        // reopen keeps the visible transcript.
        self.can_send = false;
        self.loop_status = None;
        if self.model.is_some() {
            self.usage_stale = true;
        }
        let _ = self.tx.send(Cmd::Open { conversation_id: id, gen: self.gen });
    }

    fn note(&mut self, s: impl Into<String>, err: bool) {
        self.notice = Some((s.into(), err));
    }

    pub fn on_event(&mut self, e: Event) {
        match e {
            Event::Catalog(Ok(threads)) => {
                self.catalog_seen += 1;
                self.catalog = Catalog::Ready { at: Instant::now() };
                self.catalog_retry_at = None;
                self.threads = threads;
                if !self.initial_open_done {
                    self.initial_open_done = true;
                    let ids: Vec<String> = self.threads.iter().map(|t| t.id.clone()).collect();
                    match choose_initial(self.state.last_conversation_id.as_deref(), &ids, self.registry.pin.as_deref()) {
                        Some(id) => self.open(id),
                        None => {
                            self.new_thread();
                            self.note("no porch pin configured: your first message creates a thread", false);
                        }
                    }
                }
                // A create left uncertain by an earlier run: resolve it now so
                // it is found before anything is created again.
                if !self.abandoned_checked {
                    self.abandoned_checked = true;
                    self.recover_abandoned();
                }
                self.sync_selection();
                self.reconnect_threads(Half::Done);
            }
            Event::Catalog(Err(e)) => {
                self.catalog_seen += 1;
                let now = Instant::now();
                let in_flight = self.catalog_seen < self.catalog_sent;
                let mut retrying = false;
                self.catalog = match std::mem::replace(&mut self.catalog, Catalog::Unknown) {
                    // Keep the last good list on screen, marked stale; never blank it.
                    Catalog::Ready { at: since } | Catalog::Stale { since, .. } => Catalog::Stale { since, error: e.clone() },
                    // Another fetch is still out: its answer decides.
                    loading @ Catalog::Loading { .. } if in_flight => loading,
                    // The startup fetch failed: retry once on its own.
                    Catalog::Loading { since, .. } if !self.catalog_retried => {
                        self.catalog_retried = true;
                        self.catalog_retry_at = Some(now + CATALOG_RETRY_BACKOFF);
                        retrying = true;
                        Catalog::Loading { since, retry: true }
                    }
                    _ => Catalog::Failed { at: now, error: e.clone() },
                };
                if retrying {
                    self.note(format!("thread list: {e} — retrying in {}", age(CATALOG_RETRY_BACKOFF)), true);
                } else {
                    if !self.can_send {
                        self.conn = Conn::Offline;
                    }
                    self.note(format!("thread list: {e} — Ctrl-R to retry"), true);
                }
                self.reconnect_threads(Half::Failed(e));
            }
            Event::Opening { gen } if gen == self.gen => self.conn = Conn::Connecting,
            Event::Opened { gen, conversation_id, model, context_window, messages, has_more } if gen == self.gen => {
                self.conn = Conn::Online;
                self.model = model;
                self.context_window = context_window;
                self.usage_stale = false;
                self.has_more = has_more;
                self.history_limit = crate::worker::HISTORY_LIMIT;
                self.loading_history = false;
                self.acc.reset();
                self.scroll_back = 0;
                self.last_total = None;
                self.acc.rebase(&messages, true);
                self.attempt_mark = self.acc.len(); // the old mark was for other rows
                // A turn can finish on the old socket during replacement.
                // Its events are fenced out, so still reload after replayed idle.
                self.reconcile = self.reattached;
                self.can_send = true;
                let saved = self.state_path.as_deref().map_or(Ok(()), |path| {
                    self.state.remember_open(path, &conversation_id)
                });
                if let Err(e) = saved {
                    self.note(format!("could not save last thread: {}", e.kind()), true);
                } else {
                    self.notice = None;
                }
                self.sync_selection();
                if let Some(f) = self.first_send.take() {
                    // The new thread is created, registered and open: send now.
                    // Any other thread opening just leaves the draft in place.
                    if f.target.as_deref() == Some(conversation_id.as_str()) {
                        self.send_existing(f.text, f.otid);
                    }
                }
                self.reconnect_chat(gen, Half::Done);
            }
            Event::Created(Ok(id)) => {
                self.creating = false;
                self.register_created(id);
            }
            Event::Created(Err(f)) => {
                self.creating = false;
                if f.uncertain {
                    // It may exist: keep the intent and resolve before any retry.
                    self.resolve();
                    self.note(format!("thread creation outcome unknown ({}); checking the catalog — draft kept", f.error), true);
                } else {
                    // If this fails the intent stays and the next Enter resolves it.
                    let _ = self.end_intent();
                    self.first_send = None;
                    self.note(format!("could not create the thread: {} — draft kept", f.error), true);
                }
            }
            Event::CreateResolved(r) => {
                self.resolving = false;
                match r {
                    Ok(Some(id)) => {
                        self.note(format!("found the thread created earlier ({id})"), false);
                        self.register_created(id);
                    }
                    Ok(None) => {
                        let pending = self.first_send.take();
                        if let Err(e) = self.end_intent() {
                            self.note(format!("cannot update local state ({}); draft kept", e.kind()), true);
                        } else if let Some(f) = pending {
                            // Settled: it was never created, so a create is safe now.
                            self.first_send_create(f.text);
                        } else {
                            self.note("the earlier thread creation did not go through", false);
                        }
                    }
                    Err(e) => {
                        self.first_send = None;
                        self.note(format!("could not resolve the earlier thread creation: {e} — press Enter to check again (draft kept)"), true);
                    }
                }
                if self.first_send.is_none() {
                    self.recover_abandoned();
                }
            }
            Event::OpenFailed { gen, error, kept: Some(busy) } if gen == self.gen => {
                // Still on the previous connection. Events it sent under the
                // old generation were dropped, so the worker says where it is.
                self.conn = Conn::Online;
                self.can_send = true;
                self.usage_stale = false;
                self.attached = busy;
                self.reattached &= busy;
                self.reconcile = true;
                if !busy {
                    self.loop_status = Some("WAITING_ON_INPUT".into());
                    self.try_reconcile();
                }
                self.note(format!("reconnect failed: {error} — still on the previous connection (Ctrl-R to retry)"), true);
                self.reconnect_chat(gen, Half::Failed(format!("{error}; still on the previous connection")));
            }
            Event::OpenFailed { gen, error, .. } if gen == self.gen => {
                self.first_send = None;
                self.reattached = false; // both sockets are gone
                self.conn = Conn::Offline;
                self.can_send = false;
                self.note(format!("open failed: {error} — Ctrl-R to retry (draft kept)"), true);
                self.reconnect_chat(gen, Half::Failed(error));
            }
            Event::Delta { gen, msg } if gen == self.gen => match &msg {
                SdkMsg::Retry { reason, attempt, max_attempts, .. } => {
                    self.acc.truncate_attempt(self.attempt_mark);
                    self.note(format!("retrying ({reason}) attempt {attempt}/{max_attempts}"), false);
                }
                SdkMsg::Error { message, terminal: false, .. } => self.note(format!("recoverable error, server may retry: {message}"), false),
                SdkMsg::Error { message, .. } => self.note(format!("turn error: {message}"), true),
                _ => self.acc.apply(&msg),
            },
            Event::Usage { gen, usage } if gen == self.gen => self.turn_usage = Some(usage),
            Event::LoopStatus { gen, status } if gen == self.gen => {
                let busy = crate::worker::loop_busy(&status);
                if !self.turn_running {
                    self.attached = busy;
                    self.reconcile |= busy;
                    if status == "WAITING_ON_INPUT" {
                        self.reattached = false;
                        // The turn we only partly saw is over: fold in the record.
                        self.try_reconcile();
                    }
                }
                self.loop_status = Some(status);
            }

            Event::TurnDone { gen, success, stop_reason, detail } if gen == self.gen => {
                self.in_flight = None;
                self.turn_running = false;
                self.acc.settle(self.attempt_mark, success);
                if success {
                    self.notice = None;
                } else if matches!(stop_reason.as_deref(), Some("interrupted" | "cancelled" | "canceled")) {
                    self.note("reply stopped", false);
                } else {
                    let why = detail.or(stop_reason).unwrap_or_else(|| "error".into());
                    self.note(format!("turn failed: {why}"), true);
                }
                // Refresh the catalog so the thread's order/title follow.
                self.request_catalog();
            }
            Event::SendFailed { gen, error } if gen == self.gen => {
                self.turn_running = false;
                // Nothing was accepted: take the optimistic row back and return
                // the text to the composer (never resent automatically).
                if let Some((text, otid)) = self.in_flight.take() {
                    self.acc.remove_user(&otid);
                    let draft = if self.composer.trim().is_empty() { text } else { format!("{text}\n{}", self.composer) };
                    self.set_composer(draft);
                }
                self.note(format!("send failed: {error} (draft kept)"), true);
            }
            Event::Disconnected { gen, error } if gen == self.gen => {
                self.in_flight = None; // outcome unknown: history decides
                self.attached = false;
                self.reattached = false;
                self.reconcile = false; // the reopen reloads
                self.loading_history = false;
                self.conn = Conn::Offline;
                self.can_send = false;
                self.usage_stale = true;
                if self.turn_running {
                    self.turn_running = false;
                    self.note(format!("{error} — reply outcome unknown; Ctrl-R reconnects and reloads history"), true);
                } else {
                    self.note(format!("{error} — Ctrl-R to reconnect"), true);
                }
            }
            Event::History { gen, conversation_id, limit, result } if gen == self.gen && self.current.as_deref() == Some(conversation_id.as_str()) => {
                self.loading_history = false;
                match result {
                    Ok((messages, has_more)) => {
                        // One page, rebased: persisted rows replace by identity in
                        // history order, live-only rows stay after them. Events are
                        // applied in order on this thread, so a stale page cannot
                        // drop newer live fragments.
                        self.acc.rebase(&messages, true);
                        self.last_total = None;
                        if self.turn_running {
                            // Older rows shifted ours: the attempt starts after its message.
                            let otid = self.in_flight.as_ref().map(|f| f.1.as_str());
                            self.attempt_mark = otid.and_then(|o| self.acc.after_user(o)).unwrap_or(self.acc.len());
                        }
                        self.history_limit = limit;
                        self.has_more = has_more;
                        self.notice = None;
                    }
                    Err(e) => self.note(format!("loading history failed: {e} — Ctrl-R reloads"), true),
                }
                if self.loop_status.as_deref() == Some("WAITING_ON_INPUT") {
                    self.try_reconcile();
                }
            }
            Event::Renamed(Ok((id, title))) => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == id) {
                    t.title = title;
                }
                self.note("renamed", false);
                self.request_catalog();
            }
            Event::Renamed(Err(e)) => self.note(format!("rename failed: {e}"), true),
            Event::Archived(Ok(id)) => {
                self.threads.retain(|t| t.id != id);
                self.note("archived", false);
                if self.current.as_deref() == Some(id.as_str()) {
                    if let Some(pin) = self.registry.pin.clone() {
                        self.current = None;
                        self.open(pin);
                    }
                }
                self.request_catalog();
            }
            Event::Archived(Err(e)) => self.note(format!("archive failed: {e}"), true),
            Event::Notice(s) => self.note(s, false),
            _ => {} // stale generation
        }
    }

    fn sync_selection(&mut self) {
        let idx = self.current.as_ref().and_then(|c| self.threads.iter().position(|t| &t.id == c));
        if self.focus != Focus::Sidebar || self.list.selected().is_none() {
            self.list.select(idx.or(if self.threads.is_empty() { None } else { Some(0) }));
        }
    }

    fn send(&mut self) {
        let text = self.composer.trim().to_string();
        if text.is_empty() {
            return;
        }
        if self.current.is_none() {
            if self.new_thread_mode && self.initial_open_done {
                self.first_send_create(text);
            } else {
                // Still resuming (or the thread list failed): never turn that
                // into a new thread.
                self.note("not connected to a thread yet — draft kept; Ctrl-R retries", true);
            }
            return;
        }
        self.send_existing(text, new_otid());
    }

    /// Ctrl-N: no conversation selected; the first send creates one.
    pub fn new_thread(&mut self) {
        if self.turn_running || self.reattached || self.creating || self.resolving || self.first_send.is_some() {
            self.note("wait for the current reply or creation to finish", true);
            return;
        }
        self.initial_open_done = true;
        self.gen += 1;
        self.reconnect = None;
        self.current = None;
        self.new_thread_mode = true;
        self.attached = false;
        self.last_total = None;
        self.acc.reset();
        self.has_more = false;
        self.turn_usage = None;
        self.loop_status = None;
        self.can_send = false;
        self.first_send = None;
        self.focus = Focus::Composer;
        let _ = self.tx.send(Cmd::Close);
        self.note("new thread: your first message creates it", false);
    }

    /// DESIGN thread catalog: record the intent, create, register, then send.
    /// The draft stays in the composer until the turn is actually sent.
    fn first_send_create(&mut self, text: String) {
        if self.creating || self.resolving {
            self.note("still creating the thread…", false);
            return;
        }
        if let Some(id) = self.unregistered_id.take() {
            self.first_send = Some(FirstSend::new(text));
            self.register_created(id);
            return;
        }
        self.claim_abandoned();
        if self.intent.is_some() {
            // An earlier create is unresolved: settle it before creating again.
            self.first_send = Some(FirstSend::new(text));
            self.note("checking whether the earlier thread creation went through…", false);
            self.resolve();
            return;
        }
        let title = title_from_draft(&text);
        if let Err(e) = self.begin_intent(title.clone()) {
            self.note(format!("cannot record the new thread locally ({e}); draft kept"), true);
            return;
        }
        self.creating = true;
        self.first_send = Some(FirstSend::new(text));
        self.note("creating thread…", false);
        let _ = self.tx.send(Cmd::Create { summary: title });
    }

    /// Register a created thread in local state, then open it; the pending
    /// first send goes out on `Opened`.
    fn register_created(&mut self, id: String) {
        let intent_id = self.intent.as_ref().map(|p| p.id.clone());
        let saved = match &self.state_path {
            Some(path) => self.state.register(path, &id, intent_id.as_deref()),
            None => {
                self.state.add_created(std::slice::from_ref(&id));
                Ok(())
            }
        };
        if let Err(e) = saved {
            // Registration cannot finish: keep the draft, do not send; the next
            // Enter retries registering this id (never a second create).
            self.unregistered_id = Some(id.clone());
            self.first_send = None;
            self.note(format!("created {id} but could not register it ({}); draft kept", e.kind()), true);
            return;
        }
        self.drop_intent();
        if !self.registry.threads.contains(&id) {
            self.registry.threads.push(id.clone());
        }
        self.request_catalog();
        if let Some(f) = self.first_send.as_mut() {
            f.target = Some(id.clone());
            self.open(id);
        }
    }

    fn send_existing(&mut self, text: String, otid: String) {
        if !self.can_send {
            self.note("not connected — Ctrl-R to reconnect (draft kept)", true);
            return;
        }
        if self.turn_running {
            self.note("a reply is already in progress", true);
            return;
        }
        if self.attached {
            self.note("a reply is already in progress in this thread; send when it finishes (draft kept)", true);
            return;
        }
        self.in_flight = Some((text.clone(), otid.clone()));
        self.acc.add_user(&text, &otid);
        self.attempt_mark = self.acc.len();
        self.turn_running = true;
        self.turn_usage = None;
        self.scroll_back = 0;
        self.clear_sent(&text);
        let _ = self.tx.send(Cmd::Send { gen: self.gen, text, otid });
    }

    fn load_older(&mut self) {
        if self.loading_history || !self.can_send {
            return;
        }
        if !self.has_more || self.history_limit >= crate::worker::HISTORY_CAP {
            self.note(if self.has_more { "history is bounded at the 1,000 newest messages" } else { "no older messages" }, false);
            return;
        }
        self.loading_history = true;
        let limit = crate::worker::next_history_limit(self.history_limit);
        self.note(format!("loading the {limit} newest messages…"), false);
        let _ = self.tx.send(Cmd::LoadOlder { gen: self.gen, limit });
    }

    fn on_prompt_key(&mut self, k: KeyEvent) {
        let Some(prompt) = self.prompt.as_mut() else { return };
        match (prompt, k.code) {
            (_, KeyCode::Esc) => self.prompt = None,
            (Prompt::Rename { buf, .. }, KeyCode::Backspace) => {
                buf.pop();
            }
            (Prompt::Rename { buf, .. }, KeyCode::Char(c)) if !k.modifiers.contains(KeyModifiers::CONTROL) => buf.push(c),
            (Prompt::Rename { id, buf }, KeyCode::Enter) => {
                match crate::worker::clean_summary(buf) {
                    Some(summary) => {
                        let _ = self.tx.send(Cmd::Rename { conversation_id: id.clone(), summary });
                        self.prompt = None;
                    }
                    None => self.note("a title is required", true),
                }
            }
            (Prompt::Archive { id, .. }, KeyCode::Char('y')) => {
                let _ = self.tx.send(Cmd::Archive { conversation_id: id.clone() });
                self.prompt = None;
            }
            (Prompt::Archive { .. }, _) => self.prompt = None,
            _ => {}
        }
    }

    /// Bracketed paste: text only, never a submit.
    pub fn on_paste(&mut self, s: &str) {
        self.quit_armed = false;
        let s = s.replace("\r\n", "\n").replace('\r', "\n");
        match &mut self.prompt {
            Some(Prompt::Rename { buf, .. }) => buf.push_str(&s.replace('\n', " ")),
            Some(Prompt::Archive { .. }) => {}
            None => {
                self.focus = Focus::Composer;
                self.insert(&s);
            }
        }
    }

    fn insert(&mut self, s: &str) {
        self.composer.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    fn prev_char(&self) -> usize {
        self.composer[..self.cursor].char_indices().last().map(|(i, _)| i).unwrap_or(0)
    }

    fn line_start(&self) -> usize {
        self.composer[..self.cursor].rfind('\n').map(|i| i + 1).unwrap_or(0)
    }

    fn line_end(&self) -> usize {
        self.composer[self.cursor..].find('\n').map(|i| self.cursor + i).unwrap_or(self.composer.len())
    }

    /// Move to the same column (in characters) of a line starting at `start`.
    fn to_column(&mut self, start: usize, col: usize) {
        let line = self.composer[start..].split('\n').next().unwrap_or("");
        self.cursor = start + line.char_indices().nth(col).map(|(i, _)| i).unwrap_or(line.len());
    }

    fn delete_to(&mut self, from: usize) {
        self.composer.replace_range(from..self.cursor, "");
        self.cursor = from;
    }

    fn on_composer_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match (k.code, ctrl) {
            // Shift-Enter is the newline (Alt-Enter belongs to the compositor);
            // Ctrl-J is the same for terminals without the kitty keyboard
            // protocol, where Shift-Enter arrives as a bare Enter.
            (KeyCode::Enter, _) if k.modifiers == KeyModifiers::SHIFT => self.insert("\n"),
            (KeyCode::Char('j'), true) => self.insert("\n"),
            // Any other modified Enter (Alt, Ctrl, Super) does nothing: never
            // a send the user did not mean.
            (KeyCode::Enter, _) if !k.modifiers.is_empty() => {}
            (KeyCode::Enter, _) => self.send(),
            (KeyCode::Backspace, _) => self.delete_to(self.prev_char()),
            (KeyCode::Delete, _) => {
                if let Some(c) = self.composer[self.cursor..].chars().next() {
                    self.composer.replace_range(self.cursor..self.cursor + c.len_utf8(), "");
                }
            }
            (KeyCode::Left, _) => self.cursor = self.prev_char(),
            (KeyCode::Right, _) => {
                if let Some(c) = self.composer[self.cursor..].chars().next() {
                    self.cursor += c.len_utf8();
                }
            }
            (KeyCode::Home, _) | (KeyCode::Char('a'), true) => self.cursor = self.line_start(),
            (KeyCode::End, _) | (KeyCode::Char('e'), true) => self.cursor = self.line_end(),
            (KeyCode::Up, _) => {
                let start = self.line_start();
                if start > 0 {
                    let col = self.composer[start..self.cursor].chars().count();
                    let prev = self.composer[..start - 1].rfind('\n').map(|i| i + 1).unwrap_or(0);
                    self.to_column(prev, col);
                }
            }
            (KeyCode::Down, _) => {
                let end = self.line_end();
                if end < self.composer.len() {
                    let col = self.composer[self.line_start()..self.cursor].chars().count();
                    self.to_column(end + 1, col);
                }
            }
            (KeyCode::Char('u'), true) => self.delete_to(self.line_start()),
            (KeyCode::Char('w'), true) => {
                let head = self.composer[..self.cursor].trim_end();
                let from = head.rfind(char::is_whitespace).map(|i| i + head[i..].chars().next().map_or(1, char::len_utf8)).unwrap_or(0);
                self.delete_to(from);
            }
            (KeyCode::Char(c), false) => self.insert(c.encode_utf8(&mut [0; 4])),
            _ => {}
        }
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar_visible.toggle();
        if !self.sidebar_visible.visible() && self.focus == Focus::Sidebar {
            self.focus = Focus::Composer;
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if !(ctrl && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('q'))) {
            self.quit_armed = false;
        }
        if ctrl && k.code == KeyCode::Char('b') {
            self.toggle_sidebar();
            return;
        }
        if self.prompt.is_some() && !(ctrl && matches!(k.code, KeyCode::Char('c'))) {
            self.on_prompt_key(k);
            return;
        }
        match (k.code, ctrl) {
            (KeyCode::Char('c') | KeyCode::Char('q'), true) => {
                if self.quit_armed || (self.composer.trim().is_empty() && !self.turn_running && !self.reattached) {
                    self.quit = true;
                } else {
                    self.quit_armed = true;
                    self.note(if self.turn_running || self.reattached { "a reply is running and quitting stops it — Esc stops, Ctrl-C again quits" } else { "unsent draft — Ctrl-C again quits" }, true);
                }
            }

            (KeyCode::Char('o'), true) => self.load_older(),
            (KeyCode::Char('n'), true) => self.new_thread(),
            (KeyCode::Char('r'), true) => {
                if let Some(id) = self.current.clone() {
                    // Also the way out of a turn whose end never arrived. The
                    // replayed loop status re-gates sending if it still runs.
                    self.reattached |= self.turn_running;
                    self.turn_running = false;
                    self.in_flight = None;
                    self.open(id);
                }
                // Not "reconnected" until both halves resolve; each is reported.
                let chat = self.current.is_some().then_some((self.gen, Half::Pending));
                self.request_catalog();
                self.reconnect = Some(Reconnect { chat, threads_seq: self.catalog_sent, threads: Half::Pending });
                self.report_reconnect();
            }
            (KeyCode::Esc, _) if self.turn_running || self.reattached => {
                self.note("stopping…", false);
                let _ = self.tx.send(Cmd::Interrupt { gen: self.gen });
            }
            (KeyCode::Tab, _) | (KeyCode::BackTab, _) => {
                self.focus = if self.focus == Focus::Sidebar {
                    Focus::Composer
                } else if self.sidebar_visible.visible() {
                    Focus::Sidebar
                } else {
                    Focus::Composer
                };
            }
            (KeyCode::PageUp, _) => self.scroll_back += 10,
            (KeyCode::PageDown, _) => self.scroll_back = self.scroll_back.saturating_sub(10),
            (KeyCode::End, true) => self.scroll_back = 0,
            (KeyCode::Enter | KeyCode::Char('a'), _) if self.focus == Focus::Sidebar && self.first_send.is_some() => {
                self.note("wait for the new thread to open — draft kept", true);
            }
            _ if self.focus == Focus::Sidebar => match k.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    let i = self.list.selected().unwrap_or(0).saturating_sub(1);
                    self.list.select(Some(i));
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    let n = self.threads.len();
                    let i = (self.list.selected().unwrap_or(0) + 1).min(n.saturating_sub(1));
                    self.list.select(Some(i));
                }
                KeyCode::Enter => {
                    if let Some(t) = self.list.selected().and_then(|i| self.threads.get(i)) {
                        let id = t.id.clone();
                        self.open(id);
                        self.focus = Focus::Composer;
                    }
                }
                KeyCode::Char('r') => {
                    if let Some(t) = self.list.selected().and_then(|i| self.threads.get(i)) {
                        self.prompt = Some(Prompt::Rename { id: t.id.clone(), buf: t.title.clone() });
                    }
                }
                KeyCode::Char('a') => {
                    if let Some(t) = self.list.selected().and_then(|i| self.threads.get(i)) {
                        if t.pinned || self.registry.pin.as_deref() == Some(t.id.as_str()) {
                            self.note("the porch pin cannot be archived", true);
                        } else {
                            self.prompt = Some(Prompt::Archive { id: t.id.clone(), title: t.title.clone() });
                        }
                    }
                }
                _ => {}
            },
            _ => self.on_composer_key(k),
        }
    }

    pub fn draw(&mut self, f: &mut Frame) {
        self.catalog_drawn = self.catalog_label(Instant::now());
        let area = f.area();
        f.render_widget(Block::default().style(Style::default().bg(CHARCOAL).fg(CREAM)), area);
        let status_lines = self.status_lines(area.width as usize);
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(status_lines.len() as u16)])
            .split(area);
        let side_w = if area.width < 70 || !self.sidebar_visible.visible() { 0 } else { 30 };
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(side_w), Constraint::Min(20)])
            .split(rows[0]);
        if side_w > 0 {
            self.draw_sidebar(f, cols[0]);
        }
        // Height follows the wrapped rows (not the logical lines), so text
        // past the box width stays visible as it is typed.
        let view = self.composer_view();
        // Prompts are append-only, so their caret is at the end of the shown
        // text; the composer's caret is the editing cursor.
        let caret_at = if self.prompt.is_some() { view.0.len() } else { self.cursor };
        let layout = composer_layout(&view.0, caret_at, cols[1].width as usize);
        let composer_h = layout.lines.len().clamp(1, COMPOSER_MAX_ROWS) as u16 + 2;
        let main = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(composer_h)])
            .split(cols[1]);
        self.draw_transcript(f, main[0]);
        self.draw_composer(f, main[1], view, layout);
        f.render_widget(
            Paragraph::new(status_lines).style(Style::default().bg(CHARCOAL3).fg(CREAM)),
            rows[1],
        );
    }

    fn draw_sidebar(&mut self, f: &mut Frame, r: Rect) {
        let items: Vec<ListItem> = self
            .threads
            .iter()
            .map(|t| {
                let mark = if t.pinned { "◆ " } else { "  " };
                let open = self.current.as_deref() == Some(t.id.as_str());
                let style = if open { Style::default().fg(AMBER) } else { Style::default().fg(CREAM) };
                ListItem::new(Line::from(vec![Span::styled(mark, Style::default().fg(AMBER)), Span::styled(t.title.clone(), style)]))
            })
            .collect();
        let border = if self.focus == Focus::Sidebar { AMBER } else { CHARCOAL3 };
        let now = Instant::now();
        let title = match &self.catalog {
            Catalog::Ready { .. } => " threads ".to_string(),
            Catalog::Stale { since, .. } => format!(" threads · stale {} ", age(now.saturating_duration_since(*since))),
            Catalog::Failed { .. } => " threads · failed ".to_string(),
            Catalog::Unknown | Catalog::Loading { .. } => " threads · loading… ".to_string(),
        };
        let list = List::new(items)
            .block(Block::default().borders(Borders::RIGHT).border_style(Style::default().fg(border)).title(title))
            .style(Style::default().bg(CHARCOAL2))
            .highlight_style(Style::default().bg(CHARCOAL3).add_modifier(Modifier::BOLD));
        f.render_stateful_widget(list, r, &mut self.list);
    }

    fn transcript_lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut out: Vec<Line<'static>> = Vec::new();
        if let Some(h) = history_header(self.has_more, self.history_limit, self.loading_history) {
            out.push(Line::styled(h, Style::default().fg(DIM)));
            out.push(Line::raw(""));
        }
        for row in self.acc.rows() {
            match row {
                Row::Text { kind, text, .. } => {
                    let (label, style) = match kind {
                        Kind::User => ("you", Style::default().fg(AMBER).add_modifier(Modifier::BOLD)),
                        Kind::Assistant => ("puck", Style::default().fg(CREAM).add_modifier(Modifier::BOLD)),
                        Kind::Reasoning => ("thinking", Style::default().fg(DIM).add_modifier(Modifier::ITALIC)),
                    };
                    let body = if *kind == Kind::Reasoning { Style::default().fg(DIM).add_modifier(Modifier::ITALIC) } else { Style::default().fg(CREAM) };
                    out.push(Line::styled(label.to_string(), style));
                    for l in wrap(text, width.saturating_sub(2)) {
                        out.push(Line::styled(format!("  {l}"), body));
                    }
                    out.push(Line::raw(""));
                }
                Row::Tool { tool_name, input, raw_arguments, result, status, .. } => {
                    let (glyph, color) = match status {
                        ToolStatus::Streaming => ("…", DIM),
                        ToolStatus::Ready => ("▸", AMBER),
                        ToolStatus::Complete if result.as_ref().is_some_and(|r| r.1) => ("✗", RED),
                        ToolStatus::Complete => ("✓", AMBER),
                        ToolStatus::Failed => ("✗", RED),
                    };
                    let args = match input.as_object() {
                        Some(o) if !o.is_empty() => serde_json::to_string(input).unwrap_or_default(),
                        _ => raw_arguments.clone().unwrap_or_default(),
                    };
                    let head = format!("{glyph} {tool_name} {}", one_line(preview(&args), width.saturating_sub(tool_name.len() + 4)));
                    out.push(Line::styled(head, Style::default().fg(color)));
                    if let Some((content, _)) = result {
                        let first = one_line(&crate::transcript::strip_injected(preview(content)), width.saturating_sub(6));
                        if !first.is_empty() {
                            out.push(Line::styled(format!("    → {first}"), Style::default().fg(DIM)));
                        }
                    }
                }
            }
        }
        if self.turn_running || self.attached {
            out.push(Line::styled("  …".to_string(), Style::default().fg(AMBER)));
        }
        out
    }

    fn draw_transcript(&mut self, f: &mut Frame, r: Rect) {
        let lines = self.transcript_lines(r.width as usize);
        let h = r.height as usize;
        // Reading back: new lines at the bottom do not move the view. (Older
        // pages are prepended; they reset the anchor and need no correction.)
        if let (Some(prev), true) = (self.last_total, self.scroll_back > 0) {
            self.scroll_back += lines.len().saturating_sub(prev);
        }
        self.last_total = Some(lines.len());
        let max_back = lines.len().saturating_sub(h);
        self.scroll_back = self.scroll_back.min(max_back);
        let start = lines.len().saturating_sub(h + self.scroll_back);
        let view: Vec<Line> = lines.into_iter().skip(start).take(h).collect();
        f.render_widget(Paragraph::new(view).style(Style::default().bg(CHARCOAL)), r);
    }

    /// What the composer box shows: text, title, border colour, and whether
    /// the terminal cursor belongs at the end of the text.
    fn composer_view(&self) -> (String, String, Color, bool) {
        let border = if self.focus == Focus::Composer { AMBER } else { CHARCOAL3 };
        // No thread and not new-thread mode: say what the thread list is
        // doing instead of looking like new-thread mode (Enter would not
        // create a thread here anyway).
        let waiting = self.current.is_none() && !self.new_thread_mode && !self.turn_running && !self.reattached && !self.attached && !self.creating && !self.resolving;
        let waited = |since: &Instant| Instant::now().saturating_duration_since(*since);
        let catalog_title = match &self.catalog {
            _ if !waiting => None,
            Catalog::Loading { retry: true, since } => Some(format!(" thread list failed once; retrying… {} · draft kept · Ctrl-R retries ", age(waited(since)))),
            Catalog::Loading { since, .. } if waited(since) >= CATALOG_SLOW => Some(format!(" still loading the thread list… {} · draft kept · Ctrl-R retries ", age(waited(since)))),
            Catalog::Failed { error, .. } => Some(format!(" thread list failed: {} · draft kept · Ctrl-R retries ", one_line(error, 60))),
            _ => None,
        };
        let title = if let Some(t) = &catalog_title {
            t.as_str()
        } else if self.turn_running {
            " puck is replying… · Esc stops "
        } else if self.reattached {
            " puck is replying… · Esc stops "
        } else if self.attached {
            " a reply is running in this thread "
        } else if self.creating || self.resolving {
            " creating thread… (draft kept) "
        } else if self.current.is_none() && self.conn == Conn::Connecting && !self.new_thread_mode {
            " connecting… "
        } else if self.new_thread_mode || self.current.is_none() {
            " new thread · Enter creates it and sends · Shift-Enter newline · Tab threads "
        } else if self.can_send {
            " message · Enter send · Shift-Enter newline · Tab threads · Ctrl-O older · Ctrl-N new · Ctrl-B sidebar "
        } else {
            " offline · Ctrl-R reconnect "
        };
        match &self.prompt {
            Some(Prompt::Rename { buf, .. }) => (buf.clone(), " rename thread · Enter save · Esc cancel ".to_string(), AMBER, true),
            Some(Prompt::Archive { title, .. }) => (format!("Archive \"{title}\"? y = archive, any other key cancels"), " archive thread ".to_string(), RED, false),
            None => (self.composer.clone(), title.to_string(), border, self.focus == Focus::Composer),
        }
    }

    /// The composer is laid out by `composer_layout`, so the rows drawn and
    /// the cursor cell come from one computation. The box grows to
    /// `COMPOSER_MAX_ROWS` text rows, then scrolls to keep the cursor row in
    /// view.
    fn draw_composer(&self, f: &mut Frame, r: Rect, view: (String, String, Color, bool), layout: ComposerLayout) {
        let (_, title, border, show_cursor) = view;
        let visible = r.height.saturating_sub(2) as usize;
        let offset = (layout.cursor.0 + 1).saturating_sub(visible);
        let lines: Vec<Line> = layout.lines.into_iter().skip(offset).take(visible).map(Line::raw).collect();
        let p = Paragraph::new(lines)
            .block(Block::default().borders(Borders::TOP | Borders::BOTTOM).border_style(Style::default().fg(border)).title(title))
            .style(Style::default().bg(CHARCOAL2).fg(CREAM));
        f.render_widget(p, r);
        if show_cursor && visible > 0 {
            let (row, col) = layout.cursor;
            f.set_cursor_position((r.x + col as u16, r.y + 1 + (row - offset) as u16));
        }
    }

    /// `online | model | ctx 24k/128k (19%) | last turn 3.2k in / 640 out | —`
    /// Only fields the protocol actually delivered; `—` otherwise.
    fn status_lines(&self, width: usize) -> Vec<Line<'static>> {
        let conn = match self.conn {
            Conn::Online if self.turn_running => "replying".to_string(),
            Conn::Online => "online".to_string(),
            Conn::Connecting => "connecting".to_string(),
            Conn::Offline => "offline".to_string(),
        };
        let stale = if self.usage_stale { " (stale)" } else { "" };
        let model = self.model.clone().unwrap_or_else(|| "—".into());
        let ctx_used = self.turn_usage.as_ref().and_then(|u| u.context_tokens);
        let ctx = match (ctx_used, self.context_window) {
            (Some(u), Some(w)) if w > 0 => format!("ctx {}/{} ({}%)", k(u), k(w), u * 100 / w),
            (None, Some(w)) => format!("ctx —/{}", k(w)),
            _ => "ctx —".into(),
        };
        let turn = |label: &str, u: &Usage| match (input_tokens(u), u.completion_tokens) {
            (None, None) => format!("{label} —"),
            (p, c) => format!(
                "{label} {} in / {} out",
                p.map(k).unwrap_or_else(|| "—".into()),
                c.map(k).unwrap_or_else(|| "—".into())
            ),
        };
        let tokens = match (&self.turn_usage, self.turn_running) {
            (Some(u), true) => turn("this turn", u),
            (Some(u), false) => turn("last turn", u),
            (None, _) => "last turn —".into(),
        };
        // Authoritative cost only (api_cost_usd); no local rate table yet, so
        // no `~$` estimate is shown.
        let cost = match self.turn_usage.as_ref().and_then(|u| u.api_cost_usd) {
            Some(c) => format!("${c:.4}"),
            None => "cost —".into(),
        };
        let loop_s = self.loop_status.clone().map(|s| s.to_lowercase()).unwrap_or_default();
        let mut parts = vec![conn, self.catalog_label(Instant::now()), format!("{model}{stale}"), ctx, tokens, cost];
        if !loop_s.is_empty() {
            parts.push(loop_s);
        }
        let joined = parts.join(" │ ");
        let mut lines: Vec<Line<'static>> = Vec::new();
        if joined.chars().count() + 1 <= width {
            lines.push(Line::raw(format!(" {joined}")));
        } else {
            let half = parts.len() / 2;
            lines.push(Line::raw(format!(" {}", parts[..half].join(" │ "))));
            lines.push(Line::raw(format!(" {}", parts[half..].join(" │ "))));
        }
        if let Some((n, err)) = &self.notice {
            lines.push(Line::styled(format!(" {}", one_line(n, width.saturating_sub(2))), Style::default().fg(if *err { RED } else { AMBER })));
        }
        lines
    }
}

/// New-thread title from the first message (the web chat does the same);
/// "Porch" is reserved for the pin.
pub fn title_from_draft(text: &str) -> String {
    let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let t = crate::worker::clean_summary(first).map(|t| t.chars().take(60).collect::<String>()).unwrap_or_default();
    if t.is_empty() || t.eq_ignore_ascii_case("porch") {
        "New conversation".into()
    } else {
        t
    }
}

/// Input shown on the strip: the server splits uncached `prompt_tokens` from
/// `cached_input_tokens` (live: 98 + 26,560); the recorded decision is to show
/// the total.
pub fn input_tokens(u: &Usage) -> Option<u64> {
    match (u.prompt_tokens, u.cached_input_tokens) {
        (None, None) => None,
        (p, c) => Some(p.unwrap_or(0) + c.unwrap_or(0)),
    }
}

/// The line above the transcript about how much history is shown.
pub fn history_header(has_more: bool, limit: u64, loading: bool) -> Option<String> {
    if loading {
        return Some("… loading older messages".into());
    }
    if !has_more {
        return None;
    }
    if limit >= crate::worker::HISTORY_CAP {
        Some(format!("history bounded: showing the newest {} messages (web cap)", fmt_thousands(limit)))
    } else {
        Some(format!("… showing the newest {limit} messages · Ctrl-O loads older"))
    }
}

/// Coarse age for status text: `45s`, `12m`, `3h`.
fn age(d: Duration) -> String {
    match d.as_secs() {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

fn fmt_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn k(n: u64) -> String {
    if n >= 10_000 {
        format!("{}k", n / 1000)
    } else if n >= 1000 {
        format!("{:.1}k", n as f64 / 1000.0)
    } else {
        n.to_string()
    }
}

fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    let mut w = 0;
    for ch in flat.chars() {
        let cw = ch.width().unwrap_or(0);
        if w + cw + 1 > max {
            out.push('…');
            return out;
        }
        w += cw;
        out.push(ch);
    }
    out
}

/// Enough of a tool payload for a one-line preview; results can be megabytes
/// and every frame would otherwise scan all of them.
fn preview(s: &str) -> &str {
    let mut end = s.len().min(4096);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Soft-wrap composer text to `width` display columns. Unlike `wrap` (used
/// for the transcript) it keeps every character, spaces included, so the
/// cursor moves on every keystroke: words move whole to the next row when
/// they fit there, longer words and runs of spaces break by character, and
/// wide characters never straddle the edge. Explicit newlines start rows.
/// When the text exactly fills its last row the cursor sits at the start of
/// a fresh row, never past the right edge.
///
/// `cursor` is the caret's byte offset in `text` (the end of the text for an
/// append-only caller): the returned cell is where that offset lands in the
/// wrapped rows, computed in the same pass so rows and cursor always agree.
pub fn composer_layout(text: &str, cursor: usize, width: usize) -> ComposerLayout {
    let width = width.max(1);
    let cursor = cursor.min(text.len());
    let mut lines: Vec<String> = Vec::new();
    let mut caret = (0usize, 0usize);
    let mut caret_set = cursor == 0;
    let mut off = 0usize; // byte offset in `text` of the next character
    for para in text.split('\n') {
        // The caret at the start of a paragraph: on the fresh row it begins.
        if !caret_set && cursor <= off {
            caret = (lines.len(), 0);
            caret_set = true;
        }
        let mut line = String::new();
        let mut lw = 0usize;
        let mut rest = para;
        while !rest.is_empty() {
            let space = rest.starts_with(' ');
            let end = rest.find(|c: char| (c == ' ') != space).unwrap_or(rest.len());
            let (token, tail) = rest.split_at(end);
            rest = tail;
            let tw: usize = token.chars().map(|c| c.width().unwrap_or(0)).sum();
            if !space && lw > 0 && lw + tw > width && tw <= width {
                lines.push(std::mem::take(&mut line));
                lw = 0;
            }
            for ch in token.chars() {
                let cw = ch.width().unwrap_or(0);
                if lw > 0 && lw + cw > width {
                    lines.push(std::mem::take(&mut line));
                    lw = 0;
                }
                // The caret before this character: on the row being built, at
                // its display width so far. The row being built has index
                // `lines.len()` until it is pushed.
                if !caret_set && cursor <= off {
                    caret = (lines.len(), lw);
                    caret_set = true;
                }
                line.push(ch);
                lw += cw;
                off += ch.len_utf8();
            }
        }
        // The caret at the end of a paragraph: end of its last row.
        if !caret_set && cursor <= off {
            caret = (lines.len(), lw);
            caret_set = true;
        }
        lines.push(line);
        off += 1; // the '\n' (one past the end after the last paragraph)
    }
    let row = lines.len() - 1;
    let col: usize = lines[row].chars().map(|c| c.width().unwrap_or(0)).sum();
    if col >= width {
        lines.push(String::new());
        if caret == (row, col) {
            caret = (row + 1, 0);
        }
    }
    ComposerLayout { lines, cursor: caret }
}

/// Word wrap by display width, preserving explicit newlines. Tabs become
/// spaces (the terminal buffer drops them, flattening indented code).
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let text = &text.replace('\t', "    ");
    let width = width.max(8);
    let mut out = Vec::new();
    for para in text.split('\n') {
        // Leading spaces are content (code, nested lists); continuation lines
        // start at the margin.
        let body = para.trim_start_matches(' ');
        let indent = (para.len() - body.len()).min(width / 2);
        let mut line = " ".repeat(indent);
        let mut lw = indent;
        let mut fresh = true; // nothing but indent on this line yet
        for word in body.split(' ') {
            let ww: usize = word.chars().map(|c| c.width().unwrap_or(0)).sum();
            if !fresh && lw + 1 + ww > width {
                out.push(std::mem::take(&mut line));
                lw = 0;
                fresh = true;
            }
            if !fresh {
                line.push(' ');
                lw += 1;
            }
            fresh = false;
            if lw + ww > width {
                for ch in word.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if lw + cw > width {
                        out.push(std::mem::take(&mut line));
                        lw = 0;
                    }
                    line.push(ch);
                    lw += cw;
                }
            } else {
                line.push_str(word);
                lw += ww;
            }
        }
        out.push(line);
    }
    out
}

/// Text rows the composer grows to before it scrolls.
const COMPOSER_MAX_ROWS: usize = 6;

/// The composer's soft-wrapped rows and the caret cell `(row, col)`, from one
/// pass so they always agree.
#[derive(Debug, PartialEq)]
pub struct ComposerLayout {
    pub lines: Vec<String>,
    pub cursor: (usize, usize),
}

/// A fresh otid (UUID v4 shape) from the OS RNG; matches Puck Chat's
/// `[A-Za-z0-9-]{1,64}` check.
pub fn new_otid() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    } else {
        b = crate::transport::now_nanos().to_le_bytes().repeat(2).try_into().unwrap_or([7; 16]);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otid_shape() {
        let a = new_otid();
        assert_eq!(a.len(), 36);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        assert_ne!(a, new_otid());
    }

    #[test]
    fn wraps() {
        assert_eq!(wrap("aaa bbb ccc", 8), vec!["aaa bbb", "ccc"]);
        assert_eq!(wrap("x\ny", 8), vec!["x", "y"]);
    }

    #[test]
    fn input_total_is_prompt_plus_cached() {
        // Live run local-run-405: prompt 98, cached 26,560.
        let u = Usage { prompt_tokens: Some(98), cached_input_tokens: Some(26560), ..Default::default() };
        assert_eq!(input_tokens(&u), Some(26658));
        // Two-run aggregate from local-conv-380: 26,717 + 26,560.
        let agg = Usage { prompt_tokens: Some(26717), cached_input_tokens: Some(26560), ..Default::default() };
        assert_eq!(input_tokens(&agg), Some(53277));
        assert_eq!(input_tokens(&Usage { prompt_tokens: Some(5), ..Default::default() }), Some(5));
        assert_eq!(input_tokens(&Usage::default()), None);
    }

    #[test]
    fn history_paging_and_bounded_header() {
        use crate::worker::next_history_limit;
        let pages: Vec<u64> = std::iter::successors(Some(100u64), |&l| (l < 1000).then(|| next_history_limit(l))).collect();
        assert_eq!(pages, vec![100, 200, 300, 400, 500, 600, 700, 800, 900, 1000]);
        assert_eq!(next_history_limit(1000), 1000);
        assert_eq!(history_header(false, 100, false), None);
        assert_eq!(history_header(true, 300, false).unwrap(), "… showing the newest 300 messages · Ctrl-O loads older");
        assert_eq!(history_header(true, 1000, false).unwrap(), "history bounded: showing the newest 1,000 messages (web cap)");
    }

    fn harness(tag: &str) -> (App, std::sync::mpsc::Receiver<Cmd>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("stoop-chat-app-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        let (tx, rx) = std::sync::mpsc::channel();
        let reg = Registry { pin: Some("local-conv-361".into()), threads: vec![] };
        let mut app = App::new(tx, reg, LocalState::default(), Some(path));
        app.initial_open_done = true;
        (app, rx, dir)
    }

    fn drain(rx: &std::sync::mpsc::Receiver<Cmd>) -> Vec<Cmd> {
        rx.try_iter().collect()
    }

    #[test]
    fn headless_turn_leaves_interactive_resume_target_untouched() {
        let (mut interactive, interactive_rx, dir) = harness("resume");
        let path = dir.join("state.json");
        let pin = interactive.registry.pin.clone().unwrap();
        let remembered = "local-conv-500";
        interactive.open(remembered.into());
        interactive.on_event(opened(interactive.gen, remembered));
        let before = std::fs::read(&path).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let mut headless = App::new(tx, interactive.registry.clone(), LocalState::default(), None);
        headless.new_thread();
        headless.submit("scheduled fixture");
        headless.on_event(Event::Created(Ok("local-conv-501".into())));
        headless.on_event(opened(headless.gen, "local-conv-501"));
        assert!(drain(&rx).iter().any(|cmd| matches!(cmd, Cmd::Send { .. })));
        assert_eq!(std::fs::read(&path).unwrap(), before);

        let (tx, rx) = std::sync::mpsc::channel();
        let mut relaunched = App::new(tx, interactive.registry, LocalState::load(&path), Some(path));
        relaunched.start();
        assert!(matches!(drain(&rx).as_slice(), [Cmd::Catalog]));
        let thread = |id: &str, pinned| Thread {
            id: id.into(), title: id.into(), pinned, last_message_at: None,
        };
        relaunched.on_event(Event::Catalog(Ok(vec![thread(&pin, true), thread(remembered, false)])));
        assert!(matches!(drain(&rx).as_slice(), [Cmd::Open { conversation_id, .. }] if conversation_id == remembered));
        assert!(matches!(drain(&interactive_rx).as_slice(), [Cmd::Open { .. }]));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn opened(gen: u64, id: &str) -> Event {
        Event::Opened {
            gen, conversation_id: id.into(), model: None, context_window: None,
            messages: vec![], has_more: false,
        }
    }

    #[test]
    fn startup_recovery_registers_a_thread_without_selecting_it() {
        let (mut app, rx, dir) = harness("startup-recovery");
        app.open("local-conv-361".into());
        app.on_event(opened(app.gen, "local-conv-361"));
        drain(&rx);
        app.on_event(Event::CreateResolved(Ok(Some("local-conv-501".into()))));
        assert!(app.is_registered("local-conv-501"));
        assert!(matches!(drain(&rx).as_slice(), [Cmd::Catalog]));
        assert_eq!(LocalState::load(&dir.join("state.json")).last_conversation_id.as_deref(), Some("local-conv-361"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn first_send_cannot_be_redirected_from_the_sidebar() {
        let (mut app, rx, dir) = harness("redirect");
        let pin = app.registry.pin.clone().unwrap();
        app.on_event(Event::Catalog(Ok(vec![Thread {
            id: pin, title: "Pin".into(), pinned: true, last_message_at: None,
        }])));
        app.new_thread();
        app.submit("draft for the new thread");
        app.on_event(Event::Created(Ok("local-conv-500".into())));
        let gen = app.gen;
        drain(&rx);

        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(drain(&rx).is_empty());
        app.on_event(opened(gen, "local-conv-500"));
        assert!(matches!(drain(&rx).as_slice(), [Cmd::Send { gen: sent_gen, .. }] if *sent_gen == gen));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn first_send_creates_registers_then_sends() {
        let (mut app, rx, dir) = harness("ok");
        app.new_thread();
        drain(&rx);
        app.submit("hello puck\nsecond line");
        let cmds = drain(&rx);
        assert!(matches!(cmds.as_slice(), [Cmd::Create { summary }] if summary == "hello puck"));
        assert!(app.pending_create_recorded(), "intent written before create");
        assert!(!app.composer_empty(), "draft kept until the thread exists");
        // Intent is on disk, not only in memory.
        assert!(!LocalState::load(&dir.join("state.json")).pending_creates.is_empty());

        app.on_event(Event::Created(Ok("local-conv-500".into())));
        assert!(app.is_registered("local-conv-500"));
        assert_eq!(LocalState::load(&dir.join("state.json")).created_conversation_ids, vec!["local-conv-500".to_string()]);
        let cmds = drain(&rx);
        let gen = cmds.iter().find_map(|c| match c { Cmd::Open { conversation_id, gen } if conversation_id == "local-conv-500" => Some(*gen), _ => None }).expect("opens the new thread");
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Send { .. })), "no send before the thread is open");

        app.on_event(Event::Opened { gen, conversation_id: "local-conv-500".into(), model: None, context_window: None, messages: vec![], has_more: false });
        let cmds = drain(&rx);
        assert!(matches!(cmds.as_slice(), [Cmd::Send { text, .. }] if text == "hello puck\nsecond line"));
        assert!(app.composer_empty() && app.replying());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn certain_failure_keeps_draft_and_clears_intent() {
        let (mut app, rx, dir) = harness("certain");
        app.new_thread();
        app.submit("draft");
        drain(&rx);
        app.on_event(Event::Created(Err(crate::worker::CreateFailure { error: "App Server unreachable".into(), uncertain: false })));
        assert!(!app.pending_create_recorded());
        assert!(!app.composer_empty());
        assert!(drain(&rx).is_empty(), "no resolve, no retry, no send");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn uncertain_failure_resolves_before_any_second_create() {
        let (mut app, rx, dir) = harness("uncertain");
        app.new_thread();
        app.submit("draft");
        drain(&rx);
        app.on_event(Event::Created(Err(crate::worker::CreateFailure { error: "timed out".into(), uncertain: true })));
        assert!(matches!(drain(&rx).as_slice(), [Cmd::ResolveCreate { intent }] if intent.title == "draft"));
        assert!(app.pending_create_recorded() && !app.composer_empty());
        // Enter again while resolving: still no create.
        app.submit("draft");
        assert!(drain(&rx).is_empty());
        // Resolved as "never created": now (and only now) a create is safe.
        app.on_event(Event::CreateResolved(Ok(None)));
        assert!(matches!(drain(&rx).as_slice(), [Cmd::Create { .. }]));
        // Resolved as found instead: register and open, no second create.
        let (mut app2, rx2, dir2) = harness("found");
        app2.new_thread();
        app2.submit("draft");
        app2.on_event(Event::Created(Err(crate::worker::CreateFailure { error: "timed out".into(), uncertain: true })));
        drain(&rx2);
        app2.on_event(Event::CreateResolved(Ok(Some("local-conv-501".into()))));
        let cmds = drain(&rx2);
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Create { .. })));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::Open { conversation_id, .. } if conversation_id == "local-conv-501")));
        assert!(app2.is_registered("local-conv-501"));
        let _ = (std::fs::remove_dir_all(dir), std::fs::remove_dir_all(dir2));
    }

    #[test]
    fn draft_titles() {
        assert_eq!(title_from_draft("  \nhello there\nmore"), "hello there");
        assert_eq!(title_from_draft("Porch"), "New conversation");
        assert_eq!(title_from_draft(&"x".repeat(90)).len(), 60);
    }

    fn key(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.on_key(key(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    #[test]
    fn shift_enter_and_ctrl_j_insert_a_newline_without_sending() {
        let (mut app, rx, dir) = harness("keys-nl");
        app.new_thread();
        drain(&rx);
        type_str(&mut app, "one");
        app.on_key(key(KeyCode::Enter, KeyModifiers::SHIFT));
        type_str(&mut app, "two");
        app.on_key(key(KeyCode::Char('j'), KeyModifiers::CONTROL));
        type_str(&mut app, "three");
        assert_eq!(app.composer, "one\ntwo\nthree");
        assert!(drain(&rx).is_empty(), "a newline never sends");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn alt_enter_neither_newlines_nor_sends() {
        let (mut app, rx, dir) = harness("keys-alt");
        app.new_thread();
        drain(&rx);
        type_str(&mut app, "draft");
        for m in [KeyModifiers::ALT, KeyModifiers::CONTROL, KeyModifiers::ALT | KeyModifiers::SHIFT] {
            app.on_key(key(KeyCode::Enter, m));
        }
        assert_eq!(app.composer, "draft");
        assert!(drain(&rx).is_empty());
        // Plain Enter still sends (here: the first send creates the thread).
        app.on_key(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(drain(&rx).as_slice(), [Cmd::Create { summary }] if summary == "draft"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn composer_wraps_and_keeps_every_character() {
        let l = composer_layout("hello there world", 17, 10);
        assert_eq!(l.lines, vec!["hello ", "there ", "world"]);
        assert_eq!(l.cursor, (2, 5));
        // Nothing is dropped: spaces at the edge are kept, so typing one
        // always moves the cursor.
        for text in ["aaaaaaaaaa   b", "a  b   c    d", "word  ", "x\n\ny  z"] {
            let l = composer_layout(text, text.len(), 4);
            assert_eq!(l.lines.concat(), text.replace('\n', ""), "{text:?}");
            assert!(l.lines.iter().all(|s| s.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>() <= 4), "{text:?}");
        }
        // Explicit newlines start rows; a trailing newline puts the cursor on
        // the empty row.
        assert_eq!(composer_layout("a\nb\n", 4, 10), ComposerLayout { lines: vec!["a".into(), "b".into(), "".into()], cursor: (2, 0) });
        // A word longer than the row breaks by character.
        assert_eq!(composer_layout("abcdefghij", 10, 4).lines, vec!["abcd", "efgh", "ij"]);
        assert_eq!(composer_layout("", 0, 10).cursor, (0, 0));
        // A caret mid-text lands at its own wrapped cell, not the text's end.
        let l = composer_layout("hello there world", 8, 10);
        assert_eq!(l.cursor, (1, 2), "caret before the 'e' of \"there\"");
        let l = composer_layout("a\nb", 1, 10);
        assert_eq!(l.cursor, (0, 1), "caret before the newline: end of row 0");
        let l = composer_layout("a\nb", 2, 10);
        assert_eq!(l.cursor, (1, 0), "caret after the newline: start of row 1");
    }

    #[test]
    fn composer_cursor_never_passes_the_right_edge() {
        // Exactly full: the cursor moves to a fresh row, where the next
        // character will land.
        let l = composer_layout("abcd", 4, 4);
        assert_eq!((l.lines.len(), l.cursor), (2, (1, 0)));
        let l = composer_layout("ab cd", 5, 5);
        assert_eq!(l.cursor, (1, 0));
        // A caret parked mid-text on a row that then exactly fills: the caret
        // is at the next row's start, not past the right edge.
        let l = composer_layout("abcd ", 4, 4);
        assert_eq!(l.cursor, (1, 0));
        // Wide characters never straddle the edge.
        let l = composer_layout("ab日本", 8, 5);
        assert_eq!(l.lines, vec!["ab日", "本"]);
        assert_eq!(l.cursor, (1, 2));
        for n in 0..40 {
            let text = "ab 日本 c".repeat(n);
            let l = composer_layout(&text, text.len(), 7);
            assert!(l.cursor.1 < 7 && l.cursor.0 == l.lines.len() - 1, "n={n}");
        }
    }

    #[test]
    fn long_draft_stays_visible_with_the_cursor_after_it() {
        use ratatui::backend::TestBackend;
        let (mut app, _rx, dir) = harness("wrap-draw");
        app.new_thread();
        // 40 columns: no sidebar, so the composer is the full width.
        let mut term = ratatui::Terminal::new(TestBackend::new(40, 20)).unwrap();
        let draft = format!("{}END", "lorem ipsum dolor ".repeat(4));
        type_str(&mut app, &draft);
        term.draw(|f| app.draw(f)).unwrap();
        let layout = composer_layout(&draft, draft.len(), 40);
        assert!(layout.lines.len() > 1, "the draft is wider than the box");
        let buf = term.backend().buffer().clone();
        let row_text = |y: u16| (0..40).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>();
        let pos = term.get_cursor_position().unwrap();
        // The cursor sits right after "END", on a row that shows it.
        assert!(row_text(pos.y).trim_end().ends_with("END"), "{:?}", row_text(pos.y));
        assert_eq!(pos.x as usize, row_text(pos.y).trim_end().chars().count());
        // Typing past the box keeps scrolling: with far more text than the box
        // holds, the last row typed is still the cursor row.
        type_str(&mut app, &" more words".repeat(40));
        type_str(&mut app, " TAIL");
        term.draw(|f| app.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        let pos = term.get_cursor_position().unwrap();
        let row: String = (0..40).map(|x| buf[(x, pos.y)].symbol().to_string()).collect();
        assert!(row.trim_end().ends_with("TAIL"), "{row:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ctrl_b_toggles_sidebar_visibility() {
        let (mut app, _rx, dir) = harness("ctrl-b-toggle");
        assert!(app.sidebar_visible.visible());
        app.on_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(!app.sidebar_visible.visible());
        app.on_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(app.sidebar_visible.visible());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn collapsing_sidebar_moves_focus_to_composer_and_tab_stays() {
        let (mut app, _rx, dir) = harness("ctrl-b-focus");
        app.focus = Focus::Sidebar;
        app.on_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert!(!app.sidebar_visible.visible());
        assert!(app.focus == Focus::Composer);
        app.on_key(key(KeyCode::Tab, KeyModifiers::NONE));
        assert!(app.focus == Focus::Composer, "Tab must not move focus to a hidden sidebar");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sidebar_thread_title_rendered_when_expanded_absent_when_collapsed() {
        use ratatui::backend::TestBackend;
        let (mut app, _rx, dir) = harness("ctrl-b-render");
        app.threads = vec![Thread {
            id: "local-conv-999".into(), title: "SidebarTitleXYZ".into(), pinned: false, last_message_at: None,
        }];
        app.list.select(Some(0));
        let mut term = ratatui::Terminal::new(TestBackend::new(100, 30)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let screen = |term: &ratatui::Terminal<TestBackend>| term.backend().buffer().content().iter().map(|c| c.symbol().to_string()).collect::<String>();
        assert!(screen(&term).contains("SidebarTitleXYZ"), "expanded sidebar shows the thread title");
        app.on_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
        term.draw(|f| app.draw(f)).unwrap();
        assert!(!screen(&term).contains("SidebarTitleXYZ"), "collapsed sidebar hides the thread title");
        assert_eq!(app.list.selected(), Some(0), "selection survives collapse");
        app.on_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
        term.draw(|f| app.draw(f)).unwrap();
        assert!(screen(&term).contains("SidebarTitleXYZ"), "expanded again shows the thread title");
        assert_eq!(app.list.selected(), Some(0), "selection survives expand");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use crossterm::event::{KeyCode as C, KeyEvent as K, KeyModifiers as M};
    fn mk(tag: &str) -> (App, std::sync::mpsc::Receiver<Cmd>) {
        let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-state")).join(format!("{tag}-{}", std::process::id()));
        let (tx, rx) = std::sync::mpsc::channel();
        let reg = Registry { pin: Some("pin".into()), threads: vec![] };
        (App::new(tx, reg, LocalState::default(), Some(dir.join("state.json"))), rx)
    }
    fn key(app: &mut App, c: C, m: M) {
        app.on_key(K::new(c, m));
    }
    fn status(app: &mut App, s: &str) {
        let gen = app.gen;
        app.on_event(Event::LoopStatus { gen, status: s.into() });
    }
    fn opened(app: &mut App) {
        app.initial_open_done = true;
        app.open("pin".into());
        let gen = app.gen;
        app.on_event(Event::Opened { gen, conversation_id: "pin".into(), model: None, context_window: None, messages: vec![], has_more: false });
    }
    #[test]
    fn enter_before_catalog_must_not_create_a_thread() {
        let (mut app, rx) = mk("race");
        app.start();
        app.submit("hello"); // catalog not back yet
        assert!(!rx.try_iter().any(|c| matches!(c, Cmd::Create { .. })), "created a thread instead of using the resumed one");
    }
    #[test]
    fn enter_after_catalog_failure_must_not_create_a_thread() {
        let (mut app, rx) = mk("fail");
        app.start();
        app.on_event(Event::Catalog(Err("App Server unreachable".into())));
        app.submit("hello");
        assert!(!rx.try_iter().any(|c| matches!(c, Cmd::Create { .. })));
    }
    #[test]
    fn send_failure_keeps_draft() {
        let (mut app, _rx) = mk("sf");
        opened(&mut app);
        app.submit("precious");
        let gen = app.gen;
        app.on_event(Event::SendFailed { gen, error: "lease held".into() });
        assert_eq!(app.composer, "precious");
        assert!(app.rows().is_empty(), "optimistic row for a message that was never sent");
    }
    #[test]
    fn scroll_position_holds_while_streaming() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut app, _rx) = mk("scroll");
        opened(&mut app);
        let body: String = (0..200).map(|i| format!("line{i}\n")).collect();
        app.acc.add_user(&body, "o1");
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        app.scroll_back = 50;
        t.draw(|f| app.draw(f)).unwrap();
        let top = |t: &Terminal<TestBackend>| (31..60).map(|x| t.backend().buffer()[(x, 0)].symbol().to_string()).collect::<String>();
        let before = top(&t);
        app.acc.add_user("new\nmore\nlines", "o2");
        t.draw(|f| app.draw(f)).unwrap();
        assert_eq!(before, top(&t), "view moved under the reader");
    }
    #[test]
    fn composer_shows_the_line_being_typed() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut app, _rx) = mk("comp");
        opened(&mut app);
        app.set_composer((0..20).map(|i| format!("row{i}")).collect::<Vec<_>>().join("\n"));
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
        let screen: String = t.backend().buffer().content().iter().map(|c| c.symbol().to_string()).collect();
        assert!(screen.contains("row19"));
    }
    #[test]
    #[ignore = "timing; run with --release --ignored --nocapture"]
    fn frame_cost() {
        use ratatui::{backend::TestBackend, Terminal};
        let (mut app, _rx) = mk("perf");
        opened(&mut app);
        for i in 0..700 { app.acc.add_user(&"some words that wrap across the pane ".repeat(40), &format!("o{i}")); }
        for i in 0..300 {
            app.acc.apply(&SdkMsg::ToolResult { tool_call_id: format!("t{i}"), content: "word ".repeat(6000), is_error: false, run_id: None, seq_id: None });
        }
        let mut t = Terminal::new(TestBackend::new(140, 45)).unwrap();
        let t0 = std::time::Instant::now();
        for _ in 0..10 { t.draw(|f| app.draw(f)).unwrap(); }
        println!("FRAME {:?}", t0.elapsed() / 10);
    }
    #[test]
    fn paste_never_submits() {
        let (mut app, rx) = mk("paste");
        opened(&mut app);
        rx.try_iter().count();
        app.on_paste("line one\r\nline two\n");
        assert_eq!(app.composer, "line one\nline two\n");
        assert!(rx.try_iter().next().is_none());
    }
    #[test]
    fn reconnect_mid_turn_blocks_send_then_reloads() {
        let (mut app, rx) = mk("attach");
        opened(&mut app);
        status(&mut app, "PROCESSING_API_RESPONSE");
        rx.try_iter().count();
        app.submit("second message");
        assert!(rx.try_iter().next().is_none(), "sent into a running turn");
        assert_eq!(app.composer, "second message");
        status(&mut app, "WAITING_ON_INPUT");
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [Cmd::LoadOlder { limit: 100, .. }]));
        app.submit("second message");
        assert!(rx.try_iter().any(|c| matches!(c, Cmd::Send { .. })));
    }
    fn history(app: &mut App, result: Result<(Vec<serde_json::Value>, bool), String>) {
        let gen = app.gen;
        app.on_event(Event::History { gen, conversation_id: "pin".into(), limit: 100, result });
    }
    #[test]
    fn idle_during_load_older_still_reloads_afterwards() {
        let (mut app, rx) = mk("recon");
        opened(&mut app);
        status(&mut app, "PROCESSING_API_RESPONSE");
        app.has_more = true;
        key(&mut app, C::Char('o'), M::CONTROL);
        rx.try_iter().count();
        status(&mut app, "WAITING_ON_INPUT");
        assert!(rx.try_iter().next().is_none());
        history(&mut app, Ok((vec![], false))); // fetched before the turn ended
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [Cmd::LoadOlder { .. }]));
        history(&mut app, Ok((vec![], false)));
        assert!(rx.try_iter().next().is_none(), "reload loop");
    }
    #[test]
    fn a_page_during_the_turn_is_not_the_final_one() {
        let (mut app, rx) = mk("recon2");
        opened(&mut app);
        status(&mut app, "PROCESSING_API_RESPONSE");
        app.has_more = true;
        key(&mut app, C::Char('o'), M::CONTROL);
        history(&mut app, Err("timed out".into()));
        status(&mut app, "WAITING_ON_APPROVAL");
        rx.try_iter().count();
        status(&mut app, "WAITING_ON_INPUT");
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [Cmd::LoadOlder { .. }]));
    }
    #[test]
    fn failed_reconnect_with_kept_socket_replaces_fenced_history_request() {
        let (mut app, rx) = mk("kept-history");
        opened(&mut app);
        app.has_more = true;
        app.load_older();
        let old_gen = app.gen;
        key(&mut app, C::Char('r'), M::CONTROL);
        rx.try_iter().count();
        app.on_event(Event::History {
            gen: old_gen, conversation_id: "pin".into(), limit: 200, result: Ok((vec![], true)),
        });
        let gen = app.gen;
        app.on_event(Event::OpenFailed { gen, error: "replacement failed".into(), kept: Some(false) });
        assert!(matches!(rx.try_iter().next(), Some(Cmd::LoadOlder { gen: g, limit: 100 }) if g == gen));
        history(&mut app, Ok((vec![], true)));
        app.load_older();
        assert!(matches!(rx.try_iter().next(), Some(Cmd::LoadOlder { gen: g, limit: 200 }) if g == gen));
    }
    #[test]
    fn reconnect_starts_before_catalog_and_reloads_if_turn_finished_during_open() {
        let (mut app, rx) = mk("finish-during-open");
        opened(&mut app);
        app.submit("reply may finish during reconnect");
        rx.try_iter().count();
        key(&mut app, C::Char('r'), M::CONTROL);
        let gen = app.gen;
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [Cmd::Open { gen: g, .. }, Cmd::Catalog] if *g == gen));
        app.on_event(Event::Opened { gen, conversation_id: "pin".into(), model: None, context_window: None, messages: vec![], has_more: false });
        status(&mut app, "WAITING_ON_INPUT"); // no busy replay: the prior turn already finished
        assert!(matches!(rx.try_iter().next(), Some(Cmd::LoadOlder { gen: g, .. }) if g == gen));
    }
    #[test]
    fn failed_reconnect_goes_back_to_the_kept_connection() {
        for busy in [true, false] {
            let (mut app, rx) = mk("kept");
            opened(&mut app);
            app.submit("hi");
            key(&mut app, C::Char('r'), M::CONTROL);
            rx.try_iter().count();
            let gen = app.gen;
            app.on_event(Event::OpenFailed { gen, error: "x".into(), kept: Some(busy) });
            app.submit("next");
            let sent = rx.try_iter().any(|c| matches!(c, Cmd::Send { .. }));
            assert_eq!(sent, !busy);
            assert_eq!(app.reattached, busy);
        }
    }
    #[test]
    fn retry_after_load_older_or_reconnect_keeps_earlier_rows() {
        let page = |n: usize| (0..n).map(|i| serde_json::json!({"message_type": "assistant_message", "id": format!("m{i}"), "otid": format!("h{i}"), "content": "old"})).collect::<Vec<_>>();
        let retry = |app: &mut App| {
            let gen = app.gen;
            app.on_event(Event::Delta { gen, msg: SdkMsg::Retry { reason: "r".into(), attempt: 1, max_attempts: 3, run_id: None } });
        };
        let (mut app, _rx) = mk("mark");
        opened(&mut app);
        app.submit("hi");
        history(&mut app, Ok((page(5), false)));
        retry(&mut app);
        assert_eq!(app.rows().len(), 6);
        key(&mut app, C::Char('r'), M::CONTROL);
        let gen = app.gen;
        app.on_event(Event::Opened { gen, conversation_id: "pin".into(), model: None, context_window: None, messages: page(9), has_more: false });
        retry(&mut app);
        assert_eq!(app.rows().len(), 9);
    }
    #[test]
    fn first_send_draft_only_goes_to_its_own_thread() {
        let (mut app, rx) = mk("target");
        app.initial_open_done = true;
        app.new_thread();
        app.submit("for the new thread");
        app.on_event(Event::Created(Ok("conv-9".into())));
        app.new_thread(); // refused while the draft waits for its thread
        assert_eq!(app.current.as_deref(), Some("conv-9"));
        app.open("pin".into()); // by whatever path
        let gen = app.gen;
        app.on_event(Event::Opened { gen, conversation_id: "pin".into(), model: None, context_window: None, messages: vec![], has_more: false });
        assert!(!rx.try_iter().any(|c| matches!(c, Cmd::Send { .. })));
        assert_eq!(app.composer, "for the new thread");
    }
    #[test]
    fn concurrent_creates_keep_their_own_intents() {
        let (mut a, _ra) = mk("intents");
        let path = a.state_path.clone().unwrap();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
        let (mut b, rb) = mk("intents");
        for x in [&mut a, &mut b] {
            x.initial_open_done = true;
            x.new_thread();
            x.submit("same");
        }
        assert_eq!(LocalState::load(&path).pending_creates.len(), 2);
        // A settles: B's intent survives, and a third launch cannot take it.
        a.on_event(Event::Created(Ok("conv-a".into())));
        assert_eq!(LocalState::load(&path).pending_creates, vec![b.intent.clone().unwrap()]);
        let launch = || {
            let (mut c, rc) = mk("intents");
            c.on_event(Event::Catalog(Ok(vec![])));
            let resolving = rc.try_iter().any(|m| matches!(m, Cmd::ResolveCreate { .. }));
            (c, resolving)
        };
        assert!(!launch().1, "claimed a live instance's creation");
        // B dies mid-create: now the next launch resolves it.
        drop((b, rb));
        let (mut c, resolving) = launch();
        assert!(resolving);
        c.on_event(Event::CreateResolved(Ok(None)));
        assert!(LocalState::load(&path).pending_creates.is_empty());
        assert!(!std::fs::read_dir(path.with_file_name("locks")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("create-")));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
    #[test]
    fn ctrl_n_before_the_catalog_still_recovers_abandoned_creates() {
        let (mut app, rx) = mk("early-n");
        let path = app.state_path.clone().unwrap();
        LocalState::add_intent(&path, &PendingCreate::new("old".into())).unwrap();
        app.start();
        app.new_thread();
        app.on_event(Event::Catalog(Ok(vec![])));
        let cmds: Vec<_> = rx.try_iter().collect();
        assert!(cmds.iter().any(|c| matches!(c, Cmd::ResolveCreate { .. })));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::Open { .. })), "startup selection overrode Ctrl-N");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
    #[test]
    fn idle_status_after_our_own_turn_does_not_reload() {
        let (mut app, rx) = mk("own");
        opened(&mut app);
        app.submit("hi");
        status(&mut app, "PROCESSING_API_RESPONSE");
        let gen = app.gen;
        app.on_event(Event::TurnDone { gen, success: true, stop_reason: Some("end_turn".into()), detail: None });
        rx.try_iter().count();
        status(&mut app, "WAITING_ON_INPUT");
        assert!(rx.try_iter().next().is_none());
    }
    #[test]
    fn esc_interrupts_and_ctrl_r_escapes_a_stuck_turn() {
        let (mut app, rx) = mk("esc");
        opened(&mut app);
        app.submit("hi");
        rx.try_iter().count();
        key(&mut app, C::Esc, M::NONE);
        assert!(matches!(rx.try_iter().next(), Some(Cmd::Interrupt { .. })));
        key(&mut app, C::Char('r'), M::CONTROL);
        assert!(rx.try_iter().any(|c| matches!(c, Cmd::Open { .. })));
    }
    #[test]
    fn ctrl_c_with_a_draft_asks_twice() {
        let (mut app, _rx) = mk("quit");
        opened(&mut app);
        key(&mut app, C::Char('x'), M::NONE);
        key(&mut app, C::Char('c'), M::CONTROL);
        assert!(!app.quit);
        key(&mut app, C::Char('y'), M::NONE); // disarms
        key(&mut app, C::Char('c'), M::CONTROL);
        assert!(!app.quit);
        key(&mut app, C::Char('c'), M::CONTROL);
        assert!(app.quit);
    }
    #[test]
    fn composer_editing_is_utf8_safe() {
        let (mut app, _rx) = mk("edit");
        opened(&mut app);
        app.on_paste("né\nab");
        key(&mut app, C::Up, M::NONE);
        key(&mut app, C::Backspace, M::NONE);
        assert_eq!(app.composer, "n\nab");
        key(&mut app, C::Down, M::NONE);
        key(&mut app, C::Delete, M::NONE);
        assert_eq!(app.composer, "n\na");
        key(&mut app, C::Char('w'), M::CONTROL);
        assert_eq!(app.composer, "n\n");
        key(&mut app, C::Home, M::NONE);
        key(&mut app, C::Left, M::NONE);
        key(&mut app, C::Char('u'), M::CONTROL);
        assert_eq!(app.composer, "\n");
    }
    #[test]
    fn text_typed_while_creating_survives() {
        let (mut app, rx) = mk("typed");
        app.initial_open_done = true;
        app.new_thread();
        app.submit("first");
        key(&mut app, C::Char('!'), M::NONE);
        app.on_event(Event::Created(Ok("conv-9".into())));
        let gen = app.gen;
        app.on_event(Event::Opened { gen, conversation_id: "conv-9".into(), model: None, context_window: None, messages: vec![], has_more: false });
        assert!(rx.try_iter().any(|c| matches!(c, Cmd::Send { text, .. } if text == "first")));
        assert_eq!(app.composer, "first!");
    }
    #[test]
    fn tabs_keep_indentation() {
        assert_eq!(wrap("\tx", 20), vec!["    x"]);
        assert_eq!(wrap("  if a:\n      b", 20), vec!["  if a:", "      b"]);
        assert_eq!(wrap("  aaa bbb", 8), vec!["  aaa", "bbb"]);
        assert!(wrap("      0123456789", 8).iter().all(|l| l.len() <= 8));
    }
}

/// Acceptance tests for the catalog fix (porch-catalog-fix design): the real
/// App and Worker over a stub App Server whose `conversation_list` is scripted.
#[cfg(test)]
mod catalog_tests {
    use super::*;
    use crate::config::Config;
    use crate::worker::{Worker, CATALOG_DEADLINE};
    use crossterm::event::{KeyCode as C, KeyEvent as K, KeyModifiers as M};
    use serde_json::{json, Value};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{mpsc, Arc, Mutex};

    #[derive(Clone)]
    enum List {
        /// Accept and never answer.
        Hang,
        /// `success: false`.
        Error,
        /// These ids, all the bound agent's, unarchived.
        Rows(Vec<&'static str>),
    }

    /// `conversation_list` call n follows `script[n]` (the last entry
    /// repeats); every other request fails at once.
    fn stub(script: Arc<Mutex<Vec<List>>>, lists: Arc<AtomicUsize>) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/ws", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for tcp in l.incoming().flatten() {
                let (script, lists) = (script.clone(), lists.clone());
                std::thread::spawn(move || {
                    let Ok(mut ws) = tungstenite::accept(tcp) else { return };
                    loop {
                        let m: Value = match ws.read() {
                            Ok(tungstenite::Message::Text(t)) => serde_json::from_str(&t).unwrap(),
                            Ok(tungstenite::Message::Close(_)) | Err(_) => return,
                            Ok(_) => continue,
                        };
                        let (kind, id) = (m["type"].as_str().unwrap_or("").to_string(), m["request_id"].clone());
                        let reply = if kind == "conversation_list" {
                            let n = lists.fetch_add(1, SeqCst);
                            let step = { let s = script.lock().unwrap(); s[n.min(s.len() - 1)].clone() };
                            match step {
                                List::Hang => continue,
                                List::Error => json!({"type": "conversation_list_response", "request_id": id, "success": false, "error": "list exploded"}),
                                List::Rows(ids) => json!({"type": "conversation_list_response", "request_id": id, "success": true,
                                    "conversations": ids.iter().map(|i| json!({"id": i, "agent_id": "agent", "archived": false})).collect::<Vec<_>>()}),
                            }
                        } else {
                            json!({"type": format!("{kind}_response"), "request_id": id, "success": false, "error": "stub"})
                        };
                        if ws.send(tungstenite::Message::text(reply.to_string())).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        url
    }

    struct E2e {
        app: App,
        cmds: mpsc::Receiver<Cmd>,
        worker: mpsc::Sender<Cmd>,
        events: mpsc::Receiver<Event>,
        /// Threads the app asked the worker to open, in order.
        opens: Vec<String>,
        script: Arc<Mutex<Vec<List>>>,
        lists: Arc<AtomicUsize>,
        dir: std::path::PathBuf,
    }

    impl E2e {
        fn new(tag: &str, script: Vec<List>, remembered: Option<&str>) -> E2e {
            let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-state")).join(format!("catalog-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("token"), "t").unwrap();
            let script = Arc::new(Mutex::new(script));
            let lists = Arc::new(AtomicUsize::new(0));
            let cfg = Config {
                profile: None,
                ws_url: stub(script.clone(), lists.clone()),
                token_file: dir.join("token"),
                agent_id: "agent".into(),
                porch_conversation_id: None,
                registry_file: dir.join("none"),
                state_file: dir.join("state.json"),
                permission_mode: None,
            };
            let registry = Registry { pin: Some("pin".into()), threads: vec![] };
            let (worker, wrx) = mpsc::channel();
            let (etx, events) = mpsc::channel();
            let w = Worker::new(cfg, registry.clone(), None, wrx, etx);
            std::thread::spawn(move || w.run());
            let (atx, cmds) = mpsc::channel();
            let mut state = LocalState::default();
            state.last_conversation_id = remembered.map(str::to_string);
            let app = App::new(atx, registry, state, Some(dir.join("state.json")));
            E2e { app, cmds, worker, events, opens: vec![], script, lists, dir }
        }

        /// The main loop, headless: app commands to the worker, worker events
        /// to the app, time to `tick`. No keys unless the test presses them.
        fn run(&mut self, limit: Duration, done: impl Fn(&E2e) -> bool) -> bool {
            let end = Instant::now() + limit;
            loop {
                for c in self.cmds.try_iter() {
                    if let Cmd::Open { conversation_id, .. } = &c {
                        self.opens.push(conversation_id.clone());
                    }
                    let _ = self.worker.send(c);
                }
                if done(self) {
                    return true;
                }
                if Instant::now() >= end {
                    return false;
                }
                if let Ok(e) = self.events.recv_timeout(Duration::from_millis(10)) {
                    self.app.on_event(e);
                }
                self.app.tick(Instant::now());
            }
        }

        fn ctrl_r(&mut self) {
            self.app.on_key(K::new(C::Char('r'), M::CONTROL));
        }

        fn label(&self) -> String {
            self.app.catalog_label(Instant::now())
        }

        fn composer_title(&self) -> String {
            self.app.composer_view().1
        }
    }

    impl Drop for E2e {
        fn drop(&mut self) {
            let _ = self.worker.send(Cmd::Quit);
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn failed(a: &App) -> bool {
        matches!(a.catalog, Catalog::Failed { .. })
    }

    /// Hang test: the server accepts and never answers `conversation_list`.
    /// The failure surfaces within the deadline, the state ends Failed (after
    /// the one startup retry, also hung), and Ctrl-R retries.
    #[test]
    fn hung_catalog_surfaces_a_failure_within_the_deadline_and_ctrl_r_retries() {
        let mut t = E2e::new("hang", vec![List::Hang], None);
        t.app.start();
        assert!(matches!(t.app.catalog, Catalog::Loading { retry: false, .. }));
        let started = Instant::now();
        assert!(t.run(CATALOG_DEADLINE, |t| matches!(t.app.catalog, Catalog::Loading { retry: true, .. })), "no failure within the deadline");
        assert!(started.elapsed() < CATALOG_DEADLINE);
        assert!(t.app.notice_text().unwrap().contains("timed out after 1s"), "{:?}", t.app.notice_text());
        assert!(t.label().starts_with("threads: retrying"));

        assert!(t.run(CATALOG_DEADLINE + CATALOG_RETRY_BACKOFF + Duration::from_millis(500), |t| failed(&t.app)));
        let Catalog::Failed { error, .. } = &t.app.catalog else { unreachable!() };
        assert_eq!(error, "timed out after 1s waiting for conversation_list_response");
        assert_eq!(t.lists.load(SeqCst), 2, "one fetch and one automatic retry");
        assert_eq!(t.label(), "threads: failed — Ctrl-R retries");
        assert!(t.composer_title().contains("thread list failed: timed out after 1s"), "{}", t.composer_title());
        // Failed is a resting state: nothing retries on its own any more.
        assert!(!t.run(Duration::from_millis(500), |t| t.lists.load(SeqCst) > 2));
        assert!(failed(&t.app));

        *t.script.lock().unwrap() = vec![List::Rows(vec!["pin", "conv-9"])];
        t.ctrl_r();
        assert!(matches!(t.app.catalog, Catalog::Loading { .. }));
        assert!(t.run(CATALOG_DEADLINE, |t| matches!(t.app.catalog, Catalog::Ready { .. })));
        assert_eq!(t.app.thread_ids(), ["pin", "conv-9"]);
        assert_eq!(t.label(), "threads: ok");
        assert!(t.run(Duration::from_secs(1), |t| t.opens == ["pin"]), "the pin opens once the list is back: {:?}", t.opens);
    }

    /// Error test: the server answers `conversation_list` with an error. The
    /// failure is a state: it outlives any notice and holds until a fetch
    /// succeeds.
    #[test]
    fn catalog_error_stays_visible_until_a_fetch_succeeds() {
        let mut t = E2e::new("error", vec![List::Error], None);
        t.app.start();
        assert!(t.run(CATALOG_DEADLINE * 2, |t| failed(&t.app)));
        assert_eq!(t.lists.load(SeqCst), 2);
        let Catalog::Failed { error, .. } = &t.app.catalog else { unreachable!() };
        assert_eq!(error, "conversation_list: list exploded");

        t.app.note("something unrelated", false);
        assert_eq!(t.label(), "threads: failed — Ctrl-R retries");
        assert!(t.composer_title().contains("thread list failed: conversation_list: list exploded"));
        assert!(!t.composer_title().contains("new thread"));
        t.app.submit("hello");
        assert!(!t.cmds.try_iter().any(|c| matches!(c, Cmd::Create { .. })));

        // Failing again keeps it failed (no second automatic retry)...
        t.ctrl_r();
        assert!(t.run(CATALOG_DEADLINE, |t| failed(&t.app)));
        assert_eq!(t.lists.load(SeqCst), 3);
        // ...and the first success clears it.
        *t.script.lock().unwrap() = vec![List::Rows(vec!["pin"])];
        t.ctrl_r();
        assert!(t.run(CATALOG_DEADLINE, |t| matches!(t.app.catalog, Catalog::Ready { .. })));
        assert_eq!(t.label(), "threads: ok");
    }

    /// conv-436 regression: a remembered conversation, an initial catalog
    /// that hangs, a retry that answers. The remembered thread opens with
    /// no key pressed.
    #[test]
    fn remembered_thread_opens_after_a_hung_startup_catalog() {
        let mut t = E2e::new("conv-436", vec![List::Hang, List::Rows(vec!["pin", "conv-436"])], Some("conv-436"));
        t.app.start();
        assert!(t.run(CATALOG_DEADLINE * 2 + CATALOG_RETRY_BACKOFF, |t| !t.opens.is_empty()), "nothing opened; catalog {:?}", t.app.catalog);
        assert_eq!(t.opens, ["conv-436"]);
        assert_eq!(t.app.current_id().as_deref(), Some("conv-436"));
        assert_eq!(t.lists.load(SeqCst), 2);
        assert!(matches!(t.app.catalog, Catalog::Ready { .. }));
    }

    fn thread(id: &str) -> Thread {
        Thread { id: id.into(), title: id.into(), pinned: id == "pin", last_message_at: None }
    }

    fn app(tag: &str) -> (App, mpsc::Receiver<Cmd>) {
        let dir = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/target/test-state")).join(format!("catalog-{tag}-{}", std::process::id()));
        let (tx, rx) = mpsc::channel();
        let reg = Registry { pin: Some("pin".into()), threads: vec![] };
        (App::new(tx, reg, LocalState::default(), Some(dir.join("state.json"))), rx)
    }

    fn opened(a: &mut App) {
        let gen = a.gen;
        let id = a.current.clone().unwrap();
        a.on_event(Event::Opened { gen, conversation_id: id, model: None, context_window: None, messages: vec![], has_more: false });
    }

    fn screen(a: &mut App) -> String {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 20)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        t.backend().buffer().content().iter().map(|c| c.symbol().to_string()).collect()
    }

    /// Split reconnect: Open succeeds, the catalog fails. Chat stays usable,
    /// the last good list stays (marked stale), and the notice names both
    /// halves. An older refresh still in flight does not answer for Ctrl-R's.
    #[test]
    fn split_reconnect_keeps_chat_marks_the_list_stale_and_names_both_halves() {
        let (mut a, rx) = app("split");
        a.start();
        a.on_event(Event::Catalog(Ok(vec![thread("pin"), thread("conv-9")])));
        opened(&mut a);
        a.on_event(Event::Renamed(Ok(("conv-9".into(), "Nine".into())))); // sends a refresh, still in flight
        rx.try_iter().count();

        a.on_key(K::new(C::Char('r'), M::CONTROL));
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [Cmd::Open { .. }, Cmd::Catalog]));
        assert_eq!(a.notice_text().unwrap(), "chat: reconnecting… · threads: loading…");
        opened(&mut a);
        assert_eq!(a.notice_text().unwrap(), "chat: reconnected · threads: loading…", "not reconnected until both halves resolve");
        a.on_event(Event::Catalog(Ok(vec![thread("pin"), thread("conv-9")]))); // the rename's refresh
        assert_eq!(a.notice_text().unwrap(), "chat: reconnected · threads: loading…");
        a.on_event(Event::Catalog(Err("timed out after 10s waiting for conversation_list_response".into())));

        assert_eq!(a.notice_text().unwrap(), "chat: reconnected · threads: failed (timed out after 10s waiting for conversation_list_response) — Ctrl-R retries");
        assert!(a.can_send && a.conn == Conn::Online, "a catalog failure must not roll back a good open");
        assert_eq!(a.thread_ids(), ["pin", "conv-9"], "the last good list stays");
        assert!(matches!(a.catalog, Catalog::Stale { .. }));
        assert!(a.catalog_label(Instant::now()).starts_with("threads: stale 0s — Ctrl-R retries both"));
        let s = screen(&mut a);
        assert!(s.contains("threads · stale") && s.contains("threads: stale"), "sidebar and status line mark it stale");
        a.submit("still works");
        assert!(rx.try_iter().any(|c| matches!(c, Cmd::Send { .. })));
        // A later note does not unmark it.
        a.note("x", false);
        assert!(a.catalog_label(Instant::now()).starts_with("threads: stale"));
    }

    /// The other split: the catalog answers, the reopen fails. A good list
    /// must not mask the failed chat half.
    #[test]
    fn split_reconnect_reports_a_failed_chat_half_over_a_good_list() {
        let (mut a, rx) = app("split-chat");
        a.start();
        a.on_event(Event::Catalog(Ok(vec![thread("pin")])));
        opened(&mut a);
        a.on_key(K::new(C::Char('r'), M::CONTROL));
        rx.try_iter().count();
        let gen = a.gen;
        a.on_event(Event::OpenFailed { gen, error: "runtime_start: no".into(), kept: None });
        assert_eq!(a.notice_text().unwrap(), "chat: failed (runtime_start: no) · threads: loading… — Ctrl-R retries");
        a.on_event(Event::Catalog(Ok(vec![thread("pin")])));
        assert_eq!(a.notice_text().unwrap(), "chat: failed (runtime_start: no) · threads: ok — Ctrl-R retries");
        assert!(a.notice.as_ref().unwrap().1, "shown as an error");
    }

    /// The no-thread screen says the list is loading, retrying, or failed,
    /// rather than presenting as new-thread mode; Enter still never creates.
    #[test]
    fn no_thread_screen_says_what_the_thread_list_is_doing() {
        let (mut a, rx) = app("empty");
        a.start();
        assert_eq!(a.composer_view().1, " connecting… ", "a fast start looks as before");
        a.catalog = Catalog::Loading { since: Instant::now().checked_sub(Duration::from_secs(5)).unwrap(), retry: false };
        assert!(a.composer_view().1.starts_with(" still loading the thread list… 5s"), "{}", a.composer_view().1);
        assert!(a.tick(Instant::now()), "an age on screen asks for a redraw");

        a.on_event(Event::Catalog(Err("timed out after 10s waiting for conversation_list_response".into())));
        assert!(a.composer_view().1.starts_with(" thread list failed once; retrying…"), "{}", a.composer_view().1);
        rx.try_iter().count();
        assert!(a.tick(Instant::now() + CATALOG_RETRY_BACKOFF), "the retry fires after its backoff");
        assert!(matches!(rx.try_iter().collect::<Vec<_>>().as_slice(), [Cmd::Catalog]));
        a.on_event(Event::Catalog(Err("conversation_list: list exploded".into())));
        assert!(a.composer_view().1.starts_with(" thread list failed: conversation_list: list exploded"));
        assert!(!a.composer_view().1.contains("new thread"));
        a.submit("hello");
        assert!(!rx.try_iter().any(|c| matches!(c, Cmd::Create { .. })));
        a.tick(Instant::now() + Duration::from_secs(60));
        assert!(rx.try_iter().next().is_none(), "no second automatic retry");
    }
}
