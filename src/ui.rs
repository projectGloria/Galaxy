//! The terminal UI: find and replace fields, live results as you type, include/exclude files, apply, undo.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use regex::bytes::Regex;

use crate::banner;
use crate::engine::{self, ApplyReport, Kind, Query, SearchResult};

const AQUA: Color = Color::Rgb(0x5e, 0xf0, 0xf2);
const CYAN: Color = Color::Rgb(0x22, 0xc8, 0xe0);
const BLUE: Color = Color::Rgb(0x2e, 0x8b, 0xe8);
const INDIGO: Color = Color::Rgb(0x6a, 0x80, 0xf0);
const RULE: Color = Color::Rgb(0x3a, 0x7b, 0xd0);
const TEXT: Color = Color::Rgb(0xd8, 0xe4, 0xf0);
const MUTED: Color = Color::Rgb(0x7f, 0x8c, 0x9e);
const FAINT: Color = Color::Rgb(0x4d, 0x58, 0x68);
const BOX: Color = Color::Rgb(0x5a, 0x66, 0x7a);
const SEL_BG: Color = Color::Rgb(0x12, 0x26, 0x3c);
const OLD_FG: Color = Color::Rgb(0xff, 0x7a, 0x93);
const OLD_BG: Color = Color::Rgb(0x3a, 0x12, 0x1c);
const NEW_FG: Color = Color::Rgb(0x7d, 0xf9, 0xfb);
const NEW_BG: Color = Color::Rgb(0x0b, 0x3a, 0x44);
const OK: Color = Color::Rgb(0x5e, 0xf0, 0xb0);
const ERR: Color = Color::Rgb(0xff, 0x6b, 0x7f);

const DESC: &str = "Find & replace across every file, blazing fast";
const DEBOUNCE: Duration = Duration::from_millis(90);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Default)]
struct Input {
    text: String,
    cur: usize,
}

impl Input {
    fn byte(&self, ci: usize) -> usize {
        self.text.char_indices().nth(ci).map_or(self.text.len(), |(i, _)| i)
    }
    fn len(&self) -> usize {
        self.text.chars().count()
    }
    fn insert(&mut self, c: char) {
        let b = self.byte(self.cur);
        self.text.insert(b, c);
        self.cur += 1;
    }
    fn backspace(&mut self) -> bool {
        if self.cur == 0 {
            return false;
        }
        self.cur -= 1;
        let b = self.byte(self.cur);
        self.text.remove(b);
        true
    }
    fn delete(&mut self) -> bool {
        if self.cur >= self.len() {
            return false;
        }
        let b = self.byte(self.cur);
        self.text.remove(b);
        true
    }
    fn delete_word(&mut self) -> bool {
        let chars: Vec<char> = self.text.chars().collect();
        let mut i = self.cur;
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        if i == self.cur {
            return false;
        }
        let (a, b) = (self.byte(i), self.byte(self.cur));
        self.text.replace_range(a..b, "");
        self.cur = i;
        true
    }
    fn clear(&mut self) -> bool {
        let changed = !self.text.is_empty();
        self.text.clear();
        self.cur = 0;
        changed
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Find,
    Replace,
    Results,
}

#[derive(Clone, Copy)]
enum Row {
    File(usize),
    Line(usize, usize),
    More(usize),
}

enum Modal {
    Confirm { files: usize, matches: usize, excluded: usize },
    Working(&'static str),
    Report(ApplyReport),
    Undone { restored: usize, failed: Vec<(String, String)> },
    Help,
}

enum Msg {
    Search(u64, Option<SearchResult>),
    Applied(ApplyReport),
    Undone(usize, Vec<(String, String)>),
}

pub struct App {
    root: PathBuf,
    root_disp: String,
    find: Input,
    replace: Input,
    focus: Focus,
    q: Query,
    re: Option<Regex>,
    result: Option<SearchResult>,
    error: Option<String>,
    searching: bool,
    gen: u64,
    dirty_at: Option<Instant>,
    cancel: Arc<AtomicBool>,
    rows: Vec<Row>,
    sel: usize,
    scroll: usize,
    list_h: usize,
    excluded: HashSet<PathBuf>,
    modal: Option<Modal>,
    undo: Option<Vec<(PathBuf, Vec<u8>)>>,
    tick: usize,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    quit: bool,
}

pub fn display_path(p: &Path) -> String {
    let s = p.display().to_string();
    s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
}

impl App {
    pub fn new(root: PathBuf) -> App {
        let (tx, rx) = channel();
        App {
            root_disp: display_path(&root),
            root,
            find: Input::default(),
            replace: Input::default(),
            focus: Focus::Find,
            q: Query::default(),
            re: None,
            result: None,
            error: None,
            searching: false,
            gen: 0,
            dirty_at: None,
            cancel: Arc::new(AtomicBool::new(false)),
            rows: Vec::new(),
            sel: 0,
            scroll: 0,
            list_h: 10,
            excluded: HashSet::new(),
            modal: None,
            undo: None,
            tick: 0,
            tx,
            rx,
            quit: false,
        }
    }

