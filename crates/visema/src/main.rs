//! Entry point for the `visema` executable — the Rust port of the Python
//! `visema` bot, headless.
//!
//! - `visema --bot` enables dual-account mode (broadcaster + bot).
//! - `visema --verbose` enables debug logging.
//!
//! XDG layout (see [`visema_core::paths`]):
//! - `~/.config/visema/` — `config.yaml`, `.env`, `rewards.json`
//! - `~/.local/share/visema/` — `sounds/` (audio library)
//!
//! Twitch credentials live in the shared `twitch-auth` store, not here.
//!
//! Startup is two-phase (see [`visema_core::VisemaApp`]): phase 1
//! (`VisemaApp::init`) is synchronous and network-free; phase 2
//! (`VisemaApp::start`) binds the overlay port, authenticates the Twitch
//! account(s) (Device Code Flow when tokens are missing — the prompt is
//! printed to the terminal) and starts the EventSub listeners.

use std::sync::Arc;

use visema_core::paths::VisemaPaths;
use visema_core::VisemaApp;

struct Args {
    use_bot: bool,
    verbose: bool,
}

fn parse_args() -> Args {
    let mut args = Args {
        use_bot: false,
        verbose: false,
    };
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--bot" => args.use_bot = true,
            "--verbose" => args.verbose = true,
            other => {
                eprintln!("visema: unknown argument '{other}'");
                eprintln!("usage: visema [--bot] [--verbose]");
                std::process::exit(2);
            }
        }
    }
    args
}

fn main() {
    let args = parse_args();

    tracing_subscriber::fmt()
        .with_max_level(if args.verbose {
            tracing::Level::DEBUG
        } else {
            tracing::Level::INFO
        })
        .init();

    let paths = VisemaPaths::init();
    let state = VisemaApp::init(&paths.config_dir, &paths.data_dir);

    let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");

    // Phase 2 (overlay server, Twitch auth, EventSub) runs in the same
    // select as the signal handlers, so Ctrl+C / SIGTERM during the Device
    // Code Flow (first launch) terminates the process.
    let app = runtime.block_on(async move {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        tokio::select! {
            result = VisemaApp::start(Arc::clone(&state), args.use_bot) => result,
            _ = tokio::signal::ctrl_c() => Err("interrupted (Ctrl+C)".into()),
            _ = sigterm.recv() => Err("terminated (SIGTERM)".into()),
        }
    });

    let app = match app {
        Ok(app) => app,
        Err(msg) => {
            eprintln!("visema: {msg}");
            std::process::exit(1);
        }
    };

    // Bot running: wait for the termination signal, then shut down.
    runtime.block_on(async move {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sigterm.recv() => {},
        }
    });
    runtime.block_on(app.shutdown());
}