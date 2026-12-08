//! stoop-chat: Puck's household front door, a standalone terminal client for
//! the loopback App Server. See DESIGN.md.

mod app;
#[allow(dead_code)] mod display;
mod approval;
mod config;
mod lease;
mod state;
mod transcript;
mod transport;
mod worker;

use std::io;
use std::sync::mpsc;
use std::time::Duration;

use std::sync::atomic::{AtomicBool, Ordering};

use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event as TermEvent, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use serde_json::{json, Value};

/// Set once the kitty keyboard protocol flags were pushed, so restore pops
/// exactly what was pushed.
static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

/// Auto-approval unless `STOOP_CHAT_PERMISSION_MODE` opts in to a stricter mode.
fn session_mode(cfg: &config::Config) -> String {
    match approval::session_mode(cfg.permission_mode.as_deref()) {
        Ok(m) => m.to_string(),
        Err(e) => {
            eprintln!("stoop-chat: {e}");
            std::process::exit(2);
        }
    }
}

fn restore_terminal() {
    if KEYBOARD_ENHANCED.swap(false, Ordering::SeqCst) {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen, crossterm::cursor::Show);
}

fn main() {
    // clap handles -h/--help (flags plus key bindings) and rejects unknown
    // flags with exit 2, before any config is read.
    let cli = <config::Cli as clap::Parser>::parse();
    if cli.list_profiles {
        std::process::exit(list_profiles());
    }
    let cfg = match config::Config::load(&cli.overrides) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("stoop-chat: {e}");
            std::process::exit(2);
        }
    };
    if cli.probe {
        std::process::exit(probe(&cfg));
    }
    if cli.list {
        std::process::exit(list(&cfg));
    }
    if let Some(id) = cli.lease_probe {
        // Cross-instance lease check: exit 0 if free (taken and released), 3 if held.
        match lease::acquire(&lease::lock_dir(&cfg.state_file), &id) {
            Ok(_) => {
                println!("lease {id}: free");
                std::process::exit(0)
            }
            Err(e) => {
                println!("lease {id}: {e}");
                std::process::exit(if e == lease::LeaseError::Held { 3 } else { 1 })
            }
        }
    }
    if cli.spike_turn {
        std::process::exit(spike_turn(&cfg, cli.message));
    }

    let mut registry = state::Registry::load(&cfg.registry_file, cfg.porch_conversation_id.clone());
    let local = state::LocalState::load(&cfg.state_file);
    registry.threads.extend(local.created_conversation_ids.iter().cloned());
    let permission_mode = Some(session_mode(&cfg));

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let worker = worker::Worker::new(cfg.clone(), registry.clone(), permission_mode, cmd_rx, ev_tx);
    let handle = std::thread::spawn(move || worker.run());

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    if let Err(e) = enable_raw_mode().and_then(|_| execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)) {
        eprintln!("stoop-chat: terminal setup failed: {e}");
        std::process::exit(1);
    }
    // Shift-Enter is only distinguishable from Enter under the kitty keyboard
    // protocol (CSI 13;2u). Disambiguate-only keeps unmodified Enter, Tab and
    // Backspace on their legacy bytes. Terminals without it send a bare CR
    // for Shift-Enter; Ctrl-J is the newline there.
    if crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)
        && execute!(io::stdout(), PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)).is_ok()
    {
        KEYBOARD_ENHANCED.store(true, Ordering::SeqCst);
    }
    let mut terminal = match Terminal::new(CrosstermBackend::new(io::stdout())) {
        Ok(t) => t,
        Err(e) => {
            restore_terminal();
            eprintln!("stoop-chat: {e}");
            std::process::exit(1);
        }
    };

    let mut app = app::App::new(cmd_tx.clone(), registry, local, Some(cfg.state_file.clone()));
    app.start();
    let result: io::Result<()> = (|| {
        let mut dirty = true;
        while !app.quit {
            loop {
                match ev_rx.try_recv() {
                    Ok(e) => {
                        app.on_event(e);
                        dirty = true;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    // Only a worker panic drops the sender while we run.
                    Err(mpsc::TryRecvError::Disconnected) => return Err(io::Error::other("the connection worker stopped unexpectedly")),
                }
            }
            // The startup catalog retry, and catalog labels that show an age.
            dirty |= app.tick(std::time::Instant::now());
            if dirty {
                terminal.draw(|f| app.draw(f))?;
                dirty = false;
            }
            // Drain queued input before the next draw; the first wait is the
            // tick that picks up worker events.
            let mut wait = Duration::from_millis(50);
            while !app.quit && event::poll(wait)? {
                match event::read()? {
                    TermEvent::Key(k) if k.kind != KeyEventKind::Release => app.on_key(k),
                    TermEvent::Paste(s) => app.on_paste(&s),
                    _ => {}
                }
                dirty = true;
                wait = Duration::ZERO;
            }
        }
        Ok(())
    })();
    let _ = cmd_tx.send(worker::Cmd::Quit);
    restore_terminal();
    // Let the worker close its socket, but never hang the shell on a stuck
    // request: process exit closes it (and releases the lease) anyway.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !handle.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Err(e) = result {
        eprintln!("stoop-chat: {e}");
        std::process::exit(1);
    }
}