    pub fn run(mut self, term: &mut DefaultTerminal) -> std::io::Result<()> {
        while !self.quit {
            term.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(40))? {
                match event::read()? {
                    Event::Key(k) if k.kind != KeyEventKind::Release => self.key(k),
                    Event::Paste(s) => self.paste(&s),
                    _ => {}
                }
            }
            while let Ok(m) = self.rx.try_recv() {
                self.message(m);
            }
            if self.dirty_at.is_some_and(|t| t.elapsed() >= DEBOUNCE) {
                self.start_search();
            }
            self.tick = self.tick.wrapping_add(1);
        }
        self.cancel.store(true, Relaxed);
        Ok(())
    }

    // ───────────────────────────── state ─────────────────────────────

    fn changed(&mut self) {
        self.q.find = self.find.text.clone();
        self.q.replace = self.replace.text.clone();
        self.dirty_at = Some(Instant::now());
    }

    fn start_search(&mut self) {
        self.dirty_at = None;
        self.cancel.store(true, Relaxed);
        self.gen += 1;
        self.error = None;
        if self.q.find.is_empty() {
            self.searching = false;
            self.result = None;
            self.re = None;
            self.rebuild_rows();
            return;
        }
        let re = match engine::build_regex(&self.q) {
            Ok(r) => r,
            Err(e) => {
                self.searching = false;
                self.error = Some(e);
                self.re = None;
                return;
            }
        };
        self.re = Some(re.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = cancel.clone();
        self.searching = true;
        let (gen, root, q, tx) = (self.gen, self.root.clone(), self.q.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let r = engine::search(&root, &q, &re, &cancel);
            let _ = tx.send(Msg::Search(gen, r));
        });
    }

    fn message(&mut self, m: Msg) {
        match m {
            Msg::Search(gen, r) if gen == self.gen => {
                self.searching = false;
                if let Some(r) = r {
                    let keep = |p: &PathBuf| r.hits.iter().any(|h| &h.path == p);
                    self.excluded.retain(keep);
                    self.result = Some(r);
                    self.rebuild_rows();
                }
            }
            Msg::Search(..) => {}
            Msg::Applied(mut r) => {
                self.undo = r.undo.take();
                self.modal = Some(Modal::Report(r));
                self.start_search();
            }
            Msg::Undone(restored, failed) => {
                self.modal = Some(Modal::Undone { restored, failed });
                self.start_search();
            }
        }
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        if let Some(r) = &self.result {
            for (i, h) in r.hits.iter().enumerate() {
                self.rows.push(Row::File(i));
                for j in 0..h.lines.len() {
                    self.rows.push(Row::Line(i, j));
                }
                if h.more {
                    self.rows.push(Row::More(i));
                }
            }
        }
        self.sel = self.sel.min(self.rows.len().saturating_sub(1));
        self.scroll = self.scroll.min(self.sel);
    }

    fn included(&self) -> (Vec<(PathBuf, String)>, usize, usize) {
        let mut files = Vec::new();
        let mut matches = 0;
        let mut excluded = 0;
        if let Some(r) = &self.result {
            for h in &r.hits {
                if self.excluded.contains(&h.path) {
                    excluded += 1;
                } else {
                    matches += h.count;
                    files.push((h.path.clone(), h.rel.clone()));
                }
            }
        }
        (files, matches, excluded)
    }

    fn ask_apply(&mut self) {
        if self.searching || self.dirty_at.is_some() || self.re.is_none() {
            return;
        }
        let (files, matches, excluded) = self.included();
        if matches > 0 {
            self.modal = Some(Modal::Confirm { files: files.len(), matches, excluded });
        }
    }

