//! booksearch: a terminal UI for searching and sharing the ebooks in a folder.
//!
//! - `indexer` walks the folder on a background thread and keeps the `db` index current.
//! - `app` holds the state and handles keys; `search` does the matching.
//! - `ui` draws it; `share` sends a book over magic-wormhole.
//! - This file parses the command line and owns the terminal and the event loop.

mod app;
mod book;
mod db;
mod indexer;
mod probe;
mod search;
mod share;
mod text;
mod ui;

use anyhow::{bail, Context, Result};
use app::App;
use crossterm::{
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEvent},
    execute,
};
use ratatui::DefaultTerminal;
use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    process::ExitCode,
    sync::mpsc,
    time::Duration,
};

const USAGE: &str = "\
Search and share the ebooks in a folder.

Usage: booksearch [FOLDER]

Arguments:
  [FOLDER]  Library to search, including its subfolders [default: current folder]

Options:
  -h, --help     Print help
  -V, --version  Print version

Keys:
  type           filter by title, author or file name
  up/down        select (also ctrl-p/ctrl-n, pgup/pgdn, home/end)
  enter          send the selected book over magic-wormhole
  ctrl-o         open the selected book in its default app
  esc            quit

The index is kept in FOLDER/.booksearch.db and FOLDER/.booksearch_covers/.
Your books are never modified.";

/// How often to look for news from background threads, which can't wake the event loop.
const TICK: Duration = Duration::from_millis(100);

enum Cli {
    Run(PathBuf),
    Help,
    Version,
}

fn parse_args(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Cli, String> {
    let mut folder = None;
    let mut options_ended = false;
    for arg in args {
        match arg.to_str() {
            Some("--") if !options_ended => options_ended = true,
            Some("-h" | "--help") if !options_ended => return Ok(Cli::Help),
            Some("-V" | "--version") if !options_ended => return Ok(Cli::Version),
            Some(flag) if !options_ended && flag.starts_with('-') && flag != "-" => {
                return Err(format!("unknown option '{flag}'"));
            }
            _ if folder.is_some() => return Err("expected at most one folder".into()),
            _ => folder = Some(PathBuf::from(arg)),
        }
    }
    Ok(Cli::Run(folder.unwrap_or_else(|| PathBuf::from("."))))
}

fn main() -> ExitCode {
    let folder = match parse_args(std::env::args_os().skip(1)) {
        Ok(Cli::Run(folder)) => folder,
        Ok(Cli::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(Cli::Version) => {
            println!("booksearch {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("booksearch: {e}\nTry 'booksearch --help'.");
            return ExitCode::from(2);
        }
    };
    match run(folder) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("booksearch: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(folder: PathBuf) -> Result<()> {
    let root = folder
        .canonicalize()
        .with_context(|| format!("cannot open folder {}", folder.display()))?;
    if !root.is_dir() {
        bail!("{} is not a folder", folder.display());
    }
    if !io::stdout().is_terminal() {
        bail!("this is an interactive program and needs a terminal");
    }

    let books = db::load_all(&db::open(&root)?)?;
    let (tx, rx) = mpsc::channel();
    indexer::spawn(root.clone(), tx);
    let mut app = App::new(books, rx, root);

    // Also installs a panic hook that restores the terminal before the panic prints.
    // Mouse capture stays off so the wormhole code can be selected and copied.
    let mut terminal = ratatui::try_init().context("cannot set up the terminal")?;
    let result = probe_terminal(&mut terminal, &mut app).and_then(|quit| {
        if quit {
            return Ok(());
        }
        // Enabled only now: the probe reads raw bytes and doesn't know paste markers.
        let _ = execute!(io::stdout(), EnableBracketedPaste);
        let result = event_loop(&mut terminal, &mut app);
        let _ = execute!(io::stdout(), DisableBracketedPaste);
        result
    });
    ratatui::restore();
    result
}

fn apply_keys(app: &mut App, keys: Vec<KeyEvent>) -> bool {
    keys.into_iter().any(|k| app.handle_key(k))
}

/// Detect image support with the UI already up. Keys typed before or during detection
/// (including while the index loaded) are applied as they arrive instead of being
/// swallowed. Returns true if one of them quit the app.
#[cfg(unix)]
fn probe_terminal(terminal: &mut DefaultTerminal, app: &mut App) -> Result<bool> {
    use ratatui_image::picker::Picker;
    use std::{
        io::Write,
        process::{Command, Stdio},
        time::Instant,
    };

    if !io::stdin().is_terminal() {
        app.picker = Some(Picker::halfblocks());
        return Ok(false);
    }
    terminal.draw(|f| ui::draw(f, app))?;

    let tmux = probe::in_tmux();
    if tmux {
        // Replies only make it back through tmux with passthrough on.
        let _ = Command::new("tmux")
            .args(["set", "-p", "allow-passthrough", "on"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let mut out = io::stdout();
    out.write_all(probe::query(tmux).as_bytes())?;
    out.flush()?;

    let mut p = probe::Probe::default();
    let mut pending = Vec::new();
    let mut quit = false;
    let deadline = Instant::now() + probe::PROBE_TIMEOUT;
    // Even after a quit key, wait for the replies: leaving earlier would dump them
    // into the shell prompt.
    while !p.done {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if let Some(bytes) = probe::read_stdin(left.min(TICK))? {
            pending.extend(p.feed(&bytes));
        }
        let keys = probe::decode_keys(&mut pending, false);
        if !quit {
            quit = apply_keys(app, keys);
            app.poll_background();
            terminal.draw(|f| ui::draw(f, app))?;
        }
    }
    pending.extend(p.finish());
    let keys = probe::decode_keys(&mut pending, true);
    quit = quit || apply_keys(app, keys);
    app.picker = Some(p.picker());
    Ok(quit)
}

#[cfg(not(unix))]
fn probe_terminal(_terminal: &mut DefaultTerminal, app: &mut App) -> Result<bool> {
    use ratatui_image::picker::Picker;
    app.picker = Some(Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks()));
    Ok(false)
}

fn event_loop(terminal: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    let mut dirty = true;
    loop {
        dirty |= app.poll_background();
        if dirty {
            terminal.draw(|f| ui::draw(f, app))?;
            dirty = false;
        }
        // With nothing running in the background, sleep until the next key instead of
        // waking up ten times a second for nothing.
        let has_event = if app.is_busy() {
            event::poll(TICK)?
        } else {
            true
        };
        if !has_event {
            continue;
        }
        // Handle everything already queued before redrawing, so fast typing or a
        // paste costs one redraw instead of one per character.
        loop {
            match event::read()? {
                Event::Key(key) => {
                    if app.handle_key(key) {
                        return Ok(());
                    }
                }
                Event::Paste(text) => app.handle_paste(&text),
                _ => {} // A resize needs nothing but the redraw below.
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
        dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, String> {
        parse_args(args.iter().map(std::ffi::OsString::from))
    }

    #[test]
    fn command_line() {
        assert!(matches!(parse(&[]), Ok(Cli::Run(p)) if p.as_os_str() == "."));
        assert!(matches!(parse(&["~/books"]), Ok(Cli::Run(p)) if p.as_os_str() == "~/books"));
        assert!(matches!(parse(&["--", "-odd"]), Ok(Cli::Run(p)) if p.as_os_str() == "-odd"));
        assert!(matches!(parse(&["x", "--help"]), Ok(Cli::Help)));
        assert!(matches!(parse(&["-V"]), Ok(Cli::Version)));
        assert!(parse(&["--frobnicate"]).is_err());
        assert!(parse(&["a", "b"]).is_err());
    }
}