/// Print the profiles in ~/.config/stoop: name, agent id, and which one is
/// the configured default. Never prints token paths' contents or tokens.
fn list_profiles() -> i32 {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from("."));
    let profiles = config::list_profiles(&home);
    if profiles.is_empty() {
        println!("no profiles in {}", config::stoop_dir(&home).display());
        println!("create one as <name>.env there (same format as ~/.config/puck-chat/env),");
        println!("and optionally set DEFAULT_PROFILE=<name> in {}/config", config::stoop_dir(&home).display());
        return 0;
    }
    let default = config::default_profile(&home);
    for (name, agent) in &profiles {
        println!(
            "{} {} agent={}",
            if default.as_deref() == Some(name.as_str()) { "default" } else { "       " },
            name,
            agent.as_deref().unwrap_or("-")
        );
    }
    0
}

/// Read-only catalog check through the real Worker path: the thread list the
/// sidebar would show (ids, pin mark, last activity; no titles or content).
fn list(cfg: &config::Config) -> i32 {
    if let Some(p) = &cfg.profile {
        println!("profile={p}");
    }
    let mut registry = state::Registry::load(&cfg.registry_file, cfg.porch_conversation_id.clone());
    registry.threads.extend(state::LocalState::load(&cfg.state_file).created_conversation_ids);
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let worker = worker::Worker::new(cfg.clone(), registry, None, cmd_rx, ev_tx);
    let handle = std::thread::spawn(move || worker.run());
    let _ = cmd_tx.send(worker::Cmd::Catalog);
    let code = match ev_rx.recv_timeout(Duration::from_secs(60)) {
        Ok(worker::Event::Catalog(Ok(threads))) => {
            println!("threads={}", threads.len());
            for t in &threads {
                println!("{} {} {}", if t.pinned { "pin" } else { "   " }, t.id, t.last_message_at.as_deref().unwrap_or("-"));
            }
            0
        }
        Ok(worker::Event::Catalog(Err(e))) => {
            eprintln!("list failed: {e}");
            1
        }
        Ok(_) | Err(_) => {
            eprintln!("list failed: no catalog answer");
            1
        }
    };
    let _ = cmd_tx.send(worker::Cmd::Quit);
    let _ = handle.join();
    code
}