    fn apply(&mut self) {
        let Some(re) = self.re.clone() else { return };
        let (files, _, _) = self.included();
        let (q, tx) = (self.q.clone(), self.tx.clone());
        self.modal = Some(Modal::Working("Replacing"));
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Applied(engine::apply(&files, &q, &re)));
        });
    }

    fn do_undo(&mut self) {
        let Some(files) = self.undo.take() else { return };
        let (root, tx) = (self.root.clone(), self.tx.clone());
        self.modal = Some(Modal::Working("Undoing"));
        std::thread::spawn(move || {
            let (n, failed) = engine::undo(&files, &root);
            let _ = tx.send(Msg::Undone(n, failed));
        });
    }

    fn row_file(&self, i: usize) -> Option<usize> {
        self.rows.get(i).map(|r| match *r {
            Row::File(f) | Row::Line(f, _) | Row::More(f) => f,
        })
    }

    fn toggle_selected(&mut self) {
        let (Some(f), Some(r)) = (self.row_file(self.sel), &self.result) else { return };
        let p = r.hits[f].path.clone();
        if !self.excluded.remove(&p) {
            self.excluded.insert(p);
        }
    }

    fn toggle_all(&mut self) {
        let Some(r) = &self.result else { return };
        if self.excluded.is_empty() {
            self.excluded = r.hits.iter().map(|h| h.path.clone()).collect();
        } else {
            self.excluded.clear();
        }
    }

    fn move_sel(&mut self, d: isize) {
        if self.rows.is_empty() {
            return;
        }
        let n = self.rows.len() as isize;
        self.sel = (self.sel as isize + d).clamp(0, n - 1) as usize;
    }

    fn jump_file(&mut self, forward: bool) {
        let cur = self.row_file(self.sel);
        let idx: Box<dyn Iterator<Item = usize>> =
            if forward { Box::new(self.sel + 1..self.rows.len()) } else { Box::new((0..self.sel).rev()) };
        for i in idx {
            if let Row::File(f) = self.rows[i] {
                if forward || Some(f) != cur || i < self.sel {
                    self.sel = i;
                    return;
                }
            }
        }
    }

    // ───────────────────────────── input ─────────────────────────────

    fn paste(&mut self, s: &str) {
        let s = s.lines().next().unwrap_or("");
        let input = match self.focus {
            Focus::Replace => &mut self.replace,
            _ => {
                self.focus = Focus::Find;
                &mut self.find
            }
        };
        for c in s.chars() {
            input.insert(c);
        }
        self.changed();
    }

    fn key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        if ctrl && !alt && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('q')) {
            self.quit = true;
            return;
        }

        if let Some(m) = &self.modal {
            match m {
                Modal::Working(_) => {}
                Modal::Confirm { .. } => match k.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => self.apply(),
                    _ => self.modal = None,
                },
                Modal::Report(_) => match k.code {
                    KeyCode::Char('u') | KeyCode::Char('U') if self.undo.is_some() => self.do_undo(),
                    KeyCode::Char('z') if ctrl && self.undo.is_some() => self.do_undo(),
                    _ => self.modal = None,
                },
                Modal::Undone { .. } | Modal::Help => self.modal = None,
            }
            return;
        }

        // Option toggles: Alt+letter (AltGr = Ctrl+Alt types characters, so it is not a toggle) or F1-F5.
        let opt = match (k.code, alt && !ctrl) {
            (KeyCode::Char('c' | 'C'), true) | (KeyCode::F(2), _) => Some(0),
            (KeyCode::Char('w' | 'W'), true) | (KeyCode::F(3), _) => Some(1),
            (KeyCode::Char('r' | 'R'), true) | (KeyCode::F(4), _) => Some(2),
            (KeyCode::Char('h' | 'H'), true) | (KeyCode::F(5), _) => Some(3),
            _ => None,
        };
        if let Some(o) = opt {
            match o {
                0 => self.q.case = !self.q.case,
                1 => self.q.word = !self.q.word,
                2 => self.q.regex = !self.q.regex,
                _ => self.q.hidden = !self.q.hidden,
            }
            self.changed();
            return;
        }

        match k.code {
            KeyCode::Esc => {
                self.quit = true;
                return;
            }
            KeyCode::F(1) | KeyCode::Char('?') if self.focus == Focus::Results => {
                self.modal = Some(Modal::Help);
                return;
            }
            KeyCode::F(1) => {
                self.modal = Some(Modal::Help);
                return;
            }
            KeyCode::Char('z') if ctrl => {
                self.do_undo();
                return;
            }
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Find => Focus::Replace,
                    Focus::Replace if !self.rows.is_empty() => Focus::Results,
                    _ => Focus::Find,
                };
                return;
            }
            KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Find if !self.rows.is_empty() => Focus::Results,
                    Focus::Find | Focus::Results => Focus::Replace,
                    Focus::Replace => Focus::Find,
                };
                return;
            }
            KeyCode::PageDown => {
                self.move_sel(self.list_h.max(2) as isize / 2);
                return;
            }
            KeyCode::PageUp => {
                self.move_sel(-(self.list_h.max(2) as isize / 2));
                return;
            }
            _ => {}
        }

        if self.focus == Focus::Results {
            match k.code {
                KeyCode::Up if self.sel == 0 => self.focus = Focus::Replace,
                KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
                KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
                KeyCode::Right | KeyCode::Char('n') => self.jump_file(true),
                KeyCode::Left | KeyCode::Char('p') => self.jump_file(false),
                KeyCode::Home => self.sel = 0,
                KeyCode::End => self.sel = self.rows.len().saturating_sub(1),
                KeyCode::Char(' ') | KeyCode::Char('x') => self.toggle_selected(),
                KeyCode::Char('a') => self.toggle_all(),
                KeyCode::Enter => self.ask_apply(),
                KeyCode::Char(c) if !ctrl && !alt => {
                    // Typing in the results jumps back to the find field.
                    self.focus = Focus::Find;
                    self.find.cur = self.find.len();
                    self.find.insert(c);
                    self.changed();
                }
                _ => {}
            }
            return;
        }

        match k.code {
            KeyCode::Up => self.focus = Focus::Find,
            KeyCode::Down if self.focus == Focus::Find => self.focus = Focus::Replace,
            KeyCode::Down if !self.rows.is_empty() => self.focus = Focus::Results,
            KeyCode::Enter if self.focus == Focus::Find => self.focus = Focus::Replace,
            KeyCode::Enter => self.ask_apply(),
            _ => {
                let input = if self.focus == Focus::Find { &mut self.find } else { &mut self.replace };
                let changed = match k.code {
                    KeyCode::Char('u') if ctrl => input.clear(),
                    KeyCode::Char('w') | KeyCode::Char('h') | KeyCode::Backspace if ctrl && !alt => input.delete_word(),
                    KeyCode::Char(c) if !ctrl || alt => {
                        input.insert(c);
                        true
                    }
                    KeyCode::Backspace => input.backspace(),
                    KeyCode::Delete => input.delete(),
                    KeyCode::Left => {
                        input.cur = input.cur.saturating_sub(1);
                        false
                    }
                    KeyCode::Right => {
                        input.cur = (input.cur + 1).min(input.len());
                        false
                    }
                    KeyCode::Home => {
                        input.cur = 0;
                        false
                    }
                    KeyCode::End => {
                        input.cur = input.len();
                        false
                    }
                    _ => false,
                };
                if changed {
                    self.changed();
                }
            }
        }
    }

    // ───────────────────────────── drawing ─────────────────────────────

    pub fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        let full = area.height >= 30 && area.width >= 60;
        let header_h = if full { banner::HEIGHT as u16 + 2 } else { 2 };
        let [header, tips, _, r1, find, r2, rep, r3, status, _, list, footer] = Layout::vertical([
            Constraint::Length(header_h),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .areas(area);

        self.draw_header(f, header, full);
        // Option chips sit at the right end of the Tips line; the tips give way when space runs out.
        let chips = self.option_chips();
        let cw: u16 = chips.iter().map(|s| s.width() as u16).sum();
        let tips_line = Line::from(vec![
            Span::styled("  Tips: ", Style::new().fg(MUTED)),
            key_hint("Tab"),
            Span::styled(" switch field · ", Style::new().fg(FAINT)),
            key_hint("Enter"),
            Span::styled(" apply · ", Style::new().fg(FAINT)),
            key_hint("F1"),
            Span::styled(" all keys", Style::new().fg(FAINT)),
        ]);
        if cw + 2 <= tips.width {
            let room = tips.width - cw - 1;
            if tips_line.width() as u16 + 2 <= room {
                f.render_widget(Paragraph::new(tips_line), tips);
            }
            f.render_widget(Paragraph::new(Line::from(chips)), Rect { x: tips.x + room, width: cw, ..tips });
        } else {
            f.render_widget(Paragraph::new(Line::from(chips)), tips);
        }
        for r in [r1, r2, r3] {
            f.render_widget(Paragraph::new("─".repeat(r.width as usize)).fg(RULE), r);
        }
        self.draw_input(f, find, Focus::Find);
        self.draw_input(f, rep, Focus::Replace);
        self.draw_status(f, status);
        self.draw_list(f, Rect { x: list.x + 1, width: list.width.saturating_sub(2), ..list });
        self.draw_footer(f, footer);
        self.draw_modal(f, area);
    }

    fn draw_header(&self, f: &mut Frame, area: Rect, full: bool) {
        let version = env!("CARGO_PKG_VERSION");
        if !full {
            let mut spans = vec![Span::raw("  ")];
            for (i, c) in "GALAXY".chars().enumerate() {
                spans.push(Span::styled(format!("{c} "), Style::new().fg(banner::gradient(i as f32 / 5.0)).bold()));
            }
            spans.push(Span::styled(format!(" v{version}  "), Style::new().fg(MUTED)));
            spans.push(Span::styled(format!("~ {}", self.root_disp), Style::new().fg(MUTED)));
            f.render_widget(Paragraph::new(Line::from(spans)), Rect { y: area.y + 1, height: 1, ..area });
            return;
        }
        let logo = Rect { x: area.x + 2, y: area.y + 1, width: (banner::WIDTH as u16).min(area.width.saturating_sub(2)), height: banner::HEIGHT as u16 };
        f.render_widget(Paragraph::new(banner::lines()), logo);

        let bx = logo.x + logo.width + 3;
        let room = area.width.saturating_sub(bx + 1);
        if room < 26 {
            return;
        }
        let path_w = self.root_disp.chars().count() as u16 + 6;
        let w = room.min(72).min(path_w.max(DESC.len() as u16 + 4));
        let info = Rect { x: bx, y: area.y + 1, width: w, height: 6 };
        let inner_w = w.saturating_sub(4) as usize;
        let lines = vec![
            Line::from(vec![
                Span::styled(">_ ", Style::new().fg(AQUA).bold()),
                Span::styled("Galaxy", Style::new().fg(AQUA).bold()),
                Span::styled(format!(" (v{version})"), Style::new().fg(MUTED)),
            ]),
            Line::from(""),
            Line::from(Span::styled(DESC, Style::new().fg(MUTED))),
            Line::from(Span::styled(format!("~ {}", ellipsize_left(&self.root_disp, inner_w.saturating_sub(2))), Style::new().fg(TEXT))),
        ];
        f.render_widget(
            Paragraph::new(lines).block(
                Block::new().borders(Borders::ALL).border_type(BorderType::Plain).border_style(Style::new().fg(BOX)).padding(ratatui::widgets::Padding::horizontal(1)),
            ),
            info,
        );
    }

    fn draw_input(&self, f: &mut Frame, area: Rect, which: Focus) {
        let focused = self.focus == which;
        let (label, input, placeholder) = match which {
            Focus::Find => ("find", &self.find, "Type the text to find"),
            _ => ("with", &self.replace, "Type the replacement (leave empty to delete matches)"),
        };
        let prompt_style = if focused { Style::new().fg(AQUA).bold() } else { Style::new().fg(FAINT) };
        let mut spans = vec![
            Span::styled(if focused { "> " } else { "  " }, prompt_style),
            Span::styled(format!("{label} "), if focused { Style::new().fg(CYAN) } else { Style::new().fg(MUTED) }),
        ];
        let prefix = 7u16;
        let avail = area.width.saturating_sub(prefix + 1) as usize;
        // Keep the cursor in view on long input.
        let start = input.cur.saturating_sub(avail.saturating_sub(1));
        if input.text.is_empty() {
            spans.push(Span::styled(placeholder, Style::new().fg(FAINT)));
        } else {
            let shown: String = input.text.chars().skip(start).take(avail).collect();
            spans.push(Span::styled(shown, Style::new().fg(TEXT)));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        if focused && self.modal.is_none() {
            f.set_cursor_position(Position::new(area.x + prefix + (input.cur - start) as u16, area.y));
        }
    }

    fn draw_status(&self, f: &mut Frame, area: Rect) {
        let mut left = vec![Span::raw("  ")];
        if let Some(e) = &self.error {
            left.push(Span::styled("✗ ", Style::new().fg(ERR).bold()));
            left.push(Span::styled(e.clone(), Style::new().fg(ERR)));
        } else if self.searching {
            left.push(Span::styled(format!("{} ", SPINNER[self.tick / 2 % SPINNER.len()]), Style::new().fg(AQUA)));
            left.push(Span::styled("Searching…", Style::new().fg(MUTED)));
        } else if let Some(r) = &self.result {
            let (files, matches, excluded) = self.included();
            left.push(Span::styled("→ ", Style::new().fg(INDIGO).bold()));
            if r.matches == 0 {
                left.push(Span::styled("No matches", Style::new().fg(TEXT).bold()));
            } else {
                left.push(Span::styled(format!("{} ", group(matches)), Style::new().fg(AQUA).bold()));
                left.push(Span::styled(plural(matches, "match", "matches"), Style::new().fg(TEXT)));
                left.push(Span::styled(" in ", Style::new().fg(MUTED)));
                left.push(Span::styled(format!("{} ", group(files.len())), Style::new().fg(AQUA).bold()));
                left.push(Span::styled(plural(files.len(), "file", "files"), Style::new().fg(TEXT)));
                if excluded > 0 {
                    left.push(Span::styled(format!(" ({excluded} excluded)"), Style::new().fg(OLD_FG)));
                }
            }
            let s = &r.stats;
            let mut tail = format!(
                "  ·  {} files, {} searched in {}",
                group(s.files as usize),
                human_bytes(s.bytes),
                human_time(s.elapsed)
            );
            if s.binary > 0 {
                tail.push_str(&format!(", {} binary skipped", group(s.binary as usize)));
            }
            if s.errors > 0 {
                tail.push_str(&format!(", {} unreadable", group(s.errors as usize)));
            }
            left.push(Span::styled(tail, Style::new().fg(FAINT)));
        } else {
            left.push(Span::styled("→ ", Style::new().fg(INDIGO).bold()));
            left.push(Span::styled("Ready", Style::new().fg(TEXT).bold()));
            left.push(Span::styled(" · searching this folder and everything inside it", Style::new().fg(FAINT)));
        }

        f.render_widget(Paragraph::new(Line::from(left)), area);
    }

    fn option_chips(&self) -> Vec<Span<'static>> {
        let chip = |on: bool, key: &str, label: &str| -> [Span<'static>; 2] {
            let style = if on { Style::new().fg(Color::Rgb(0x04, 0x14, 0x1c)).bg(CYAN).bold() } else { Style::new().fg(MUTED) };
            [Span::styled(format!(" {label} "), style), Span::styled(format!("{key} "), Style::new().fg(FAINT))]
        };
        let mut v = Vec::new();
        v.extend(chip(self.q.case, "F2", "Aa Case"));
        v.extend(chip(self.q.word, "F3", "ab Word"));
        v.extend(chip(self.q.regex, "F4", ".* Regex"));
        v.extend(chip(self.q.hidden, "F5", "◌ Hidden"));
        v
    }

    fn row_height(&self, r: Row) -> usize {
        match r {
            Row::Line(..) => 2,
            _ => 1,
        }
    }

    fn draw_list(&mut self, f: &mut Frame, area: Rect) {
        self.list_h = area.height as usize;
        let Some(res) = &self.result else {
            let msg = if self.error.is_some() || self.searching {
                vec![]
            } else {
                vec![
                    Line::from(""),
                    Line::from(Span::styled("✦", Style::new().fg(AQUA))),
                    Line::from(Span::styled("Start typing to search", Style::new().fg(TEXT))),
                    Line::from(Span::styled(".gitignore'd, hidden and binary files are skipped (F5 includes hidden & ignored)", Style::new().fg(FAINT))),
                ]
            };
            f.render_widget(Paragraph::new(msg).alignment(Alignment::Center).wrap(Wrap { trim: true }), area);
            return;
        };
        if res.hits.is_empty() {
            return;
        }

        // Keep the selection in view.
        let h = area.height as usize;
        if self.sel < self.scroll {
            self.scroll = self.sel;
        }
        while self.scroll < self.sel && (self.scroll..=self.sel).map(|i| self.row_height(self.rows[i])).sum::<usize>() > h {
            self.scroll += 1;
        }

        let focus = self.focus == Focus::Results;
        let width = area.width as usize;
        let mut lines: Vec<Line> = Vec::with_capacity(h);
        let mut i = self.scroll;
        while lines.len() < h && i < self.rows.len() {
            let row = self.rows[i];
            let selected = focus && i == self.sel;
            let bg = if selected { SEL_BG } else { Color::Reset };
            match row {
                Row::File(fi) => {
                    let hit = &res.hits[fi];
                    let off = self.excluded.contains(&hit.path);
                    let mark = if off { Span::styled("○ ", Style::new().fg(FAINT)) } else { Span::styled("◉ ", Style::new().fg(AQUA)) };
                    let name_style = if off { Style::new().fg(FAINT).add_modifier(Modifier::CROSSED_OUT) } else { Style::new().fg(TEXT).bold() };
                    let (dir, name) = match hit.rel.rfind(['\\', '/']) {
                        Some(p) => (hit.rel[..=p].to_string(), hit.rel[p + 1..].to_string()),
                        None => (String::new(), hit.rel.clone()),
                    };
                    let mut spans = vec![
                        Span::styled(if selected { "▌" } else { " " }, Style::new().fg(AQUA)),
                        mark,
                        Span::styled(dir, if off { Style::new().fg(FAINT) } else { Style::new().fg(MUTED) }),
                        Span::styled(name, name_style),
                        Span::styled(format!("  {}", hit.count), Style::new().fg(if off { FAINT } else { BLUE }).bold()),
                    ];
                    if off {
                        spans.push(Span::styled("  excluded", Style::new().fg(FAINT).italic()));
                    }
                    lines.push(pad(Line::from(spans), width, bg));
                }
                Row::Line(fi, li) => {
                    let hit = &res.hits[fi];
                    let off = self.excluded.contains(&hit.path);
                    let lh = &hit.lines[li];
                    let num = format!("{:>7} ", lh.line_no);
                    let gutter = Style::new().fg(FAINT);
                    let mut a = vec![
                        Span::styled(if selected { "▌" } else { " " }, Style::new().fg(AQUA)),
                        Span::styled(num, gutter),
                        Span::styled("- ", Style::new().fg(if off { FAINT } else { OLD_FG })),
                    ];
                    let mut b = vec![Span::raw(" "), Span::styled("        ", gutter), Span::styled("+ ", Style::new().fg(if off { FAINT } else { OK }))];
                    for (t, k) in &lh.old {
                        a.push(seg_span(t, *k, off));
                    }
                    for (t, k) in &lh.new {
                        b.push(seg_span(t, *k, off));
                    }
                    lines.push(pad(Line::from(a), width, bg));
                    if lines.len() < h {
                        lines.push(pad(Line::from(b), width, bg));
                    }
                }
                Row::More(fi) => {
                    let hit = &res.hits[fi];
                    let shown: usize = hit.lines.len();
                    lines.push(pad(
                        Line::from(vec![
                            Span::styled(if selected { "▌" } else { " " }, Style::new().fg(AQUA)),
                            Span::styled(format!("        … more matching lines after these {shown} (all {} matches are replaced)", hit.count), Style::new().fg(FAINT).italic()),
                        ]),
                        width,
                        bg,
                    ));
                }
            }
            i += 1;
        }
        f.render_widget(Paragraph::new(lines), area);
    }

    fn draw_footer(&self, f: &mut Frame, area: Rect) {
        let sep = || Span::styled("  ·  ", Style::new().fg(FAINT));
        let mut spans = vec![Span::raw("  "), key_hint("Enter"), Span::styled(" apply", Style::new().fg(MUTED))];
        if self.focus == Focus::Results {
            spans.extend([sep(), key_hint("Space"), Span::styled(" include/exclude file", Style::new().fg(MUTED))]);
            spans.extend([sep(), key_hint("A"), Span::styled(" all", Style::new().fg(MUTED))]);
            spans.extend([sep(), key_hint("←→"), Span::styled(" files", Style::new().fg(MUTED))]);
        } else {
            spans.extend([sep(), key_hint("Tab"), Span::styled(" next field", Style::new().fg(MUTED))]);
        }
        spans.extend([sep(), key_hint("↑↓"), Span::styled(" move", Style::new().fg(MUTED))]);
        if self.undo.is_some() {
            spans.extend([sep(), key_hint("Ctrl+Z"), Span::styled(" undo", Style::new().fg(MUTED))]);
        }
        spans.extend([sep(), key_hint("Esc"), Span::styled(" quit", Style::new().fg(MUTED))]);
        f.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_modal(&self, f: &mut Frame, area: Rect) {
        let Some(m) = &self.modal else { return };
        let (title, color, body): (&str, Color, Vec<Line>) = match m {
            Modal::Confirm { files, matches, excluded } => {
                let verb = if self.q.replace.is_empty() { "Delete" } else { "Replace" };
                let mut body = vec![
                    Line::from(vec![
                        Span::styled(format!("{verb} "), Style::new().fg(TEXT)),
                        Span::styled(group(*matches), Style::new().fg(AQUA).bold()),
                        Span::styled(format!(" {} in ", plural(*matches, "occurrence", "occurrences")), Style::new().fg(TEXT)),
                        Span::styled(group(*files), Style::new().fg(AQUA).bold()),
                        Span::styled(format!(" {}?", plural(*files, "file", "files")), Style::new().fg(TEXT)),
                    ]),
                    Line::from(""),
                    Line::from(vec![
                        Span::styled(ellipsize_left(&self.q.find, 28), Style::new().fg(OLD_FG).bg(OLD_BG)),
                        Span::styled("  →  ", Style::new().fg(MUTED)),
                        if self.q.replace.is_empty() {
                            Span::styled("(nothing)", Style::new().fg(FAINT).italic())
                        } else {
                            Span::styled(ellipsize_left(&self.q.replace, 28), Style::new().fg(NEW_FG).bg(NEW_BG))
                        },
                    ]),
                ];
                if *excluded > 0 {
                    body.push(Line::from(Span::styled(format!("{excluded} excluded {} left untouched", plural(*excluded, "file", "files")), Style::new().fg(MUTED))));
                }
                body.push(Line::from(""));
                body.push(Line::from(vec![key_hint("Y"), Span::styled(" / ", Style::new().fg(FAINT)), key_hint("Enter"), Span::styled(" replace     ", Style::new().fg(MUTED)), key_hint("N"), Span::styled(" / ", Style::new().fg(FAINT)), key_hint("Esc"), Span::styled(" cancel", Style::new().fg(MUTED))]));
                (" Apply ", AQUA, body)
            }
            Modal::Working(what) => (
                " Working ",
                AQUA,
                vec![Line::from(vec![
                    Span::styled(format!("{} ", SPINNER[self.tick / 2 % SPINNER.len()]), Style::new().fg(AQUA)),
                    Span::styled(format!("{what}…"), Style::new().fg(TEXT)),
                ])],
            ),
            Modal::Report(r) => {
                let mut body = vec![Line::from(vec![
                    Span::styled("✓ ", Style::new().fg(OK).bold()),
                    Span::styled("Replaced ", Style::new().fg(TEXT)),
                    Span::styled(group(r.replacements), Style::new().fg(AQUA).bold()),
                    Span::styled(format!(" {} in ", plural(r.replacements, "occurrence", "occurrences")), Style::new().fg(TEXT)),
                    Span::styled(group(r.files_changed), Style::new().fg(AQUA).bold()),
                    Span::styled(format!(" {}", plural(r.files_changed, "file", "files")), Style::new().fg(TEXT)),
                ])];
                body.push(Line::from(Span::styled(format!("  done in {}", human_time(r.elapsed)), Style::new().fg(MUTED))));
                failures(&mut body, &r.failed);
                body.push(Line::from(""));
                if self.undo.is_some() {
                    body.push(Line::from(vec![key_hint("U"), Span::styled(" undo     ", Style::new().fg(MUTED)), key_hint("any key"), Span::styled(" continue", Style::new().fg(MUTED))]));
                } else {
                    if r.files_changed > 0 {
                        body.push(Line::from(Span::styled("Too much data to keep an undo copy.", Style::new().fg(FAINT))));
                    }
                    body.push(Line::from(vec![key_hint("any key"), Span::styled(" continue", Style::new().fg(MUTED))]));
                }
                (" Done ", if r.failed.is_empty() { OK } else { OLD_FG }, body)
            }
            Modal::Undone { restored, failed } => {
                let mut body = vec![Line::from(vec![
                    Span::styled("↶ ", Style::new().fg(OK).bold()),
                    Span::styled("Restored ", Style::new().fg(TEXT)),
                    Span::styled(group(*restored), Style::new().fg(AQUA).bold()),
                    Span::styled(format!(" {}", plural(*restored, "file", "files")), Style::new().fg(TEXT)),
                ])];
                failures(&mut body, failed);
                body.push(Line::from(""));
                body.push(Line::from(vec![key_hint("any key"), Span::styled(" continue", Style::new().fg(MUTED))]));
                (" Undo ", OK, body)
            }
            Modal::Help => {
                let row = |k: &'static str, d: &'static str| Line::from(vec![Span::styled(format!("{k:<14}"), Style::new().fg(CYAN).bold()), Span::styled(d, Style::new().fg(TEXT))]);
                (
                    " Keys ",
                    AQUA,
                    vec![
                        row("Tab / ↑↓", "move between Find, Replace and results"),
                        row("Enter", "Find → Replace; in Replace or results: apply"),
                        row("F2  Alt+C", "match case"),
                        row("F3  Alt+W", "whole word"),
                        row("F4  Alt+R", "regex ($1, ${name} in replacement)"),
                        row("F5  Alt+H", "include hidden & .gitignore'd files"),
                        row("Space / X", "include or exclude the selected file"),
                        row("A", "include or exclude all files"),
                        row("← →  N P", "previous / next file"),
                        row("PgUp PgDn", "scroll results"),
                        row("Ctrl+U", "clear field"),
                        row("Ctrl+W", "delete word"),
                        row("Ctrl+Z", "undo the last replace"),
                        row("Esc", "quit"),
                    ],
                )
            }
        };
        let w = body.iter().map(|l| l.width() as u16).max().unwrap_or(20).max(30) + 6;
        let w = w.min(area.width.saturating_sub(2));
        let h = (body.len() as u16 + 4).min(area.height);
        let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h };
        f.render_widget(Clear, r);
        f.render_widget(
            Paragraph::new(body).block(
                Block::new()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::new().fg(color))
                    .title(Span::styled(title, Style::new().fg(color).bold()))
                    .padding(ratatui::widgets::Padding::new(2, 2, 1, 1)),
            ),
            r,
        );
    }
}

