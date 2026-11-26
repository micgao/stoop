//! UI state and rendering: thread sidebar, transcript, composer, telemetry.

use std::sync::mpsc::Sender;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthChar;

use crate::state::{choose_initial, now_ms, LocalState, PendingCreate, Registry};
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

pub struct App {
    tx: Sender<Cmd>,
    registry: Registry,
    state: LocalState,
    state_path: std::path::PathBuf,
    threads: Vec<Thread>,
    list: ListState,
    focus: Focus,
    current: Option<String>,
    gen: u64,
    initial_open_done: bool,
    acc: Accumulator,
    attempt_mark: usize,
    composer: String,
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
    first_send: Option<(String, String)>,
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
    pub quit: bool,
}

impl App {
    pub fn new(tx: Sender<Cmd>, registry: Registry, state: LocalState, state_path: std::path::PathBuf) -> App {
        App {
            tx,
            registry,
            state,
            state_path,
            threads: Vec::new(),
            list: ListState::default(),
            focus: Focus::Composer,
            current: None,
            gen: 0,
            initial_open_done: false,
            acc: Accumulator::default(),
            attempt_mark: 0,
            composer: String::new(),
            turn_running: false,
            can_send: false,
            has_more: false,
            history_limit: crate::worker::HISTORY_LIMIT,
            loading_history: false,
            prompt: None,
            creating: false,
            resolving: false,
            first_send: None,
            unregistered_id: None,
            conn: Conn::Connecting,
            loop_status: None,
            model: None,
            context_window: None,
            turn_usage: None,
            usage_stale: false,
            notice: None,
            scroll_back: 0,
            quit: false,
        }
    }

    pub fn start(&mut self) {
        let _ = self.tx.send(Cmd::Catalog);
    }

    // Headless driver hooks (spike verification).
    pub fn skip_initial_open(&mut self) {
        self.initial_open_done = true;
    }
    pub fn submit(&mut self, text: &str) {
        self.composer = text.to_string();
        self.send();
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
        self.state.pending_create.is_some()
    }
    pub fn is_registered(&self, id: &str) -> bool {
        self.state.created_conversation_ids.iter().any(|c| c == id) && self.state.pending_create.is_none()
    }

