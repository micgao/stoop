//! porch-chat: Puck's household front door, a standalone terminal client for
//! the loopback App Server. See DESIGN.md.

mod app;
mod config;
mod state;
mod transcript;
mod transport;
mod worker;

use std::io;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{self, Event as TermEvent, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use serde_json::{json, Value};

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen, crossterm::cursor::Show);
}

fn main() {
    let cfg = match config::Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("porch-chat: {e}");
            std::process::exit(2);
        }
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--probe") {
        std::process::exit(probe(&cfg));
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("porch-chat [--probe]\n  Tab threads/composer · Enter send/open · Alt-Enter newline · PgUp/PgDn scroll · Ctrl-R reconnect · Ctrl-C quit");
        return;
    }

    let registry = state::Registry::load(&cfg.registry_file, cfg.porch_conversation_id.clone());
    let local = state::LocalState::load(&cfg.state_file);
    let permission_mode = std::env::var("PORCH_CHAT_PERMISSION_MODE").ok().filter(|m| {
        matches!(m.as_str(), "standard" | "acceptEdits" | "unrestricted" | "strict")
    });

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let worker = worker::Worker::new(cfg.clone(), registry.clone(), permission_mode, cmd_rx, ev_tx);
    let handle = std::thread::spawn(move || worker.run());

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    if let Err(e) = enable_raw_mode().and_then(|_| execute!(io::stdout(), EnterAlternateScreen)) {
        eprintln!("porch-chat: terminal setup failed: {e}");
        std::process::exit(1);
    }
    let mut terminal = match Terminal::new(CrosstermBackend::new(io::stdout())) {
        Ok(t) => t,
        Err(e) => {
            restore_terminal();
            eprintln!("porch-chat: {e}");
            std::process::exit(1);
        }
    };

    let mut app = app::App::new(cmd_tx.clone(), registry, local, cfg.state_file.clone());
    app.start();
    let result: io::Result<()> = (|| {
        while !app.quit {
            while let Ok(e) = ev_rx.try_recv() {
                app.on_event(e);
            }
            terminal.draw(|f| app.draw(f))?;
            if event::poll(Duration::from_millis(50))? {
                match event::read()? {
                    TermEvent::Key(k) if k.kind != KeyEventKind::Release => app.on_key(k),
                    _ => {}
                }
            }
        }
        Ok(())
    })();
    let _ = cmd_tx.send(worker::Cmd::Quit);
    restore_terminal();
    let _ = handle.join();
    if let Err(e) = result {
        eprintln!("porch-chat: {e}");
        std::process::exit(1);
    }
}

/// Read-only wire check: list, retrieve the pin, list 100 newest messages.
/// Prints shapes and counts only — never message content or the token.
fn probe(cfg: &config::Config) -> i32 {
    let run = || -> Result<(), String> {
        let token = config::read_token(&cfg.token_file)?;
        let mut c = transport::Conn::connect(&cfg.ws_url, &token, "probe")?;
        let mut sink = |m: Value| println!("  (other frame: {})", m.get("type").and_then(Value::as_str).unwrap_or("?"));
        let r = c.request(
            "conversation_list",
            json!({"query": {"agent_id": cfg.agent_id, "limit": 100, "order": "desc", "order_by": "last_message_at", "archive_status": "unarchived"}}),
            "conversation_list_response",
            &mut sink,
        )?;
        let convs = r.get("conversations").and_then(Value::as_array).cloned().unwrap_or_default();
        let archived = convs.iter().filter(|c| c.get("archived").and_then(Value::as_bool) == Some(true)).count();
        println!("conversation_list: success={} rows={} archived_returned_despite_filter={archived}", r["success"], convs.len());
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
            "conversation_retrieve: agent_matches={} archived={}",
            conv.get("agent_id").and_then(Value::as_str) == Some(cfg.agent_id.as_str()),
            conv["archived"]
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