fn failures(body: &mut Vec<Line<'static>>, failed: &[(String, String)]) {
    if failed.is_empty() {
        return;
    }
    body.push(Line::from(""));
    body.push(Line::from(Span::styled(format!("✗ {} {} failed:", failed.len(), plural(failed.len(), "file", "files")), Style::new().fg(ERR).bold())));
    for (p, e) in failed.iter().take(6) {
        body.push(Line::from(vec![Span::styled(format!("  {} ", ellipsize_left(p, 40)), Style::new().fg(TEXT)), Span::styled(e.clone(), Style::new().fg(MUTED))]));
    }
    if failed.len() > 6 {
        body.push(Line::from(Span::styled(format!("  … and {} more", failed.len() - 6), Style::new().fg(MUTED))));
    }
}

fn seg_span(t: &str, k: Kind, off: bool) -> Span<'static> {
    let style = match (k, off) {
        (Kind::Plain, false) => Style::new().fg(MUTED),
        (Kind::Old, false) => Style::new().fg(OLD_FG).bg(OLD_BG).add_modifier(Modifier::CROSSED_OUT),
        (Kind::New, false) => Style::new().fg(NEW_FG).bg(NEW_BG).bold(),
        (_, true) => Style::new().fg(FAINT),
    };
    if k == Kind::New && t.is_empty() {
        return Span::styled("∅", Style::new().fg(FAINT));
    }
    Span::styled(t.to_string(), style)
}