    fn open(&mut self, id: String) {
        if self.turn_running {
            self.note("a reply is in progress; switch threads when it finishes", true);
            return;
        }
        self.gen += 1;
        if self.current.as_deref() != Some(id.as_str()) {
            // Another thread: its tokens are not this thread's.
            self.turn_usage = None;
        }
        self.current = Some(id.clone());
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
                    // A create left uncertain by an earlier run: resolve it now so
                    // it is found before anything is created again.
                    if let Some(intent) = self.state.pending_create.clone() {
                        if !self.resolving {
                            self.resolving = true;
                            let _ = self.tx.send(Cmd::ResolveCreate { intent });
                        }
                    }
                }
                self.sync_selection();
            }
            Event::Catalog(Err(e)) => {
                self.conn = Conn::Offline;
                self.note(format!("thread list: {e} — Ctrl-R to retry"), true);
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
                self.acc.rebase(&messages, true);
                self.can_send = true;
                self.state.last_conversation_id = Some(conversation_id);
                if let Err(e) = self.state.save(&self.state_path) {
                    self.note(format!("could not save last thread: {}", e.kind()), true);
                } else {
                    self.notice = None;
                }
                self.sync_selection();
                if let Some((text, otid)) = self.first_send.take() {
                    // The new thread is created, registered and open: send now.
                    self.composer.clear();
                    self.send_existing(text, otid);
                }
            }
            Event::Created(Ok(id)) => {
                self.creating = false;
                self.register_created(id);
            }
            Event::Created(Err(f)) => {
                self.creating = false;
                if f.uncertain {
                    // It may exist: keep the intent and resolve before any retry.
                    self.resolving = true;
                    if let Some(intent) = self.state.pending_create.clone() {
                        let _ = self.tx.send(Cmd::ResolveCreate { intent });
                    }
                    self.note(format!("thread creation outcome unknown ({}); checking the catalog — draft kept", f.error), true);
                } else {
                    self.state.pending_create = None;
                    let _ = self.state.save(&self.state_path);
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
                        self.state.pending_create = None;
                        let _ = self.state.save(&self.state_path);
                        let pending = self.first_send.take();
                        if let Some((text, _)) = pending {
                            // Settled: it was never created, so a create is safe now.
                            self.first_send_create(text);
                        } else {
                            self.note("the earlier thread creation did not go through", false);
                        }
                    }
                    Err(e) => {
                        self.first_send = None;
                        self.note(format!("could not resolve the earlier thread creation: {e} — press Enter to check again (draft kept)"), true);
                    }
                }
            }
            Event::OpenFailed { gen, error } if gen == self.gen => {
                self.first_send = None;
                self.conn = Conn::Offline;
                self.can_send = false;
                self.note(format!("open failed: {error} — Ctrl-R to retry (draft kept)"), true);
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
            Event::LoopStatus { gen, status } if gen == self.gen => self.loop_status = Some(status),
            Event::TurnDone { gen, success, stop_reason, detail } if gen == self.gen => {
                self.turn_running = false;
                self.acc.settle(self.attempt_mark, success);
                if success {
                    self.notice = None;
                } else {
                    let why = detail.or(stop_reason).unwrap_or_else(|| "error".into());
                    self.note(format!("turn failed: {why}"), true);
                }
                // Refresh the catalog so the thread's order/title follow.
                let _ = self.tx.send(Cmd::Catalog);
            }
            Event::SendFailed { gen, error } if gen == self.gen => {
                self.turn_running = false;
                self.note(format!("send failed: {error}"), true);
            }
            Event::Disconnected { gen, error } if gen == self.gen => {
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
                        self.history_limit = limit;
                        self.has_more = has_more;
                        self.notice = None;
                    }
                    Err(e) => self.note(format!("load older failed: {e}"), true),
                }
            }
            Event::Renamed(Ok((id, title))) => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == id) {
                    t.title = title;
                }
                self.note("renamed", false);
                let _ = self.tx.send(Cmd::Catalog);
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
                let _ = self.tx.send(Cmd::Catalog);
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
            self.first_send_create(text);
            return;
        }
        self.send_existing(text, new_otid());
    }

    /// Ctrl-N: no conversation selected; the first send creates one.
    pub fn new_thread(&mut self) {
        if self.turn_running || self.creating || self.resolving {
            self.note("wait for the current reply or creation to finish", true);
            return;
        }
        self.gen += 1;
        self.current = None;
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
            self.first_send = Some((text, new_otid()));
            self.register_created(id);
            return;
        }
        if let Some(intent) = self.state.pending_create.clone() {
            // An earlier create is unresolved: settle it before creating again.
            self.resolving = true;
            self.first_send = Some((text, new_otid()));
            self.note("checking whether the earlier thread creation went through…", false);
            let _ = self.tx.send(Cmd::ResolveCreate { intent });
            return;
        }
        let title = title_from_draft(&text);
        self.state.pending_create = Some(PendingCreate { title: title.clone(), started_at_ms: now_ms() });
        if let Err(e) = self.state.save(&self.state_path) {
            self.state.pending_create = None;
            self.note(format!("cannot record the new thread locally ({}); draft kept", e.kind()), true);
            return;
        }
        self.creating = true;
        self.first_send = Some((text, new_otid()));
        self.note("creating thread…", false);
        let _ = self.tx.send(Cmd::Create { summary: title });
    }

    /// Register a created thread in local state, then open it; the pending
    /// first send goes out on `Opened`.
    fn register_created(&mut self, id: String) {
        let intent = self.state.pending_create.take();
        let was_member = self.state.created_conversation_ids.contains(&id);
        if !was_member {
            self.state.created_conversation_ids.push(id.clone());
        }
        if let Err(e) = self.state.save(&self.state_path) {
            // Registration cannot finish: keep the draft, do not send; the next
            // Enter retries registering this id (never a second create).
            self.state.pending_create = intent;
            if !was_member {
                self.state.created_conversation_ids.retain(|c| c != &id);
            }
            self.unregistered_id = Some(id.clone());
            self.first_send = None;
            self.note(format!("created {id} but could not register it ({}); draft kept", e.kind()), true);
            return;
        }
        if !self.registry.threads.contains(&id) {
            self.registry.threads.push(id.clone());
        }
        let _ = self.tx.send(Cmd::Catalog);
        self.open(id);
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
        self.acc.add_user(&text, &otid);
        self.attempt_mark = self.acc.len();
        self.turn_running = true;
        self.turn_usage = None;
        self.scroll_back = 0;
        self.composer.clear();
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

    pub fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if self.prompt.is_some() && !(ctrl && matches!(k.code, KeyCode::Char('c'))) {
            self.on_prompt_key(k);
            return;
        }
        match (k.code, ctrl) {
            (KeyCode::Char('c') | KeyCode::Char('q'), true) => self.quit = true,
            (KeyCode::Char('o'), true) => self.load_older(),
            (KeyCode::Char('n'), true) => self.new_thread(),
            (KeyCode::Char('r'), true) => {
                let _ = self.tx.send(Cmd::Catalog);
                if let Some(id) = self.current.clone() {
                    self.open(id);
                }
            }
            (KeyCode::Tab, _) | (KeyCode::BackTab, _) => {
                self.focus = if self.focus == Focus::Sidebar { Focus::Composer } else { Focus::Sidebar };
            }
            (KeyCode::PageUp, _) => self.scroll_back += 10,
            (KeyCode::PageDown, _) => self.scroll_back = self.scroll_back.saturating_sub(10),
            (KeyCode::End, true) => self.scroll_back = 0,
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
            // Shift-Enter is the newline (Alt-Enter belongs to the compositor);
            // Ctrl-J is the same for terminals without the kitty keyboard
            // protocol, where Shift-Enter arrives as a bare Enter.
            (KeyCode::Enter, _) if k.modifiers == KeyModifiers::SHIFT => self.composer.push('\n'),
            (KeyCode::Char('j'), true) => self.composer.push('\n'),
            // Any other modified Enter (Alt, Ctrl, Super) does nothing: never
            // a send the user did not mean.
            (KeyCode::Enter, _) if !k.modifiers.is_empty() => {}
            (KeyCode::Enter, _) => self.send(),
            (KeyCode::Backspace, _) => {
                self.composer.pop();
            }
            (KeyCode::Char(c), false) => self.composer.push(c),
            _ => {}
        }
    }

    pub fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        f.render_widget(Block::default().style(Style::default().bg(CHARCOAL).fg(CREAM)), area);
        let status_lines = self.status_lines(area.width as usize);
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(status_lines.len() as u16)])
            .split(area);
        let side_w = if area.width < 70 { 0 } else { 30 };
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
        let layout = composer_layout(&view.0, cols[1].width as usize);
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
        let list = List::new(items)
            .block(Block::default().borders(Borders::RIGHT).border_style(Style::default().fg(border)).title(" threads "))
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
                    let head = format!("{glyph} {tool_name} {}", one_line(&args, width.saturating_sub(tool_name.len() + 4)));
                    out.push(Line::styled(head, Style::default().fg(color)));
                    if let Some((content, _)) = result {
                        let first = one_line(&crate::transcript::strip_injected(content), width.saturating_sub(6));
                        if !first.is_empty() {
                            out.push(Line::styled(format!("    → {first}"), Style::default().fg(DIM)));
                        }
                    }
                }
            }
        }
        if self.turn_running {
            out.push(Line::styled("  …".to_string(), Style::default().fg(AMBER)));
        }
        out
    }

    fn draw_transcript(&mut self, f: &mut Frame, r: Rect) {
        let lines = self.transcript_lines(r.width as usize);
        let h = r.height as usize;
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
        let title = if self.turn_running {
            " puck is replying… "
        } else if self.creating || self.resolving {
            " creating thread… (draft kept) "
        } else if self.current.is_none() {
            " new thread · Enter creates it and sends · Shift-Enter newline · Tab threads "
        } else if self.can_send {
            " message · Enter send · Shift-Enter newline · Tab threads · Ctrl-O older · Ctrl-N new "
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
        let mut parts = vec![conn, format!("{model}{stale}"), ctx, tokens, cost];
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

/// Word wrap by display width, preserving explicit newlines.
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut out = Vec::new();
    for para in text.split('\n') {
        let mut line = String::new();
        let mut lw = 0;
        for word in para.split(' ') {
            let ww: usize = word.chars().map(|c| c.width().unwrap_or(0)).sum();
            if lw > 0 && lw + 1 + ww > width {
                out.push(std::mem::take(&mut line));
                lw = 0;
            }
            if lw > 0 {
                line.push(' ');
                lw += 1;
            }
            if ww > width {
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

/// The composer's soft-wrapped rows and the cursor cell `(row, col)` at the
/// end of the text, from one pass so they always agree.
#[derive(Debug, PartialEq)]
pub struct ComposerLayout {
    pub lines: Vec<String>,
    pub cursor: (usize, usize),
}

/// Soft-wrap composer text to `width` display columns. Unlike `wrap` (used
/// for the transcript) it keeps every character, spaces included, so the
/// cursor moves on every keystroke: words move whole to the next row when
/// they fit there, longer words and runs of spaces break by character, and
/// wide characters never straddle the edge. Explicit newlines start rows.
/// When the text exactly fills its last row the cursor sits at the start of
/// a fresh row, never past the right edge.
pub fn composer_layout(text: &str, width: usize) -> ComposerLayout {
    let width = width.max(1);
    let mut lines: Vec<String> = Vec::new();
    for para in text.split('\n') {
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
                line.push(ch);
                lw += cw;
            }
        }
        lines.push(line);
    }
    let row = lines.len() - 1;
    let col: usize = lines[row].chars().map(|c| c.width().unwrap_or(0)).sum();
    if col >= width {
        lines.push(String::new());
        return ComposerLayout { cursor: (row + 1, 0), lines };
    }
    ComposerLayout { lines, cursor: (row, col) }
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
        let dir = std::env::temp_dir().join(format!("porch-chat-app-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("state.json");
        let (tx, rx) = std::sync::mpsc::channel();
        let reg = Registry { pin: Some("local-conv-361".into()), threads: vec![] };
        let mut app = App::new(tx, reg, LocalState::default(), path.clone());
        app.skip_initial_open();
        (app, rx, dir)
    }

    fn drain(rx: &std::sync::mpsc::Receiver<Cmd>) -> Vec<Cmd> {
        rx.try_iter().collect()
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
        assert!(LocalState::load(&dir.join("state.json")).pending_create.is_some());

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
        let l = composer_layout("hello there world", 10);
        assert_eq!(l.lines, vec!["hello ", "there ", "world"]);
        assert_eq!(l.cursor, (2, 5));
        // Nothing is dropped: spaces at the edge are kept, so typing one
        // always moves the cursor.
        for text in ["aaaaaaaaaa   b", "a  b   c    d", "word  ", "x\n\ny  z"] {
            let l = composer_layout(text, 4);
            assert_eq!(l.lines.concat(), text.replace('\n', ""), "{text:?}");
            assert!(l.lines.iter().all(|s| s.chars().map(|c| c.width().unwrap_or(0)).sum::<usize>() <= 4), "{text:?}");
        }
        // Explicit newlines start rows; a trailing newline puts the cursor on
        // the empty row.
        assert_eq!(composer_layout("a\nb\n", 10), ComposerLayout { lines: vec!["a".into(), "b".into(), "".into()], cursor: (2, 0) });
        // A word longer than the row breaks by character.
        assert_eq!(composer_layout("abcdefghij", 4).lines, vec!["abcd", "efgh", "ij"]);
        assert_eq!(composer_layout("", 10).cursor, (0, 0));
    }

    #[test]
    fn composer_cursor_never_passes_the_right_edge() {
        // Exactly full: the cursor moves to a fresh row, where the next
        // character will land.
        let l = composer_layout("abcd", 4);
        assert_eq!((l.lines.len(), l.cursor), (2, (1, 0)));
        let l = composer_layout("ab cd", 5);
        assert_eq!(l.cursor, (1, 0));
        // Wide characters never straddle the edge.
        let l = composer_layout("ab日本", 5);
        assert_eq!(l.lines, vec!["ab日", "本"]);
        assert_eq!(l.cursor, (1, 2));
        for n in 0..40 {
            let text = "ab 日本 c".repeat(n);
            let l = composer_layout(&text, 7);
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
        let layout = composer_layout(&draft, 40);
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
}