/// Read-only wire check: list, retrieve the pin, list 100 newest messages.
/// Prints shapes and counts only — never message content or the token.
fn probe(cfg: &config::Config) -> i32 {
    let run = || -> Result<(), String> {
        let token = config::read_token(&cfg.token_file)?;
        let mut c = transport::Conn::connect(&cfg.ws_url, &token, "probe")?;
        let mut sink = |m: Value| -> Option<Value> { println!("  (other frame: {})", m.get("type").and_then(Value::as_str).unwrap_or("?")); None };
        let r = c.request(
            "conversation_list",
            json!({"query": {"agent_id": cfg.agent_id, "limit": 100, "order": "desc", "order_by": "last_message_at", "archive_status": "unarchived"}}),
            "conversation_list_response",
            &mut sink,
        )?;
        let convs = r.get("conversations").and_then(Value::as_array).cloned().unwrap_or_default();
        let archived = convs.iter().filter(|c| c.get("archived").and_then(Value::as_bool) == Some(true)).count();
        println!("conversation_list: success={} rows={} archived_returned_despite_filter={archived}", r["success"], convs.len());
        let mut probe_sink = |_m: Value| -> Option<Value> { None };
        match worker::list_agent_catalog(&mut c, &cfg.agent_id, &mut probe_sink) {
            Ok((rows, pages)) => {
                println!("catalog (agent, unarchived): threads={} pages={pages}", rows.len());
                for t in rows.iter().take(15) {
                    println!("  {} last_message_at={}", t.get("id").and_then(Value::as_str).unwrap_or("?"), t.get("last_message_at").unwrap_or(&Value::Null));
                }
            }
            Err(e) => println!("catalog: {e}"),
        }
        let registry = state::Registry::load(&cfg.registry_file, cfg.porch_conversation_id.clone());
        println!("registry: pin={:?} members={}", registry.pin, registry.members().len());
        for id in registry.members() {
            let row = convs.iter().find(|c| c.get("id").and_then(Value::as_str) == Some(id.as_str()));
            let status = match row {
                Some(c) if c.get("archived").and_then(Value::as_bool) == Some(true) => "archived (filtered)".to_string(),
                Some(_) => "listed".to_string(),
                None => {
                    let r = c.request("conversation_retrieve", json!({"conversation_id": id}), "conversation_retrieve_response", &mut sink)?;
                    match transport::ensure(&r, "conversation", "conversation_retrieve") {
                        Ok(v) if v.get("archived").and_then(Value::as_bool) == Some(true) => "not in page; archived (filtered)".into(),
                        Ok(_) => "not in page; retrieved".into(),
                        Err(e) => format!("not in page; {e}"),
                    }
                }
            };
            println!("  member {id}: {status}");
        }
        let Some(pin) = registry.pin.clone() else { return Err("no pin configured".into()) };
        let r = c.request("conversation_retrieve", json!({"conversation_id": pin}), "conversation_retrieve_response", &mut sink)?;
        let conv = transport::ensure(&r, "conversation", "conversation_retrieve")?;
        println!(
            "conversation_retrieve: agent_matches={} archived={} created_at={}",
            conv.get("agent_id").and_then(Value::as_str) == Some(cfg.agent_id.as_str()),
            conv["archived"],
            conv["created_at"]
        );
        let r = c.request(
            "conversation_messages_list",
            json!({"conversation_id": pin, "query": {"order": "desc", "limit": worker::HISTORY_LIMIT}}),
            "conversation_messages_list_response",
            &mut sink,
        )?;
        let msgs = r.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut acc = transcript::Accumulator::default();
        acc.rebase(&msgs, true);
        let (mut text, mut tools) = (0, 0);
        for row in acc.rows() {
            match row {
                transcript::Row::Text { .. } => text += 1,
                transcript::Row::Tool { .. } => tools += 1,
            }
        }
        println!(
            "conversation_messages_list: messages={} has_more={} next_before_present={} -> rows: text={text} tool={tools}",
            msgs.len(),
            r.get("has_more").unwrap_or(&Value::Null),
            r.get("next_before").is_some_and(|v| !v.is_null())
        );
        // Load Older parity: does the server honor larger single pages?
        for limit in [200u64, worker::HISTORY_CAP] {
            let r = c.request(
                "conversation_messages_list",
                json!({"conversation_id": pin, "query": {"order": "desc", "limit": limit}}),
                "conversation_messages_list_response",
                &mut sink,
            )?;
            let n = r.get("messages").and_then(Value::as_array).map(Vec::len).unwrap_or(0);
            println!("  page limit={limit}: messages={n} has_more={}", r.get("has_more").unwrap_or(&Value::Null));
        }
        c.close();
        Ok(())
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("probe failed: {e}");
            1
        }
    }
}

