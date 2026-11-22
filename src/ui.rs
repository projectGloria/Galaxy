//! The terminal UI: find and replace fields, live results as you type, include/exclude files, apply, undo.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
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
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const INPUT_PREFIX: u16 = 7;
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
    /// Returns `(start_char_index, visible_text, cursor_cell_offset)` for a viewport of `avail` cells.
    fn visible_slice(&self, avail: usize) -> (usize, String, u16) {
        if avail == 0 {
            return (self.cur, String::new(), 0);
        }
        let chars: Vec<(char, usize)> = self.text.chars().map(|c| (c, char_width(c))).collect();
        let mut start = 0usize;
        let mut cur_w: usize = chars[..self.cur.min(chars.len())].iter().map(|(_, w)| *w).sum();
        while start < self.cur && cur_w >= avail {
            cur_w = cur_w.saturating_sub(chars[start].1);
            start += 1;
        }
        let mut shown = String::new();
        let mut used = 0usize;
        for &(c, w) in &chars[start..] {
            if used + w > avail {
                break;
            }
            shown.push(c);
            used += w;
        }
        (start, shown, cur_w as u16)
    }
    /// Maps a visual cell column (relative to the start of the text) to a character index.
    fn char_index_at_col(&self, start: usize, target_col: usize) -> usize {
        let mut w = 0usize;
        for (i, c) in self.text.chars().skip(start).enumerate() {
            let cw = char_width(c).max(1);
            if target_col < w + cw {
                return start + i;
            }
            w += cw;
        }
        self.len()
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum FooterAction {
    Apply,
    ToggleSelected,
    ToggleAll,
    Undo,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModalAction {
    ConfirmApply,
    Undo,
    Dismiss,
}

#[derive(Default)]
struct HitMap {
    find: Rect,
    find_scroll: usize,
    replace: Rect,
    replace_scroll: usize,
    chips: [Rect; 4],
    help_tip: Option<Rect>,
    list: Rect,
    rows: Vec<(u16, u16, usize)>,
    footer: Vec<(Rect, FooterAction)>,
    modal: Option<Rect>,
    modal_actions: Vec<(Rect, ModalAction)>,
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
    started_at: Instant,
    hit: HitMap,
    last_click: Option<(Instant, usize)>,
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
            started_at: Instant::now(),
            hit: HitMap::default(),
            last_click: None,
            tx,
            rx,
            quit: false,
        }
    }

    pub fn run(mut self, term: &mut DefaultTerminal) -> std::io::Result<()> {
        while !self.quit {
            term.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(40))? {
                loop {
                    self.handle_event(event::read()?);
                    if self.quit || !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
            while let Ok(m) = self.rx.try_recv() {
                self.message(m);
            }
            if self.dirty_at.is_some_and(|t| t.elapsed() >= DEBOUNCE) {
                self.start_search();
            }
        }
        self.cancel.store(true, Relaxed);
        Ok(())
    }

    fn handle_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(k),
            Event::Paste(s) => self.paste(&s),
            Event::Mouse(m) => self.mouse(m),
            _ => {}
        }
    }

    fn spinner_frame(&self) -> &'static str {
        let idx = (self.started_at.elapsed().as_millis() / 80) as usize;
        SPINNER[idx % SPINNER.len()]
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
        if self.rows.is_empty() && self.focus == Focus::Results {
            self.focus = Focus::Find;
        }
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
        self.cancel.store(true, Relaxed);
        self.searching = false;
        self.dirty_at = None;
        let (files, _, _) = self.included();
        let (q, tx) = (self.q.clone(), self.tx.clone());
        self.modal = Some(Modal::Working("Replacing"));
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Applied(engine::apply(&files, &q, &re)));
        });
    }

    fn do_undo(&mut self) {
        let Some(files) = self.undo.take() else { return };
        self.cancel.store(true, Relaxed);
        self.searching = false;
        self.dirty_at = None;
        let (root, tx) = (self.root.clone(), self.tx.clone());
        self.modal = Some(Modal::Working("Undoing"));
        std::thread::spawn(move || {
            let (n, failed) = engine::undo(&files, &root);
            let _ = tx.send(Msg::Undone(n, failed));
        });
    }

    fn toggle_option(&mut self, idx: usize) {
        match idx {
            0 => self.q.case = !self.q.case,
            1 => self.q.word = !self.q.word,
            2 => self.q.regex = !self.q.regex,
            3 => self.q.hidden = !self.q.hidden,
            _ => return,
        }
        self.changed();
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

    fn scroll_list(&mut self, delta: isize) {
        if self.rows.is_empty() || self.list_h == 0 {
            return;
        }
        let n = self.rows.len();
        if delta > 0 {
            let mut max_scroll = n.saturating_sub(1);
            let mut used = 0usize;
            for i in (0..n).rev() {
                let rh = self.row_height(self.rows[i]);
                if used + rh > self.list_h {
                    break;
                }
                used += rh;
                max_scroll = i;
            }
            self.scroll = (self.scroll + delta as usize).min(max_scroll);
            if self.sel < self.scroll {
                self.sel = self.scroll;
            }
        } else if delta < 0 {
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs());
            let mut used = 0usize;
            let mut last_vis = self.scroll;
            for i in self.scroll..n {
                let rh = self.row_height(self.rows[i]);
                if used + rh > self.list_h && i > self.scroll {
                    break;
                }
                used += rh;
                last_vis = i;
            }
            if self.sel > last_vis {
                self.sel = last_vis;
            }
        }
    }

    fn jump_file(&mut self, forward: bool) {
        let idx: Box<dyn Iterator<Item = usize>> =
            if forward { Box::new(self.sel + 1..self.rows.len()) } else { Box::new((0..self.sel).rev()) };
        for i in idx {
            if matches!(self.rows[i], Row::File(_)) {
                self.sel = i;
                return;
            }
        }
    }

    // ───────────────────────────── input ─────────────────────────────

    fn paste(&mut self, s: &str) {
        if self.modal.is_some() {
            return;
        }
        let s = s.lines().next().unwrap_or("");
        if s.is_empty() {
            return;
        }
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

    fn mouse(&mut self, m: MouseEvent) {
        let pos = Position::new(m.column, m.row);
        if let Some(modal) = &self.modal {
            if matches!(modal, Modal::Working(_)) {
                return;
            }
            if !matches!(m.kind, MouseEventKind::Down(MouseButton::Left | MouseButton::Right | MouseButton::Middle)) {
                return;
            }
            for &(rect, action) in &self.hit.modal_actions {
                if rect.contains(pos) {
                    match action {
                        ModalAction::ConfirmApply => self.apply(),
                        ModalAction::Undo => self.do_undo(),
                        ModalAction::Dismiss => self.modal = None,
                    }
                    return;
                }
            }
            match modal {
                Modal::Confirm { .. } => {
                    if self.hit.modal.is_none_or(|r| !r.contains(pos)) {
                        self.modal = None;
                    }
                }
                Modal::Report(_) | Modal::Undone { .. } | Modal::Help => {
                    self.modal = None;
                }
                Modal::Working(_) => {}
            }
            return;
        }

        match m.kind {
            MouseEventKind::ScrollDown => self.scroll_list(3),
            MouseEventKind::ScrollUp => self.scroll_list(-3),
            MouseEventKind::Down(MouseButton::Left) => {
                if self.hit.find.contains(pos) {
                    self.focus = Focus::Find;
                    let col = m.column.saturating_sub(self.hit.find.x + INPUT_PREFIX) as usize;
                    self.find.cur = self.find.char_index_at_col(self.hit.find_scroll, col);
                    return;
                }
                if self.hit.replace.contains(pos) {
                    self.focus = Focus::Replace;
                    let col = m.column.saturating_sub(self.hit.replace.x + INPUT_PREFIX) as usize;
                    self.replace.cur = self.replace.char_index_at_col(self.hit.replace_scroll, col);
                    return;
                }
                for (i, rect) in self.hit.chips.iter().enumerate() {
                    if rect.contains(pos) {
                        self.toggle_option(i);
                        return;
                    }
                }
                if self.hit.help_tip.is_some_and(|r| r.contains(pos)) {
                    self.modal = Some(Modal::Help);
                    return;
                }
                if self.hit.list.contains(pos) {
                    if let Some(&(_, _, row_idx)) = self.hit.rows.iter().find(|&&(y0, y1, _)| m.row >= y0 && m.row < y1) {
                        let now = Instant::now();
                        let dbl = self.last_click.is_some_and(|(t, idx)| idx == row_idx && now.duration_since(t) <= DOUBLE_CLICK);
                        self.last_click = if dbl { None } else { Some((now, row_idx)) };
                        self.focus = Focus::Results;
                        self.sel = row_idx;
                        let on_marker = matches!(self.rows.get(row_idx), Some(Row::File(_)))
                            && m.column >= self.hit.list.x
                            && m.column < self.hit.list.x + 3;
                        if on_marker || (dbl && matches!(self.rows.get(row_idx), Some(Row::File(_)))) {
                            self.toggle_selected();
                        }
                        return;
                    }
                }
                for &(rect, action) in &self.hit.footer {
                    if rect.contains(pos) {
                        match action {
                            FooterAction::Apply => self.ask_apply(),
                            FooterAction::ToggleSelected => self.toggle_selected(),
                            FooterAction::ToggleAll => self.toggle_all(),
                            FooterAction::Undo => self.do_undo(),
                            FooterAction::Quit => self.quit = true,
                        }
                        return;
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Right) if self.hit.list.contains(pos) => {
                if let Some(&(_, _, row_idx)) = self.hit.rows.iter().find(|&&(y0, y1, _)| m.row >= y0 && m.row < y1) {
                    self.focus = Focus::Results;
                    self.sel = row_idx;
                    self.toggle_selected();
                }
            }
            _ => {}
        }
    }

    fn key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        if ctrl && !alt && matches!(k.code, KeyCode::Char('c' | 'C' | 'q' | 'Q')) {
            self.quit = true;
            return;
        }

        if let Some(m) = &self.modal {
            match m {
                Modal::Working(_) => {}
                Modal::Confirm { .. } => match k.code {
                    KeyCode::Char('y' | 'Y') | KeyCode::Enter => self.apply(),
                    _ => self.modal = None,
                },
                Modal::Report(_) => match k.code {
                    KeyCode::Char('u' | 'U') if self.undo.is_some() => self.do_undo(),
                    KeyCode::Char('z' | 'Z') if ctrl && self.undo.is_some() => self.do_undo(),
                    _ => self.modal = None,
                },
                Modal::Undone { .. } | Modal::Help => self.modal = None,
            }
            return;
        }

        // Option toggles: Alt+letter (AltGr = Ctrl+Alt types characters, so it is not a toggle) or F2-F5.
        let opt = match (k.code, alt && !ctrl) {
            (KeyCode::Char('c' | 'C'), true) | (KeyCode::F(2), _) => Some(0),
            (KeyCode::Char('w' | 'W'), true) | (KeyCode::F(3), _) => Some(1),
            (KeyCode::Char('r' | 'R'), true) | (KeyCode::F(4), _) => Some(2),
            (KeyCode::Char('h' | 'H'), true) | (KeyCode::F(5), _) => Some(3),
            _ => None,
        };
        if let Some(o) = opt {
            self.toggle_option(o);
            return;
        }

        match k.code {
            KeyCode::Esc => {
                self.quit = true;
                return;
            }
            KeyCode::F(1) => {
                self.modal = Some(Modal::Help);
                return;
            }
            KeyCode::Char('?') if self.focus == Focus::Results && !ctrl && !alt => {
                self.modal = Some(Modal::Help);
                return;
            }
            KeyCode::Char('z' | 'Z') if ctrl && !alt => {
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
                KeyCode::Up => self.move_sel(-1),
                KeyCode::Char('k' | 'K') if !ctrl && !alt => self.move_sel(-1),
                KeyCode::Down => self.move_sel(1),
                KeyCode::Char('j' | 'J') if !ctrl && !alt => self.move_sel(1),
                KeyCode::Right => self.jump_file(true),
                KeyCode::Char('n' | 'N') if !ctrl && !alt => self.jump_file(true),
                KeyCode::Left => self.jump_file(false),
                KeyCode::Char('p' | 'P') if !ctrl && !alt => self.jump_file(false),
                KeyCode::Home => self.sel = 0,
                KeyCode::End => self.sel = self.rows.len().saturating_sub(1),
                KeyCode::Char(' ' | 'x' | 'X') if !ctrl && !alt => self.toggle_selected(),
                KeyCode::Char('a' | 'A') if !ctrl && !alt => self.toggle_all(),
                KeyCode::Enter => self.ask_apply(),
                KeyCode::Char(c) if ctrl == alt => {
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
                    KeyCode::Char('u' | 'U') if ctrl && !alt => input.clear(),
                    KeyCode::Char('w' | 'W' | 'h' | 'H') | KeyCode::Backspace if ctrl && !alt => input.delete_word(),
                    KeyCode::Char(c) if ctrl == alt => {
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
        self.hit = HitMap::default();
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
        let chip_widths: [u16; 4] = [
            (chips[0].width() + chips[1].width()) as u16,
            (chips[2].width() + chips[3].width()) as u16,
            (chips[4].width() + chips[5].width()) as u16,
            (chips[6].width() + chips[7].width()) as u16,
        ];
        let cw: u16 = chip_widths.iter().sum();
        let tips_prefix = vec![
            Span::styled("  Tips: ", Style::new().fg(MUTED)),
            key_hint("Tab"),
            Span::styled(" switch field · ", Style::new().fg(FAINT)),
            key_hint("Enter"),
            Span::styled(" apply · ", Style::new().fg(FAINT)),
        ];
        let help_spans = vec![key_hint("F1"), Span::styled(" all keys", Style::new().fg(FAINT))];
        let prefix_w: u16 = tips_prefix.iter().map(|s| s.width() as u16).sum();
        let help_w: u16 = help_spans.iter().map(|s| s.width() as u16).sum();
        let mut tips_all = tips_prefix;
        tips_all.extend(help_spans);
        let tips_line = Line::from(tips_all);
        let chips_x = if cw + 2 <= tips.width {
            let room = tips.width - cw - 1;
            if tips_line.width() as u16 + 2 <= room {
                f.render_widget(Paragraph::new(tips_line), tips);
                self.hit.help_tip = Some(Rect { x: tips.x + prefix_w, y: tips.y, width: help_w, height: tips.height });
            }
            let x = tips.x + room;
            f.render_widget(Paragraph::new(Line::from(chips)), Rect { x, width: cw, ..tips });
            x
        } else {
            f.render_widget(Paragraph::new(Line::from(chips)), tips);
            tips.x
        };
        let mut cx = chips_x;
        for (i, w) in chip_widths.into_iter().enumerate() {
            let clipped = w.min(tips.right().saturating_sub(cx));
            self.hit.chips[i] = Rect { x: cx, y: tips.y, width: clipped, height: tips.height };
            cx = cx.saturating_add(w);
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
            if area.height == 0 {
                return;
            }
            let mut spans = vec![Span::raw("  ")];
            for (i, c) in "GALAXY".chars().enumerate() {
                spans.push(Span::styled(format!("{c} "), Style::new().fg(banner::gradient(i as f32 / 5.0)).bold()));
            }
            spans.push(Span::styled(format!(" v{version}  "), Style::new().fg(MUTED)));
            spans.push(Span::styled(format!("~ {}", self.root_disp), Style::new().fg(MUTED)));
            let y = area.y + area.height.saturating_sub(1);
            f.render_widget(Paragraph::new(Line::from(spans)), Rect { y, height: 1, ..area });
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

    fn draw_input(&mut self, f: &mut Frame, area: Rect, which: Focus) {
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
        let avail = area.width.saturating_sub(INPUT_PREFIX + 1) as usize;
        let (start, shown, cur_off) = input.visible_slice(avail);
        if which == Focus::Find {
            self.hit.find = area;
            self.hit.find_scroll = start;
        } else {
            self.hit.replace = area;
            self.hit.replace_scroll = start;
        }
        if input.text.is_empty() {
            spans.push(Span::styled(placeholder, Style::new().fg(FAINT)));
        } else {
            spans.push(Span::styled(shown, Style::new().fg(TEXT)));
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        if focused && self.modal.is_none() && area.height > 0 && area.width > INPUT_PREFIX {
            let cx = (area.x + INPUT_PREFIX + cur_off).min(area.right().saturating_sub(1));
            f.set_cursor_position(Position::new(cx, area.y));
        }
    }

    fn draw_status(&self, f: &mut Frame, area: Rect) {
        let mut left = vec![Span::raw("  ")];
        if let Some(e) = &self.error {
            left.push(Span::styled("✗ ", Style::new().fg(ERR).bold()));
            left.push(Span::styled(e.clone(), Style::new().fg(ERR)));
        } else if self.searching {
            left.push(Span::styled(format!("{} ", self.spinner_frame()), Style::new().fg(AQUA)));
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
        self.hit.list = area;
        self.hit.rows.clear();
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
            let row_y0 = area.y + lines.len() as u16;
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
                    let bar = Span::styled(if selected { "▌" } else { " " }, Style::new().fg(AQUA));
                    let mut a = vec![
                        bar.clone(),
                        Span::styled(num, gutter),
                        Span::styled("- ", Style::new().fg(if off { FAINT } else { OLD_FG })),
                    ];
                    let mut b = vec![bar, Span::styled("        ", gutter), Span::styled("+ ", Style::new().fg(if off { FAINT } else { OK }))];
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
            let row_y1 = area.y + lines.len() as u16;
            self.hit.rows.push((row_y0, row_y1, i));
            i += 1;
        }
        f.render_widget(Paragraph::new(lines), area);
    }

    fn draw_footer(&mut self, f: &mut Frame, area: Rect) {
        self.hit.footer.clear();
        let sep = || Span::styled("  ·  ", Style::new().fg(FAINT));
        let mut spans: Vec<Span<'static>> = vec![Span::raw("  ")];
        let mut x = area.x + 2;
        let mut push_item = |spans: &mut Vec<Span<'static>>, key: &str, label: &str, action: Option<FooterAction>| {
            if spans.len() > 1 {
                let s = sep();
                x = x.saturating_add(s.width() as u16);
                spans.push(s);
            }
            let k = key_hint(key);
            let l = Span::styled(label.to_string(), Style::new().fg(MUTED));
            let w = (k.width() + l.width()) as u16;
            if let Some(act) = action {
                let clipped = w.min(area.right().saturating_sub(x));
                if clipped > 0 {
                    self.hit.footer.push((Rect { x, y: area.y, width: clipped, height: area.height }, act));
                }
            }
            x = x.saturating_add(w);
            spans.push(k);
            spans.push(l);
        };

        push_item(&mut spans, "Enter", " apply", Some(FooterAction::Apply));
        if self.focus == Focus::Results {
            push_item(&mut spans, "Space", " include/exclude file", Some(FooterAction::ToggleSelected));
            push_item(&mut spans, "A", " all", Some(FooterAction::ToggleAll));
            push_item(&mut spans, "←→", " files", None);
        } else {
            push_item(&mut spans, "Tab", " next field", None);
        }
        push_item(&mut spans, "↑↓", " move", None);
        if self.undo.is_some() {
            push_item(&mut spans, "Ctrl+Z", " undo", Some(FooterAction::Undo));
        }
        push_item(&mut spans, "Esc", " quit", Some(FooterAction::Quit));
        f.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    fn draw_modal(&mut self, f: &mut Frame, area: Rect) {
        self.hit.modal = None;
        self.hit.modal_actions.clear();
        let Some(m) = &self.modal else { return };
        // Track clickable action spans as `(body_line_idx, start_col, width, action)`.
        let mut pending_actions: Vec<(usize, u16, u16, ModalAction)> = Vec::new();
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
                let btn_row = body.len();
                let ok_spans = vec![key_hint("Y"), Span::styled(" / ", Style::new().fg(FAINT)), key_hint("Enter"), Span::styled(" replace", Style::new().fg(MUTED))];
                let gap = Span::raw("     ");
                let cancel_spans = vec![key_hint("N"), Span::styled(" / ", Style::new().fg(FAINT)), key_hint("Esc"), Span::styled(" cancel", Style::new().fg(MUTED))];
                let ok_w: u16 = ok_spans.iter().map(|s| s.width() as u16).sum();
                let gap_w: u16 = gap.width() as u16;
                let cancel_w: u16 = cancel_spans.iter().map(|s| s.width() as u16).sum();
                pending_actions.push((btn_row, 0, ok_w, ModalAction::ConfirmApply));
                pending_actions.push((btn_row, ok_w + gap_w, cancel_w, ModalAction::Dismiss));
                let mut line_spans = ok_spans;
                line_spans.push(gap);
                line_spans.extend(cancel_spans);
                body.push(Line::from(line_spans));
                (" Apply ", AQUA, body)
            }
            Modal::Working(what) => (
                " Working ",
                AQUA,
                vec![Line::from(vec![
                    Span::styled(format!("{} ", self.spinner_frame()), Style::new().fg(AQUA)),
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
                    let btn_row = body.len();
                    let undo_spans = vec![key_hint("U"), Span::styled(" undo", Style::new().fg(MUTED))];
                    let gap = Span::raw("     ");
                    let cont_spans = vec![key_hint("any key"), Span::styled(" continue", Style::new().fg(MUTED))];
                    let undo_w: u16 = undo_spans.iter().map(|s| s.width() as u16).sum();
                    let gap_w: u16 = gap.width() as u16;
                    let cont_w: u16 = cont_spans.iter().map(|s| s.width() as u16).sum();
                    pending_actions.push((btn_row, 0, undo_w, ModalAction::Undo));
                    pending_actions.push((btn_row, undo_w + gap_w, cont_w, ModalAction::Dismiss));
                    let mut line_spans = undo_spans;
                    line_spans.push(gap);
                    line_spans.extend(cont_spans);
                    body.push(Line::from(line_spans));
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
                        row("Click / Wheel", "focus fields, toggle chips, scroll & select"),
                        row("Right-click", "include or exclude clicked file"),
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
        self.hit.modal = Some(r);
        let inner_x = r.x + 3; // 1 border + 2 left padding
        let inner_y = r.y + 2; // 1 border + 1 top padding
        for (line_idx, col, bw, action) in pending_actions {
            let y = inner_y.saturating_add(line_idx as u16);
            if y < r.bottom().saturating_sub(1) {
                let x = inner_x.saturating_add(col);
                let clipped = bw.min(r.right().saturating_sub(1).saturating_sub(x));
                if clipped > 0 {
                    self.hit.modal_actions.push((Rect { x, y, width: clipped, height: 1 }, action));
                }
            }
        }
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
        if i > 0 && (s.len() - i).is_multiple_of(3) {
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

fn char_width(c: char) -> usize {
    let mut buf = [0u8; 4];
    unicode_width(c.encode_utf8(&mut buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("galaxy-ui-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn render(app: &mut App, w: u16, h: u16) {
        let mut t = ratatui::Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
    }

    fn run_search(app: &mut App) {
        app.changed();
        app.start_search();
        if app.searching {
            if let Ok(m) = app.rx.recv() {
                app.message(m);
            }
        }
    }

    fn click(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE }
    }

    #[test]
    fn mouse_inputs_chips_and_list() {
        let d = tmp_dir("mouse");
        std::fs::write(d.join("a.txt"), "alpha\nbeta\nalpha\n").unwrap();
        std::fs::write(d.join("b.txt"), "alpha one\nalpha two\n").unwrap();
        let mut app = App::new(d.clone());
        for c in "alpha".chars() {
            app.find.insert(c);
        }
        run_search(&mut app);
        render(&mut app, 100, 35);

        // Click Replace field -> focuses Replace and sets cursor to 0.
        let rep = app.hit.replace;
        app.mouse(click(MouseEventKind::Down(MouseButton::Left), rep.x + INPUT_PREFIX + 5, rep.y));
        assert!(app.focus == Focus::Replace);
        assert_eq!(app.replace.cur, 0);

        // Click Find field at column 2 ("al|pha") -> focuses Find and places cursor at index 2.
        let find = app.hit.find;
        app.mouse(click(MouseEventKind::Down(MouseButton::Left), find.x + INPUT_PREFIX + 2, find.y));
        assert!(app.focus == Focus::Find);
        assert_eq!(app.find.cur, 2);

        // Click Case chip (index 0) -> toggles case sensitivity.
        let case_before = app.q.case;
        let chip0 = app.hit.chips[0];
        app.mouse(click(MouseEventKind::Down(MouseButton::Left), chip0.x + 1, chip0.y));
        assert_eq!(app.q.case, !case_before);

        // Click on first file row's ◉ marker -> focuses Results and excludes file a.txt.
        let (y0, _, row_idx) = app.hit.rows[0];
        assert_eq!(row_idx, 0);
        app.mouse(click(MouseEventKind::Down(MouseButton::Left), app.hit.list.x + 1, y0));
        assert!(app.focus == Focus::Results);
        assert_eq!(app.sel, 0);
        assert_eq!(app.excluded.len(), 1);

        // Right-click on a line row of a.txt -> re-includes a.txt.
        let (line_y, _, _) = app.hit.rows[1];
        app.mouse(click(MouseEventKind::Down(MouseButton::Right), app.hit.list.x + 10, line_y));
        assert!(app.excluded.is_empty());

        // Mouse wheel down scrolls the list.
        render(&mut app, 100, 18); // small height so list overflows
        let before_scroll = app.scroll;
        app.mouse(click(MouseEventKind::ScrollDown, app.hit.list.x + 5, app.hit.list.y));
        assert!(app.scroll > before_scroll);

        // Click F1 help tip -> opens Help modal, click anywhere -> closes it.
        render(&mut app, 120, 35);
        let tip = app.hit.help_tip.expect("help tip visible at width 120");
        app.mouse(click(MouseEventKind::Down(MouseButton::Left), tip.x + 1, tip.y));
        assert!(matches!(app.modal, Some(Modal::Help)));
        app.mouse(click(MouseEventKind::Down(MouseButton::Left), 0, 0));
        assert!(app.modal.is_none());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn key_and_paste_edge_cases() {
        let d = tmp_dir("keys");
        std::fs::write(d.join("a.txt"), "hello world\n").unwrap();
        let mut app = App::new(d.clone());

        // Alt+a should NOT insert 'a' into Find.
        app.key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT));
        assert_eq!(app.find.text, "");

        // AltGr (Ctrl+Alt) SHOULD insert '@'.
        app.key(KeyEvent::new(KeyCode::Char('@'), KeyModifiers::CONTROL | KeyModifiers::ALT));
        assert_eq!(app.find.text, "@");
        app.find.clear();

        // Paste is ignored while a modal is open.
        app.modal = Some(Modal::Help);
        app.paste("hello");
        assert_eq!(app.find.text, "");
        app.modal = None;

        // Uppercase 'A' in Results toggles all instead of typing into Find.
        app.paste("hello");
        run_search(&mut app);
        app.focus = Focus::Results;
        app.key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
        assert!(app.focus == Focus::Results);
        assert_eq!(app.excluded.len(), 1);
        assert_eq!(app.find.text, "hello");

        // When results become empty while focused on Results, focus returns to Find.
        app.find.text = "does_not_exist_xyz".into();
        run_search(&mut app);
        assert!(app.focus == Focus::Find);

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn wide_unicode_input_cursor_mapping() {
        let mut input = Input::default();
        for c in "a日本b".chars() {
            input.insert(c);
        }
        // Widths: 'a'(1) at 0, '日'(2) at 1..3, '本'(2) at 3..5, 'b'(1) at 5
        assert_eq!(input.char_index_at_col(0, 0), 0);
        assert_eq!(input.char_index_at_col(0, 1), 1);
        assert_eq!(input.char_index_at_col(0, 2), 1);
        assert_eq!(input.char_index_at_col(0, 3), 2);
        assert_eq!(input.char_index_at_col(0, 5), 3);
        assert_eq!(input.char_index_at_col(0, 6), 4);
    }
}
