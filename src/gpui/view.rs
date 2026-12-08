//! The GPUI chat view for stoop-gpui.
//!
//! Holds the same UI-independent core state the ratatui `App` holds
//! (accumulator, generation counter, catalog, in-flight send) and drives
//! it from `worker::Event`s, mirroring `app.rs`'s `on_event` semantics:
//! generation guards on per-thread events, catalog/create/archive/rename
//! and notices unguarded. See gpui-porch's chat.rs for the GPUI patterns
//! this follows (ListState with bottom alignment, hand-kept tail-follow,
//! actions bound in the view's key context, Enter submitting from the
//! view rather than the text input).

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use gpui::{
    actions, div, list, prelude::*, px, rgb, AnyElement, App, Context, CursorStyle, Entity,
    FocusHandle, Focusable, FontWeight, KeyBinding, ListAlignment, ListState, Rgba, SharedString,
    Window,
};

use crate::display::{display_rows, RowKind};
use crate::state::{choose_initial, LocalState, PendingCreate, Registry};
use crate::text_input::TextInput;
use crate::transcript::{Accumulator, SdkMsg};
use crate::worker::{Cmd, Event, Thread, Usage};

actions!(stoop_gpui, [Submit, Reconnect, NewThread, LoadOlder, StopTurn, QuitApp, PageUp, PageDown, ToggleSidebar]);

pub const KEY_CONTEXT: &str = "StoopGpui";

pub fn bind_keys(cx: &mut App) {
    let ctx = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("enter", Submit, ctx),
        KeyBinding::new("ctrl-r", Reconnect, ctx),
        KeyBinding::new("ctrl-b", ToggleSidebar, ctx),
        KeyBinding::new("ctrl-n", NewThread, ctx),
        KeyBinding::new("ctrl-o", LoadOlder, ctx),
        KeyBinding::new("ctrl-q", QuitApp, ctx),
        KeyBinding::new("pageup", PageUp, ctx),
        KeyBinding::new("pagedown", PageDown, ctx),
    ]);
}

// Porch palette (gpui-porch main.rs).
const BG: u32 = 0x17150f;
const FG: u32 = 0xf3ead8;
const MUTED: u32 = 0xb8a888;
const ACCENT: u32 = 0xc96f4a;
const ERROR: u32 = 0xc94a3f;
const RULE: u32 = 0x3a3226;
const PANEL: u32 = 0x1e1a13;

const SANS: &str = "Inter";
const MONO: &str = "Iosevka SS04";

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum Conn {
    Connecting,
    Online,
    Offline,
}

impl Conn {
    fn label(self) -> &'static str {
        match self {
            Conn::Connecting => "connecting",
            Conn::Online => "online",
            Conn::Offline => "offline",
        }
    }
}

/// A composer change that needs a `Window` (TextInput methods take one),
/// queued by event handlers and applied at the start of the next render.
enum ComposerOp {
    Set(String),
    Clear,
}

pub struct StoopView {
    cmd_tx: Sender<Cmd>,
    ev_rx: Receiver<Event>,
    registry: Registry,
    local: LocalState,
    state_path: PathBuf,
    profile: Option<String>,

    gen: u64,
    acc: Accumulator,
    display: Vec<crate::display::DisplayRow>,
    list_state: ListState,
    threads: Vec<Thread>,
    current: Option<String>,
    model: Option<String>,
    context_window: Option<u64>,
    loop_status: Option<String>,
    usage: Option<Usage>,
    notice: Option<(String, bool)>,
    input: Entity<TextInput>,
    focus_handle: FocusHandle,
    follow: bool,
    focused_once: bool,
    composer_op: Option<ComposerOp>,

    in_flight: Option<(String, String)>,
    attempt_mark: usize,
    turn_running: bool,
    can_send: bool,
    conn: Conn,
    has_more: bool,
    history_limit: u64,
    loading_history: bool,
    initial_open_done: bool,
    new_thread_mode: bool,