/// Spike work order: create a dedicated thread, run one live turn through the
/// real Worker → App path, render the transcript pane, archive the thread,
/// confirm it leaves the filtered catalog, disconnect. Never touches existing
/// conversations: the only send target is the id `conversation_create` returns.
fn spike_turn(cfg: &config::Config, message: Option<String>) -> i32 {
    use ratatui::backend::TestBackend;
    use std::time::Instant;
    use worker::{Cmd, Event};

    let mut registry = state::Registry::load(&cfg.registry_file, cfg.porch_conversation_id.clone());
    let local = state::LocalState::load(&cfg.state_file);
    registry.threads.extend(local.created_conversation_ids.iter().cloned());
    let existing = registry.members();

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let mut w = worker::Worker::new(cfg.clone(), registry.clone(), Some(session_mode(cfg)), cmd_rx, ev_tx);
    w.trace = true;
    let handle = std::thread::spawn(move || w.run());
    let mut app = app::App::new(cmd_tx.clone(), registry, state::LocalState::default(), None);

    let t0 = Instant::now();
    let stamp = |t: &Instant| format!("{:>6.2}s", t.elapsed().as_secs_f64());
    let mut log: Vec<String> = Vec::new();
    let fail = |msg: String, log: &mut Vec<String>| {
        log.push(format!("FAIL {msg}"));
        eprintln!("spike: {msg}");
    };

    // Pump events until `done` says stop, or timeout.
    macro_rules! pump {
        ($secs:expr, |$e:ident| $body:block) => {{
            let deadline = Instant::now() + Duration::from_secs($secs);
            let mut ok = false;
            while Instant::now() < deadline {
                match ev_rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(Event::Trace(line)) => log.push(format!("{} frame {line}", stamp(&t0))),
                    Ok($e) => {
                        let stop: bool = $body;
                        if stop {
                            ok = true;
                            break;
                        }
                    }
                    Err(_) => {}
                }
            }
            ok
        }};
    }

    let mut code = 1;
    'run: {
        // 1–3. Composer-first-send: Ctrl-N (no conversation selected), type,
        // Enter. The app records the intent, creates via the wire, registers in
        // local state, opens, and only then sends the draft.
        let msg = message.unwrap_or_else(|| {
            "stoop-chat spike (safe to ignore)\nThis is an automated check from the new stoop-chat terminal client, in a throwaway thread. \
             Please reply with one short sentence, and nothing else."
                .to_string()
        });
        app.on_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char('n'), crossterm::event::KeyModifiers::CONTROL));
        app.submit(&msg);
        log.push(format!("{} Ctrl-N + Enter: pending_create recorded={} (draft kept in composer)", stamp(&t0), app.pending_create_recorded()));
        let mut created: Option<String> = None;
        let mut collided = false;
        let started = pump!(60, |e| {
            match e {
                Event::Created(Ok(id)) => {
                    // Safety: the only send target is the id this create returns.
                    if existing.contains(&id) || cfg.porch_conversation_id.as_deref() == Some(id.as_str()) {
                        collided = true;
                        true
                    } else {
                        log.push(format!("{} conversation_create → {id}", stamp(&t0)));
                        created = Some(id.clone());
                        app.on_event(Event::Created(Ok(id)));
                        log.push(format!("{}   registered in local state={}", stamp(&t0), app.is_registered(created.as_deref().unwrap())));
                        false
                    }
                }
                Event::Created(Err(f)) => {
                    log.push(format!("{} create failed: {} uncertain={}", stamp(&t0), f.error, f.uncertain));
                    app.on_event(Event::Created(Err(f)));
                    true
                }
                other => {
                    let opened = matches!(&other, Event::Opened { .. });
                    app.on_event(other);
                    if opened {
                        log.push(format!("{} opened {:?}; first send dispatched={}", stamp(&t0), app.current_id(), app.replying()));
                    }
                    app.replying()
                }
            }
        });
        if collided {
            fail("created id collides with an existing thread; refusing to send".into(), &mut log);
            break 'run;
        }
        let Some(id) = created else {
            fail(format!("first-send creation failed: {:?}", app.notice_text()), &mut log);
            break 'run;
        };
        if !started || app.current_id().as_deref() != Some(id.as_str()) {
            fail(format!("first send did not start in {id}: {:?}", app.notice_text()), &mut log);
            break 'run;
        }
        log.push(format!("{} sent input/create_message into {id} (composer cleared={})", stamp(&t0), app.composer_empty()));
        let mut succeeded = false;
        let settled = pump!(240, |e| {
            succeeded = matches!(&e, Event::TurnDone { success: true, .. });
            let label = match &e {
                Event::Delta { msg, .. } => Some(format!("delta→{}", delta_label(msg))),
                Event::LoopStatus { status, .. } => Some(format!("loop_status {status}")),
                Event::Usage { usage, .. } => Some(format!("usage {usage:?}")),
                Event::TurnDone { success, stop_reason, detail, .. } => Some(format!("TURN DONE success={success} stop_reason={stop_reason:?} detail={detail:?}")),
                Event::Notice(n) => Some(format!("notice {n}")),
                Event::SendFailed { error, .. } => Some(format!("send failed {error}")),
                Event::Disconnected { error, .. } => Some(format!("disconnected {error}")),
                _ => None,
            };
            if let Some(l) = label {
                log.push(format!("{}   app {l}", stamp(&t0)));
            }
            let end = matches!(&e, Event::TurnDone { .. } | Event::SendFailed { .. } | Event::Disconnected { .. });
            app.on_event(e);
            end
        });
        // Let the trailing frames (loop status, usage) land.
        pump!(3, |e| {
            app.on_event(e);
            false
        });
        if !settled || app.replying() {
            fail("turn did not settle".into(), &mut log);
        } else if !succeeded {
            fail("turn did not succeed".into(), &mut log);
        }

        // 4. Render the real transcript pane.
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut screen = Vec::new();
        for y in 0..buf.area.height {
            let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect();
            screen.push(line.trim_end().to_string());
        }
        log.push("---- rendered screen (120x30, TestBackend) ----".into());
        log.extend(screen.into_iter().filter(|l| !l.is_empty()));
        log.push("---- rows ----".into());
        for r in app.rows() {
            log.push(match r {
                transcript::Row::Text { kind, text, otid } => format!("row {kind:?} otid={otid:?} {}ch", text.chars().count()),
                transcript::Row::Tool { tool_call_id, tool_name, input, status, result, .. } => {
                    let res = result.as_ref().map(|(c, e)| format!("error={e} {:?}", c.chars().take(80).collect::<String>()));
                    format!("row Tool id={tool_call_id} name={tool_name} status={status:?} input={input} result={res:?}")
                }
            });
        }

        // 4b. Load Older over the live socket (a fresh thread has no more).
        app.on_key(crossterm::event::KeyEvent::new(crossterm::event::KeyCode::Char('o'), crossterm::event::KeyModifiers::CONTROL));
        let _ = cmd_tx.send(Cmd::LoadOlder { gen: app.generation(), limit: worker::next_history_limit(worker::HISTORY_LIMIT) });
        pump!(30, |e| {
            let done = matches!(&e, Event::History { .. });
            if let Event::History { limit, result, .. } = &e {
                log.push(format!("{} load older: limit={limit} {}", stamp(&t0), match result { Ok((m, more)) => format!("ok messages={} has_more={more}", m.len()), Err(e) => format!("error {e}") }));
            }
            app.on_event(e);
            done
        });
        log.push(format!("{} rows after load-older rebase: {}", stamp(&t0), app.rows().len()));

        // 4c. Rename (conversation_update summary).
        let _ = cmd_tx.send(Cmd::Rename { conversation_id: id.clone(), summary: "stoop-chat spike (renamed)".into() });
        pump!(30, |e| {
            match e {
                Event::Renamed(r) => {
                    log.push(format!("{} rename: {r:?}", stamp(&t0)));
                    true
                }
                other => {
                    app.on_event(other);
                    false
                }
            }
        });

        // 5. Archive and confirm it leaves the filtered catalog.
        let _ = cmd_tx.send(Cmd::Archive { conversation_id: id.clone() });
        let archived = pump!(30, |e| { match e {
            Event::Archived(r) => {
                log.push(format!("{} archive: {r:?}", stamp(&t0)));
                r.is_ok()
            }
            other => {
                app.on_event(other);
                false
            }
        } });
        if !archived {
            fail("archive failed".into(), &mut log);
            break 'run;
        }
        let _ = cmd_tx.send(Cmd::Catalog);
        pump!(30, |e| {
            let is_cat = matches!(&e, Event::Catalog(_));
            app.on_event(e);
            is_cat
        });
        let still_listed = app.thread_ids().contains(&id);
        log.push(format!("{} catalog after archive: {} threads, spike listed={still_listed}", stamp(&t0), app.thread_ids().len()));
        if still_listed {
            fail("archived spike thread still listed".into(), &mut log);
            break 'run;
        }
        code = if log.iter().any(|l| l.starts_with("FAIL")) { 1 } else { 0 };
    }

    // 6. Disconnect cleanly.
    let _ = cmd_tx.send(Cmd::Quit);
    let joined = handle.join().is_ok();
    log.push(format!("{} worker joined cleanly={joined}", stamp(&t0)));
    for l in &log {
        println!("{l}");
    }
    code
}

fn delta_label(m: &transcript::SdkMsg) -> String {
    use transcript::SdkMsg::*;
    match m {
        Text { kind, text, run_id, seq_id, .. } => format!("{kind:?} text +{}ch run={run_id:?} seq={seq_id:?}", text.chars().count()),
        ToolCall { tool_call_id, tool_name, .. } => format!("tool row {tool_name} id={tool_call_id}"),
        ToolResult { tool_call_id, is_error, .. } => format!("tool result id={tool_call_id} error={is_error}"),
        Error { message, stop_reason, .. } => format!("error {stop_reason}: {message}"),
        Retry { reason, attempt, .. } => format!("retry {reason} #{attempt}"),
        StreamEvent(ev) => format!("stream_event {}", ev.get("message_type").and_then(Value::as_str).unwrap_or("?")),
    }
}
