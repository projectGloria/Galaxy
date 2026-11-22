//! Galaxy: find & replace across a folder, in a terminal UI. Usage: `galaxy [FOLDER]`.

mod banner;
mod engine;
mod ui;

use std::path::PathBuf;

use ratatui::crossterm::event::{DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::SetTitle;

const HELP: &str = "Galaxy - blazing fast find & replace across a folder

Usage: galaxy [FOLDER]

Opens the terminal UI on FOLDER (default: the current folder).
Right-click a folder in Explorer and pick \"Galaxy\" to open it there.";

/// Explorer hands `"C:\"` over as `C:"` because the backslash escapes the closing quote.
fn clean_arg(a: &str) -> PathBuf {
    let mut s = a.trim().trim_end_matches('"').to_string();
    if s.ends_with(':') {
        s.push('\\');
    }
    PathBuf::from(s)
}

fn root(arg: Option<String>) -> Result<PathBuf, String> {
    let p = match arg {
        Some(a) => clean_arg(&a),
        None => {
            let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
            // Started from the Start Menu shortcut: the working folder is the install folder, which is never
            // what you want to edit. Use the home folder instead.
            let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.to_path_buf()));
            match (exe_dir, std::env::var_os("USERPROFILE")) {
                (Some(d), Some(home)) if same(&d, &cwd) => PathBuf::from(home),
                _ => cwd,
            }
        }
    };
    let p = std::fs::canonicalize(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    if !p.is_dir() {
        return Err(format!("{} is not a folder", ui::display_path(&p)));
    }
    Ok(p)
}

fn same(a: &std::path::Path, b: &std::path::Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    match first.as_deref() {
        Some("-h" | "--help" | "/?") => return println!("{HELP}"),
        Some("-V" | "--version") => return println!("galaxy {}", env!("CARGO_PKG_VERSION")),
        Some("--snapshot") => {
            // Hidden: render one frame to text, for checking the layout. --snapshot W H FOLDER [FIND [REPLACE]]
            let a: Vec<String> = args.collect();
            let w = a.first().and_then(|s| s.parse().ok()).unwrap_or(120);
            let h = a.get(1).and_then(|s| s.parse().ok()).unwrap_or(40);
            let dir = root(a.get(2).cloned()).unwrap_or_else(|e| fail(&e));
            return print!("{}", ui::snapshot(dir, w, h, a.get(3).map_or("", |s| s), a.get(4).map_or("", |s| s)));
        }
        _ => {}
    }
    let dir = root(first).unwrap_or_else(|e| fail(&e));

    let mut term = ratatui::init();
    struct TermGuard;
    impl Drop for TermGuard {
        fn drop(&mut self) {
            let _ = execute!(std::io::stdout(), DisableMouseCapture, DisableBracketedPaste);
            ratatui::restore();
        }
    }
    let _guard = TermGuard;
    let _ = execute!(
        std::io::stdout(),
        EnableBracketedPaste,
        EnableMouseCapture,
        SetTitle(format!("Galaxy · {}", ui::display_path(&dir)))
    );
    let r = ui::App::new(dir).run(&mut term);
    drop(_guard);
    if let Err(e) = r {
        fail(&e.to_string());
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("galaxy: {msg}");
    if std::env::args().len() <= 2 {
        // Opened from Explorer: keep the window up long enough to read the error.
        eprintln!("Press Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    std::process::exit(1)
}