    sidebar_visible: crate::display::SidebarVisibility,
    creating: bool,
    resolving: bool,
    create_intent: Option<PendingCreate>,
    pending_send: Option<String>,
    pending_target: Option<String>,
}

impl StoopView {
    pub fn new(
        cmd_tx: Sender<Cmd>,
        ev_rx: Receiver<Event>,
        registry: Registry,
        local: LocalState,
        state_path: PathBuf,
        profile: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| TextInput::new("say something…", rgb(ACCENT), cx));
        // Event bridge: a timer drain. The worker's std-mpsc receiver lives
        // in the view; every 50 ms the view wakes, drains every queued
        // event through on_event, and repaints once if anything arrived.
        // (gpui-porch's chat.rs bridges one recv per background task; a
        // drain fits a channel that can burst with streaming deltas.)
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(50)).await;
                let alive = this.update(cx, |this, cx| {
                    if this.drain_events() {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();

        let _ = cmd_tx.send(Cmd::Catalog);
        Self {
            cmd_tx,
            ev_rx,
            registry,
            local,
            state_path,
            profile,
            gen: 0,
            acc: Accumulator::default(),
            display: Vec::new(),
            list_state: ListState::new(0, ListAlignment::Bottom, px(400.)),
            threads: Vec::new(),
            current: None,
            model: None,
            context_window: None,
            loop_status: None,
            usage: None,
            notice: None,
            input,
            focus_handle: cx.focus_handle(),
            follow: true,
            focused_once: false,
            composer_op: None,
            in_flight: None,
            attempt_mark: 0,
            turn_running: false,
            can_send: false,
            conn: Conn::Connecting,
            has_more: false,
            history_limit: crate::worker::HISTORY_LIMIT,
            loading_history: false,
            initial_open_done: false,
            new_thread_mode: false,
            sidebar_visible: crate::display::SidebarVisibility::new(),
            creating: false,
            resolving: false,
            create_intent: None,
            pending_send: None,
            pending_target: None,
        }
    }

    fn note(&mut self, s: impl Into<String>, err: bool) {
        self.notice = Some((s.into(), err));
    }

    fn drain_events(&mut self) -> bool {
        let mut any = false;
        loop {
            match self.ev_rx.try_recv() {
                Ok(e) => {
                    self.on_event(e);
                    any = true;
                }
                Err(_) => break,
            }
        }
        any
    }

    fn sync_display(&mut self) {
        self.display = display_rows(self.acc.rows());
        let n = self.display.len();
        self.list_state.reset(n);
        if self.follow && n > 0 {
            self.list_state.scroll_to_reveal_item(n - 1);
        }
    }

    fn open(&mut self, id: String) {
        if self.turn_running {
            self.note("a reply is in progress; switch threads when it finishes", true);
            return;
        }
        self.gen += 1;
        self.loading_history = false;
        self.current = Some(id.clone());
        self.new_thread_mode = false;
        self.can_send = false;
        self.loop_status = None;
        let _ = self.cmd_tx.send(Cmd::Open { conversation_id: id, gen: self.gen });
    }

    fn request_catalog(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Catalog);
    }

    // ---- event handling (mirrors app.rs on_event) ----

    fn on_event(&mut self, e: Event) {
        match e {
            Event::Catalog(Ok(threads)) => {
                self.threads = threads;
                if !self.initial_open_done {
                    self.initial_open_done = true;
                    let ids: Vec<String> = self.threads.iter().map(|t| t.id.clone()).collect();
                    match choose_initial(
                        self.local.last_conversation_id.as_deref(),
                        &ids,
                        self.registry.pin.as_deref(),
                    ) {
                        Some(id) => self.open(id),
                        None => {
                            self.new_thread_mode = true;
                            self.note("no porch pin configured: your first message creates a thread", false);
                        }
                    }
                }
            }
            Event::Catalog(Err(e)) => {
                if !self.can_send {
                    self.conn = Conn::Offline;
                }
                self.note(format!("thread list: {e} — reconnect to retry"), true);
            }
            Event::Opening { gen } if gen == self.gen => {
                self.conn = Conn::Connecting;
            }
            Event::Opened { gen, conversation_id, model, context_window, messages, has_more }
                if gen == self.gen =>
            {
                self.conn = Conn::Online;
                self.model = model;
                self.context_window = context_window;
                self.has_more = has_more;
                self.history_limit = crate::worker::HISTORY_LIMIT;
                self.loading_history = false;
                self.acc.reset();
                self.acc.rebase(&messages, true);
                self.attempt_mark = self.acc.len();
                self.can_send = true;
                if let Err(err) = self.local.remember_open(&self.state_path, &conversation_id) {
                    self.note(format!("could not save last thread: {}", err.kind()), true);
                } else {
                    self.notice = None;
                }
                self.sync_display();
                // A pending first send goes out only to the thread it created.
                if self.pending_target.as_deref() == Some(conversation_id.as_str()) {
                    if let Some(text) = self.pending_send.take() {
                        self.pending_target = None;
                        self.send_existing(text);
                    }
                }
            }
            Event::OpenFailed { gen, error, kept: Some(busy) } if gen == self.gen => {
                self.conn = Conn::Online;
                self.can_send = true;
                self.note(
                    format!("reconnect failed: {error} — still on the previous connection (busy={busy})"),
                    true,
                );
            }
            Event::OpenFailed { gen, error, .. } if gen == self.gen => {
                self.pending_send = None;
                self.pending_target = None;
                self.conn = Conn::Offline;
                self.can_send = false;
                self.note(format!("open failed: {error} — reconnect to retry (draft kept)"), true);
            }
            Event::Delta { gen, msg } if gen == self.gen => match &msg {
                SdkMsg::Retry { reason, attempt, max_attempts, .. } => {
                    self.acc.truncate_attempt(self.attempt_mark);
                    self.note(format!("retrying ({reason}) attempt {attempt}/{max_attempts}"), false);
                    self.sync_display();
                }
                SdkMsg::Error { message, terminal: false, .. } => {
                    self.note(format!("recoverable error, server may retry: {message}"), false)
                }
                SdkMsg::Error { message, .. } => {
                    self.note(format!("turn error: {message}"), true)
                }
                _ => {
                    self.acc.apply(&msg);
                    self.sync_display();
                }
            },
            Event::Usage { gen, usage } if gen == self.gen => {
                self.usage = Some(usage);
            }
            Event::LoopStatus { gen, status } if gen == self.gen => {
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
                self.sync_display();
                self.request_catalog();
            }
            Event::SendFailed { gen, error } if gen == self.gen => {
                self.turn_running = false;
                if let Some((text, otid)) = self.in_flight.take() {
                    self.acc.remove_user(&otid);
                    self.composer_op = Some(ComposerOp::Set(text));
                    self.sync_display();
                }
                self.note(format!("send failed: {error} (draft kept)"), true);
            }
            Event::Notice(s) => self.note(s, false),
            Event::Disconnected { gen, error } if gen == self.gen => {
                self.in_flight = None;
                self.turn_running = false;
                self.loading_history = false;
                self.conn = Conn::Offline;
                self.can_send = false;
                self.note(format!("{error} — reconnect to retry"), true);
            }
            Event::Created(Ok(id)) => {
                self.creating = false;
                self.register_created(id);
            }
            Event::Created(Err(f)) => {
                self.creating = false;
                if f.uncertain {
                    // It may exist: keep the intent and resolve it before
                    // any retry, exactly as app.rs does. The draft stays.
                    self.note(
                        format!("thread creation outcome unknown ({}); checking the catalog — draft kept", f.error),
                        true,
                    );
                    self.resolve_create();
                } else {
                    self.end_intent();
                    self.pending_send = None;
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
                        self.end_intent();
                        if let Some(text) = self.pending_send.take() {
                            // Settled: it was never created, so creating is safe now.
                            self.first_send_create(text);
                        } else {
                            self.note("the earlier thread creation did not go through", false);
                        }
                    }
                    Err(e) => {
                        self.pending_send = None;
                        self.note(
                            format!("could not resolve the earlier thread creation: {e} — draft kept in the composer"),
                            true,
                        );
                    }
                }
            }
            Event::Archived(Ok(id)) => {
                self.threads.retain(|t| t.id != id);
                self.note("archived", false);
                self.request_catalog();
            }
            Event::Archived(Err(e)) => self.note(format!("archive failed: {e}"), true),
            Event::Renamed(Ok((id, title))) => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == id) {
                    t.title = title;
                }
                self.note("renamed", false);
                self.request_catalog();
            }
            Event::Renamed(Err(e)) => self.note(format!("rename failed: {e}"), true),
            Event::History { gen, conversation_id, limit, result }
                if gen == self.gen && self.current.as_deref() == Some(conversation_id.as_str()) =>
            {
                self.loading_history = false;
                match result {
                    Ok((messages, has_more)) => {
                        self.acc.rebase(&messages, true);
                        if self.turn_running {
                            let otid = self.in_flight.as_ref().map(|f| f.1.clone());
                            self.attempt_mark = otid
                                .as_deref()
                                .and_then(|o| self.acc.after_user(o))
                                .unwrap_or(self.acc.len());
                        }
                        self.history_limit = limit;
                        self.has_more = has_more;
                        self.notice = None;
                        self.sync_display();
                    }
                    Err(e) => self.note(format!("loading history failed: {e}"), true),
                }
            }
            Event::Trace(line) => {
                // Spike tracing only; surface it on the notice line rather
                // than dropping it.
                self.note(format!("trace: {line}"), false);
            }
            // Any remaining event carries a stale generation (or a thread
            // that is no longer current): app.rs drops those the same way.
            _ => {}
        }
    }

    // ---- creation (simplified PendingCreate flow, see brief) ----

    fn title_from_draft(text: &str) -> String {
        let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
        let t = crate::worker::clean_summary(first)
            .map(|t| t.chars().take(60).collect::<String>())
            .unwrap_or_default();
        if t.is_empty() || t.eq_ignore_ascii_case("porch") {
            "New conversation".into()
        } else {
            t
        }
    }

    fn end_intent(&mut self) {
        if let Some(intent) = self.create_intent.take() {
            let _ = LocalState::clear_intent(&self.state_path, &intent.id);
        }
    }

    fn resolve_create(&mut self) {
        if let Some(intent) = self.create_intent.clone() {
            self.resolving = true;
            let _ = self.cmd_tx.send(Cmd::ResolveCreate { intent });
        } else {
            // No recorded intent to resolve against: keep the draft and
            // say so, rather than guessing at a thread by title.
            self.note("creation outcome unknown and no recorded intent — draft kept", true);
        }
    }

    fn first_send_create(&mut self, text: String) {
        if self.creating || self.resolving {
            self.note("still creating the thread…", false);
            return;
        }
        if self.create_intent.is_some() {
            self.pending_send = Some(text);
            self.note("checking whether the earlier thread creation went through…", false);
            self.resolve_create();
            return;
        }
        let title = Self::title_from_draft(&text);
        let intent = PendingCreate::new(title.clone());
        if let Err(e) = LocalState::add_intent(&self.state_path, &intent) {
            self.note(format!("cannot record the new thread locally ({}); draft kept", e.kind()), true);
            return;
        }
        self.create_intent = Some(intent);
        self.creating = true;
        self.pending_send = Some(text);
        self.note("creating thread…", false);
        let _ = self.cmd_tx.send(Cmd::Create { summary: title });
    }

    fn register_created(&mut self, id: String) {
        let intent_id = self.create_intent.as_ref().map(|p| p.id.clone());
        if let Err(e) = self.local.register(&self.state_path, &id, intent_id.as_deref()) {
            self.pending_send = None;
            self.note(format!("created {id} but could not register it ({}); draft kept", e.kind()), true);
            return;
        }
        self.create_intent = None;
        if !self.registry.threads.contains(&id) {
            self.registry.threads.push(id.clone());
        }
        self.request_catalog();
        if self.pending_send.is_some() {
            self.pending_target = Some(id.clone());
            self.open(id);
        }
    }

    // ---- sending ----

    fn send_existing(&mut self, text: String) {
        if !self.can_send {
            self.note("not connected — reconnect (draft kept)", true);
            return;
        }
        if self.turn_running {
            self.note("a reply is already in progress", true);
            return;
        }
        let otid = crate::app::new_otid();
        self.acc.add_user(&text, &otid);
        self.attempt_mark = self.acc.after_user(&otid).unwrap_or(self.acc.len());
        self.in_flight = Some((text.clone(), otid.clone()));
        self.turn_running = true;
        self.usage = None;
        self.follow = true;
        self.composer_op = Some(ComposerOp::Clear);
        self.sync_display();
        let _ = self.cmd_tx.send(Cmd::Send { gen: self.gen, text, otid });
    }

    fn submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).content().trim().to_string();
        if text.is_empty() {
            return;
        }
        if self.current.is_none() {
            if self.new_thread_mode && self.initial_open_done {
                // Keep the text in the composer until the send actually
                // goes out on Opened (send_existing queues the clear).
                self.first_send_create(text);
            } else {
                self.note("not connected to a thread yet — draft kept; reconnect retries", true);
            }
        } else {
            self.send_existing(text);
        }
        let _ = window;
        cx.notify();
    }

    fn reconnect(&mut self, _: &Reconnect, _: &mut Window, cx: &mut Context<Self>) {
        self.do_reconnect();
        cx.notify();
    }

    fn do_reconnect(&mut self) {
        self.request_catalog();
        if let Some(id) = self.current.clone() {
            // open() bumps the generation, fencing the old socket's events.
            self.open(id);
        }
    }

    fn new_thread_action(&mut self, _: &NewThread, _: &mut Window, cx: &mut Context<Self>) {
        self.do_new_thread();
        cx.notify();
    }

    fn do_new_thread(&mut self) {
        if self.turn_running || self.creating || self.resolving {
            self.note("wait for the current reply or creation to finish", true);
            return;
        }
        self.initial_open_done = true;
        self.gen += 1;
        self.current = None;
        self.new_thread_mode = true;
        self.acc.reset();
        self.has_more = false;
        self.usage = None;
        self.loop_status = None;
        self.can_send = false;
        self.pending_send = None;
        self.pending_target = None;
        self.sync_display();
        let _ = self.cmd_tx.send(Cmd::Close);
        self.note("new thread: your first message creates it", false);
    }

    fn load_older_action(&mut self, _: &LoadOlder, _: &mut Window, cx: &mut Context<Self>) {
        self.do_load_older();
        cx.notify();
    }

    fn do_load_older(&mut self) {
        if self.loading_history || !self.can_send {
            return;
        }
        if !self.has_more || self.history_limit >= crate::worker::HISTORY_CAP {
            self.note(
                if self.has_more { "history is bounded at the 1,000 newest messages" } else { "no older messages" },
                false,
            );
            return;
        }
        self.loading_history = true;
        let limit = crate::worker::next_history_limit(self.history_limit);
        self.note(format!("loading the {limit} newest messages…"), false);
        let _ = self.cmd_tx.send(Cmd::LoadOlder { gen: self.gen, limit });
    }

    fn stop_turn(&mut self) {
        if self.turn_running {
            let _ = self.cmd_tx.send(Cmd::Interrupt { gen: self.gen });
            self.note("stopping…", false);
        }
    }

    fn page(&mut self, up: bool, cx: &mut Context<Self>) {
        let page = self.list_state.viewport_bounds().size.height * 0.8;
        self.list_state.scroll_by(if up { -page } else { page });
        if up {
            self.follow = false;
        } else if let Some(last) = self.display.len().checked_sub(1) {
            let viewport = self.list_state.viewport_bounds();
            if let Some(b) = self.list_state.bounds_for_item(last) {
                if b.top() >= viewport.top() && b.bottom() <= viewport.bottom() {
                    self.follow = true;
                }
            }
        }
        cx.notify();
    }

    // ---- rendering ----

    fn render_row(&self, ix: usize) -> AnyElement {
        let Some(row) = self.display.get(ix) else {
            return div().into_any_element();
        };
        let (heading_color, body_color) = match row.kind {
            RowKind::User => (rgb(ACCENT), rgb(FG)),
            RowKind::Assistant => (rgb(FG), rgb(FG)),
            RowKind::Reasoning => (rgb(MUTED), rgb(MUTED)),
            RowKind::Tool => (rgb(MUTED), rgb(MUTED)),
        };
        let body_color = if row.is_error { rgb(ERROR) } else { body_color };
        let mut col = div().flex().flex_col().gap_1().px_3().py_1();
        if let Some(h) = &row.heading {
            col = col.child(
                div()
                    .text_size(px(12.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(heading_color)
                    .child(h.clone()),
            );
        }
        // One div per line: newlines are layout, not whitespace.
        let lines = div()
            .flex()
            .flex_col()
            .text_color(body_color)
            .children(row.body.lines().map(|l| {
                let l = if l.is_empty() { " " } else { l };
                div().child(SharedString::from(l.to_string()))
            }));
        col.child(lines).into_any_element()
    }

    fn button(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(RULE))
            .text_size(px(12.))
            .text_color(if enabled { rgb(FG) } else { rgb(MUTED) })
            .when(enabled, |d| {
                d.cursor(CursorStyle::PointingHand)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        on_click(this, cx);
                        cx.notify();
                    }))
            })
            .child(label)
            .into_any_element()
    }
}

