//! stoop-gpui: the GPUI front-end for the household chat client.
//!
//! Same UI-independent core as the ratatui TUI (src/main.rs), shared by
//! including the core modules directly; the TUI's `app` module is not
//! part of this bin (see the shim below).

#[path = "approval.rs"]
mod approval;
#[path = "config.rs"]
mod config;
#[path = "display.rs"]
mod display;
#[path = "lease.rs"]
mod lease;
#[path = "state.rs"]
mod state;
#[path = "transcript.rs"]
mod transcript;
#[path = "transport.rs"]
mod transport;
#[path = "worker.rs"]
mod worker;

// `state.rs` production code calls `crate::app::new_otid()` (for
// PendingCreate ids). The real `app` module is the ratatui UI, which this
// bin does not include, so this shim provides only `new_otid` — copied
// verbatim from src/app.rs — so the shared core compiles in this bin
// crate. The GPUI view also uses it for optimistic-send otids, exactly
// as the TUI does.
mod app {
    /// A fresh otid (UUID v4 shape) from the OS RNG; matches Puck Chat's
    /// `[A-Za-z0-9-]{1,64}` check. (Copied from src/app.rs.)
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
}

#[path = "gpui/text_input.rs"]
mod text_input;
#[path = "gpui/view.rs"]
mod view;

use std::sync::mpsc;

use clap::Parser;
use gpui::{actions, App, AppContext, Application, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions, size, px};

actions!(stoop_gpui_main, [Quit]);

/// The stoop-gpui command line: only the shared per-run overrides.
/// (config::Cli also carries the TUI's probe/list/spike modes, so it is
/// deliberately not reused here.)
#[derive(Debug, Parser)]
#[command(name = "stoop-gpui", about = "Puck's household chat client (GPUI) for the loopback App Server.")]
struct GpuiCli {
    #[command(flatten)]
    overrides: config::Overrides,
}

fn main() {
    let cli = GpuiCli::parse();
    let cfg = match config::Config::load(&cli.overrides) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("stoop-gpui: {e}");
            std::process::exit(2);
        }
    };
    let permission_mode = match approval::session_mode(cfg.permission_mode.as_deref()) {
        Ok(m) => Some(m.to_string()),
        Err(e) => {
            eprintln!("stoop-gpui: {e}");
            std::process::exit(2);
        }
    };

    // Registry + local state, exactly as src/main.rs builds them.
    let mut registry = state::Registry::load(&cfg.registry_file, cfg.porch_conversation_id.clone());
    let local = state::LocalState::load(&cfg.state_file);
    registry.threads.extend(local.created_conversation_ids.iter().cloned());
    let profile = cfg.profile.clone();
    let state_file = cfg.state_file.clone();

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let worker = worker::Worker::new(cfg, registry.clone(), permission_mode, cmd_rx, ev_tx);
    std::thread::spawn(move || worker.run());

    let quit_tx = cmd_tx.clone();
    Application::new().run(move |cx: &mut App| {
        text_input::bind_keys(cx);
        view::bind_keys(cx);
        cx.bind_keys([KeyBinding::new("ctrl-q", Quit, None)]);
        let quit_tx_action = quit_tx.clone();
        cx.on_action(move |_: &Quit, cx| {
            let _ = quit_tx_action.send(worker::Cmd::Quit);
            cx.quit();
        });
        // Window close is the normal quit path: tell the worker too.
        let quit_tx_close = quit_tx.clone();
        cx.on_window_closed(move |_| {
            let _ = quit_tx_close.send(worker::Cmd::Quit);
        })
        .detach();

        // The view is created up front (as in gpui-porch's main), so the
        // window closure only has to hand it over.
        let view = cx.new(|cx| {
            view::StoopView::new(cmd_tx.clone(), ev_rx, registry, local, state_file, profile, cx)
        });
        let bounds = Bounds::centered(None, size(px(1100.), px(800.)), cx);
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions { title: Some("Stoop".into()), ..Default::default() }),
                app_id: Some("stoop-gpui".into()),
                ..Default::default()
            },
            |window, _cx| {
                // GPUI 0.2.2's Wayland backend ignores TitlebarOptions.title.
                window.set_window_title("Stoop");
                view.clone()
            },
        );
        if let Err(err) = opened {
            eprintln!("stoop-gpui: could not open window: {err:#}");
            cx.quit();
            return;
        }
        cx.activate(true);
    });
}