fn pad(mut l: Line<'static>, width: usize, bg: Color) -> Line<'static> {
    if bg != Color::Reset {
        let w = l.width();
        if w < width {
            l.spans.push(Span::raw(" ".repeat(width - w)));
        }
        l = l.patch_style(Style::new().bg(bg));
    }
    l
}

fn key_hint(k: &str) -> Span<'static> {
    Span::styled(k.to_string(), Style::new().fg(CYAN).bold())
}

fn plural(n: usize, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 {
        one
    } else {
        many
    }
}

pub fn group(n: usize) -> String {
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

pub fn human_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn human_time(d: Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 1.0 {
        format!("{:.0} µs", ms * 1000.0)
    } else if ms < 1000.0 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.2} s", ms / 1000.0)
    }
}

fn ellipsize_left(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max < 2 {
        return s.to_string();
    }
    format!("…{}", s.chars().skip(n - max + 1).collect::<String>())
}

/// Render one frame as plain text, with the search for `find` already finished.
pub fn snapshot(root: PathBuf, w: u16, h: u16, find: &str, replace: &str) -> String {
    use ratatui::backend::TestBackend;
    let mut app = App::new(root);
    for c in find.chars() {
        app.find.insert(c);
    }
    for c in replace.chars() {
        app.replace.insert(c);
    }
    if !replace.is_empty() {
        app.focus = Focus::Replace;
    }
    app.changed();
    app.start_search();
    if app.searching {
        if let Ok(m) = app.rx.recv() {
            app.message(m);
        }
    }
    let mut t = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| app.draw(f)).unwrap();
    let buf = t.backend().buffer();
    let mut out = String::new();
    for y in 0..h {
        let mut skip = 0;
        for x in 0..w {
            let s = buf[(x, y)].symbol();
            if skip > 0 {
                skip -= 1;
                continue;
            }
            skip = unicode_width(s).saturating_sub(1);
            out.push_str(s);
        }
        out.push('\n');
    }
    out
}

fn unicode_width(s: &str) -> usize {
    Span::raw(s).width()
}