impl Focusable for StoopView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for StoopView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            self.focused_once = true;
            let handle = self.input.read(cx).focus_handle(cx);
            window.focus(&handle);
        }
        if let Some(op) = self.composer_op.take() {
            match op {
                ComposerOp::Set(text) => {
                    self.input.update(cx, |input, cx| input.set_content(&text, window, cx))
                }
                ComposerOp::Clear => {
                    self.input.update(cx, |input, cx| input.reset(window, cx))
                }
            }
        }

        // Sidebar: the thread catalog.
        let mut sidebar = div()
            .w(px(260.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_1()
            .p_2()
            .bg(rgb(PANEL))
            .border_r_1()
            .border_color(rgb(RULE))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(MUTED))
                            .child("THREADS"),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("btn-collapse-sidebar")
                            .text_size(px(12.))
                            .text_color(rgb(MUTED))
                            .cursor(CursorStyle::PointingHand)
                            .px_1()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sidebar_visible.toggle();
                                cx.notify();
                            }))
                            .child("«"),
                    ),
            );
        if self.threads.is_empty() {
            sidebar = sidebar.child(div().text_size(px(12.)).text_color(rgb(MUTED)).child("loading…"));
        }
        for (ix, t) in self.threads.iter().enumerate() {
            let selected = self.current.as_deref() == Some(t.id.as_str());
            let id = t.id.clone();
            let label = format!("{}{}", if t.pinned { "pin · " } else { "" }, t.title);
            sidebar = sidebar.child(
                div()
                    .id(("thread", ix))
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor(CursorStyle::PointingHand)
                    .when(selected, |d| d.bg(rgb(RULE)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open(id.clone());
                        cx.notify();
                    }))
                    .child(div().text_size(px(13.)).child(label))
                    .children(t.last_message_at.clone().map(|at| {
                        div().text_size(px(11.)).text_color(rgb(MUTED)).child(at)
                    })),
            );
        }

        // Status line.
        let mut status = format!(
            "{} · {} · loop: {}",
            self.profile.as_deref().unwrap_or("default"),
            self.conn.label(),
            self.loop_status.as_deref().unwrap_or("—"),
        );
        if let Some(m) = &self.model {
            status.push_str(&format!(" · {m}"));
            if let Some(w) = self.context_window {
                status.push_str(&format!(" (ctx {w})"));
            }
        }
        if let Some(u) = &self.usage {
            if let Some(total) = u.total_tokens {
                status.push_str(&format!(" · tokens {total}"));
            }
            if let Some(cost) = u.api_cost_usd {
                status.push_str(&format!(" · ${cost:.4}"));
            }
        }
        if self.turn_running {
            status.push_str(" · replying…");
        }

        let fg: Rgba = rgb(FG);
        let _ = fg;
        div()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar_visible.toggle();
                cx.notify();
            }))
            .on_action(cx.listener(Self::reconnect))
            .on_action(cx.listener(Self::new_thread_action))
            .on_action(cx.listener(Self::load_older_action))
            .on_action(cx.listener(|this, _: &StopTurn, _, cx| {
                this.stop_turn();
                cx.notify();
            }))
            .on_action(cx.listener(|_, _: &QuitApp, _, cx| cx.quit()))
            .on_action(cx.listener(|this, _: &PageUp, _, cx| this.page(true, cx)))
            .on_action(cx.listener(|this, _: &PageDown, _, cx| this.page(false, cx)))
            .size_full()
            .flex()
            .flex_row()
            .bg(rgb(BG))
            .text_color(rgb(FG))
            .font_family(SANS)
            .text_size(px(14.))
            .children(self.sidebar_visible.visible().then_some(sidebar))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .px_3()
                            .py_2()
                            .border_b_1()
                            .border_color(rgb(RULE))
                            .text_size(px(12.))
                            .text_color(rgb(MUTED))
                            .children((!self.sidebar_visible.visible()).then(|| {
                                div()
                                    .id("btn-expand-sidebar")
                                    .text_size(px(12.))
                                    .text_color(rgb(MUTED))
                                    .cursor(CursorStyle::PointingHand)
                                    .px_1()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sidebar_visible.toggle();
                                        cx.notify();
                                    }))
                                    .child("»")
                            }))
                            .child(status),
                    )
                    .child(
                        div().flex_1().flex().overflow_hidden().child(
                            list(
                                self.list_state.clone(),
                                cx.processor(|this, ix, _window, _cx| this.render_row(ix)),
                            )
                            .flex_1(),
                        ),
                    )
                    .children(self.notice.clone().map(|(text, err)| {
                        div()
                            .px_3()
                            .py_1()
                            .text_size(px(12.))
                            .text_color(if err { rgb(ERROR) } else { rgb(ACCENT) })
                            .child(text)
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .border_t_1()
                            .border_color(rgb(RULE))
                            .child(self.button("btn-stop", "Stop", self.turn_running, cx, |this, _| this.stop_turn()))
                            .child(self.button("btn-reconnect", "Reconnect", true, cx, |this, _| this.do_reconnect()))
                            .child(self.button("btn-load-older", "Load older", self.has_more && self.can_send, cx, |this, _| this.do_load_older()))
                            .child(self.button("btn-new-thread", "New thread", true, cx, |this, _| this.do_new_thread())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .px_3()
                            .py_2()
                            .border_t_1()
                            .border_color(rgb(RULE))
                            .font_family(MONO)
                            .child(div().text_color(rgb(ACCENT)).font_weight(FontWeight::BOLD).mr_2().child("›"))
                            .child(self.input.clone()),
                    ),
            )
    }
}
