//! Search and replace engine: a parallel, .gitignore-aware directory walk (the `ignore` crate, as in ripgrep),
//! byte-level regex matching, previews with line numbers, in-place writes and an in-memory undo.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ignore::{WalkBuilder, WalkState};
use memchr::{memchr, memchr_iter, memrchr};
use rayon::prelude::*;
use regex::bytes::{Captures, Regex, RegexBuilder};

/// Preview lines kept per file and in total. Counts are always exact; only the preview is capped.
const MAX_FILE_LINES: usize = 200;
const PREVIEW_BUDGET: usize = 20_000;
/// Files whose first 8 KB contain a NUL byte are treated as binary and skipped.
const BINARY_SNIFF: usize = 8192;
/// Originals kept in memory for undo, at most.
const UNDO_LIMIT: usize = 512 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub find: String,
    pub replace: String,
    pub case: bool,
    pub word: bool,
    pub regex: bool,
    pub hidden: bool,
}

impl Default for Query {
    fn default() -> Self {
        Query { find: String::new(), replace: String::new(), case: true, word: false, regex: false, hidden: false }
    }
}

pub fn build_regex(q: &Query) -> Result<Regex, String> {
    let pat = if q.regex { q.find.clone() } else { regex::escape(&q.find) };
    let pat = if q.word { format!(r"\b(?:{pat})\b") } else { pat };
    RegexBuilder::new(&pat)
        .case_insensitive(!q.case)
        .multi_line(true)
        .size_limit(64 << 20)
        .build()
        .map_err(|e| e.to_string().lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("  "))
}

/// The text one match is replaced with: `$1`/`${name}` expand in regex mode, literal otherwise.
fn expansion(q: &Query, caps: &Captures) -> Vec<u8> {
    if q.regex {
        let mut d = Vec::new();
        caps.expand(q.replace.as_bytes(), &mut d);
        d
    } else {
        q.replace.as_bytes().to_vec()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Plain,
    Old,
    New,
}

pub type Segs = Vec<(String, Kind)>;

#[derive(Debug)]
pub struct LineHit {
    pub line_no: usize,
    pub old: Segs,
    pub new: Segs,
}

#[derive(Debug)]
pub struct FileHit {
    pub path: PathBuf,
    pub rel: String,
    pub count: usize,
    pub lines: Vec<LineHit>,
    /// More matching lines exist than the preview shows.
    pub more: bool,
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub files: u64,
    pub bytes: u64,
    pub binary: u64,
    pub errors: u64,
    pub elapsed: Duration,
}

#[derive(Debug, Default)]
pub struct SearchResult {
    pub hits: Vec<FileHit>,
    pub matches: usize,
    pub stats: Stats,
}

pub fn walker(root: &Path, hidden: bool) -> WalkBuilder {
    let std_filters = !hidden;
    let mut wb = WalkBuilder::new(root);
    wb.hidden(std_filters)
        .ignore(std_filters)
        .git_ignore(std_filters)
        .git_global(std_filters)
        .git_exclude(std_filters)
        .parents(std_filters)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|e| e.depth() == 0 || e.file_name() != ".git");
    wb
}

/// Reads a file only if its first `BINARY_SNIFF` bytes contain no NUL byte.
/// Returns `Ok(None)` for binary files without loading the rest of the file into memory.
fn read_text_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let mut head = [0u8; BINARY_SNIFF];
    let mut n = 0;
    while n < head.len() {
        match file.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if memchr(0, &head[..n]).is_some() {
        return Ok(None);
    }
    let cap = file.metadata().map(|m| m.len() as usize).unwrap_or(n).max(n);
    let mut data = Vec::with_capacity(cap);
    data.extend_from_slice(&head[..n]);
    if n == head.len() {
        file.read_to_end(&mut data)?;
    }
    Ok(Some(data))
}

fn rel_of(root: &Path, p: &Path) -> String {
    let r = p.strip_prefix(root).ok().filter(|r| !r.as_os_str().is_empty());
    match r {
        Some(r) => r.to_string_lossy().into_owned(),
        None => p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string()),
    }
}

/// Searches every text file under `root`. Returns `None` if `cancel` was set before it finished.
pub fn search(root: &Path, q: &Query, re: &Regex, cancel: &AtomicBool) -> Option<SearchResult> {
    let t = Instant::now();
    let files = AtomicU64::new(0);
    let bytes = AtomicU64::new(0);
    let binary = AtomicU64::new(0);
    let errors = AtomicU64::new(0);
    let budget = AtomicUsize::new(PREVIEW_BUDGET);
    let hits = Mutex::new(Vec::new());

    walker(root, q.hidden).build_parallel().run(|| {
        let (files, bytes, binary, errors, budget, hits) = (&files, &bytes, &binary, &errors, &budget, &hits);
        Box::new(move |entry| {
            if cancel.load(Relaxed) {
                return WalkState::Quit;
            }
            let e = match entry {
                Ok(e) => e,
                Err(_) => {
                    errors.fetch_add(1, Relaxed);
                    return WalkState::Continue;
                }
            };
            if !e.file_type().is_some_and(|t| t.is_file()) {
                return WalkState::Continue;
            }
            let data = match read_text_file(e.path()) {
                Ok(Some(d)) => d,
                Ok(None) => {
                    binary.fetch_add(1, Relaxed);
                    return WalkState::Continue;
                }
                Err(_) => {
                    errors.fetch_add(1, Relaxed);
                    return WalkState::Continue;
                }
            };
            bytes.fetch_add(data.len() as u64, Relaxed);
            files.fetch_add(1, Relaxed);
            let count = re.find_iter(&data).count();
            if count == 0 {
                return WalkState::Continue;
            }
            // Reserve preview lines from the shared budget, give back what this file doesn't use.
            let mut prev = budget.load(Relaxed);
            while let Err(now) = budget.compare_exchange_weak(prev, prev.saturating_sub(MAX_FILE_LINES), Relaxed, Relaxed) {
                prev = now;
            }
            let take = prev.min(MAX_FILE_LINES);
            let (lines, more) = preview(&data, q, re, take);
            budget.fetch_add(take - lines.len(), Relaxed);
            let hit = FileHit { path: e.path().to_path_buf(), rel: rel_of(root, e.path()), count, lines, more };
            hits.lock().unwrap().push(hit);
            WalkState::Continue
        })
    });

    if cancel.load(Relaxed) {
        return None;
    }
    let mut hits = hits.into_inner().unwrap();
    hits.sort_by_cached_key(|h| (h.rel.to_lowercase(), h.rel.clone()));
    let matches = hits.iter().map(|h| h.count).sum();
    let stats = Stats {
        files: files.into_inner(),
        bytes: bytes.into_inner(),
        binary: binary.into_inner(),
        errors: errors.into_inner(),
        elapsed: t.elapsed(),
    };
    Some(SearchResult { hits, matches, stats })
}

/// Up to `max` matching lines, each with its matches and their replacements. Matches on one line (or spanning
/// lines) are grouped into one entry.
fn preview(data: &[u8], q: &Query, re: &Regex, max: usize) -> (Vec<LineHit>, bool) {
    struct Group {
        line_no: usize,
        start: usize,
        end: usize,
        spans: Vec<(usize, usize, Vec<u8>)>,
    }
    let finish = |g: Group| -> LineHit {
        let mut line = &data[g.start..g.end];
        let last = g.spans.iter().map(|s| s.1).max().unwrap_or(0);
        if line.last() == Some(&b'\r') && g.start + line.len() > last {
            line = &line[..line.len() - 1];
        }
        let spans: Vec<_> = g.spans.into_iter().map(|(s, e, r)| (s - g.start, e - g.start, r)).collect();
        LineHit { line_no: g.line_no, old: segs(line, &spans, false), new: segs(line, &spans, true) }
    };
    let mut out = Vec::new();
    if max == 0 {
        return (out, true);
    }
    let mut line_no = 1;
    let mut counted_to = 0;
    let mut cur: Option<Group> = None;
    let mut more = false;
    for caps in re.captures_iter(data) {
        let m = caps.get(0).unwrap();
        let rep = expansion(q, &caps);
        let ls = memrchr(b'\n', &data[..m.start()]).map_or(0, |i| i + 1);
        let le = memchr(b'\n', &data[m.end()..]).map_or(data.len(), |i| m.end() + i);
        if let Some(g) = cur.as_mut() {
            if ls == g.start || ls < g.end {
                g.end = g.end.max(le);
                g.spans.push((m.start(), m.end(), rep));
                continue;
            }
        }
        if let Some(g) = cur.take() {
            out.push(finish(g));
            if out.len() >= max {
                more = true;
                break;
            }
        }
        line_no += memchr_iter(b'\n', &data[counted_to..ls]).count();
        counted_to = ls;
        cur = Some(Group { line_no, start: ls, end: le, spans: vec![(m.start(), m.end(), rep)] });
    }
    if let Some(g) = cur.take() {
        out.push(finish(g));
    }
    (out, more)
}

fn clean(b: &[u8]) -> String {
    String::from_utf8_lossy(b)
        .chars()
        .filter_map(|c| match c {
            '\n' => Some('↵'),
            '\r' => None,
            '\t' => Some(' '),
            c if c.is_control() => Some('·'),
            c => Some(c),
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Pos {
    Start,
    Mid,
    End,
    Whole,
}

/// Shortens long unmatched text so matches stay in view.
fn trim(s: String, pos: Pos) -> String {
    let s = match pos {
        Pos::Start | Pos::Whole => s.trim_start().to_string(),
        _ => s,
    };
    let n = s.chars().count();
    let head = |k: usize| s.chars().take(k).collect::<String>();
    let tail = |k: usize| s.chars().skip(n - k).collect::<String>();
    match pos {
        Pos::Start if n > 40 => format!("…{}", tail(36)),
        Pos::End | Pos::Whole if n > 90 => format!("{}…", head(86)),
        Pos::Mid if n > 60 => format!("{}…{}", head(28), tail(28)),
        _ => s,
    }
}

fn segs(line: &[u8], spans: &[(usize, usize, Vec<u8>)], new: bool) -> Segs {
    let mut out = Vec::new();
    let mut pos = 0;
    for (i, (s, e, r)) in spans.iter().enumerate() {
        let s = (*s).max(pos);
        let plain = clean(&line[pos.min(line.len())..s.min(line.len())]);
        out.push((trim(plain, if i == 0 { Pos::Start } else { Pos::Mid }), Kind::Plain));
        if new {
            out.push((clean(r), Kind::New));
        } else {
            out.push((clean(&line[s.min(line.len())..(*e).min(line.len())]), Kind::Old));
        }
        pos = (*e).max(pos);
    }
    let rest = clean(&line[pos.min(line.len())..]);
    out.push((trim(rest, if spans.is_empty() { Pos::Whole } else { Pos::End }), Kind::Plain));
    out.retain(|(t, k)| !t.is_empty() || *k != Kind::Plain);
    out
}

#[derive(Debug, Default)]
pub struct ApplyReport {
    pub files_changed: usize,
    pub replacements: usize,
    pub failed: Vec<(String, String)>,
    pub elapsed: Duration,
    /// Original contents of every changed file, unless they were too large to keep.
    pub undo: Option<Vec<(PathBuf, Vec<u8>)>>,
}

type FileApplyResult = Result<Option<(usize, PathBuf, Vec<u8>)>, (String, String)>;

/// Replaces every match in `files` (path, display name), in parallel. Each file is re-read, so the counts are
/// what was really written.
pub fn apply(files: &[(PathBuf, String)], q: &Query, re: &Regex) -> ApplyReport {
    let t = Instant::now();
    let results: Vec<FileApplyResult> = files
        .par_iter()
        .map(|(p, rel)| {
            let fail = |e: io::Error| (rel.clone(), e.to_string());
            let data = fs::read(p).map_err(fail)?;
            let mut n = 0usize;
            let out = re.replace_all(&data, |caps: &Captures| {
                n += 1;
                expansion(q, caps)
            });
            if n == 0 || *out == *data {
                return Ok(None);
            }
            let out = out.into_owned();
            fs::write(p, &out).map_err(fail)?;
            Ok(Some((n, p.clone(), data)))
        })
        .collect();

    let mut r = ApplyReport::default();
    let mut undo = Vec::new();
    let mut kept = 0usize;
    let mut keep = true;
    for res in results {
        match res {
            Ok(Some((n, p, orig))) => {
                r.files_changed += 1;
                r.replacements += n;
                kept += orig.len();
                if kept > UNDO_LIMIT {
                    keep = false;
                    undo.clear();
                }
                if keep {
                    undo.push((p, orig));
                }
            }
            Ok(None) => {}
            Err(f) => r.failed.push(f),
        }
    }
    r.undo = (keep && !undo.is_empty()).then_some(undo);
    r.elapsed = t.elapsed();
    r
}

/// Writes the originals back. Returns how many files were restored and the failures.
pub fn undo(files: &[(PathBuf, Vec<u8>)], root: &Path) -> (usize, Vec<(String, String)>) {
    let res: Vec<_> = files
        .par_iter()
        .map(|(p, d)| fs::write(p, d).map_err(|e| (rel_of(root, p), e.to_string())))
        .collect();
    let ok = res.iter().filter(|r| r.is_ok()).count();
    (ok, res.into_iter().filter_map(Result::err).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(find: &str, rep: &str) -> Query {
        Query { find: find.into(), replace: rep.into(), ..Query::default() }
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("galaxy-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("sub")).unwrap();
        d
    }

    #[test]
    fn search_replace_undo() {
        let d = tmp("sru");
        fs::write(d.join("a.txt"), "foo bar\r\nfoo foo\r\nnone\r\n").unwrap();
        fs::write(d.join("sub/b.rs"), "let foo = 1; // Foo\n").unwrap();
        fs::write(d.join("bin.dat"), b"foo\0foo").unwrap();
        let query = q("foo", "baz");
        let re = build_regex(&query).unwrap();
        let r = search(&d, &query, &re, &AtomicBool::new(false)).unwrap();
        assert_eq!(r.matches, 4, "case-sensitive by default, binary skipped");
        assert_eq!(r.hits.len(), 2);
        assert_eq!(r.stats.binary, 1);
        let a = &r.hits[0];
        assert_eq!(a.rel, "a.txt");
        assert_eq!(a.lines.len(), 2);
        assert_eq!(a.lines[1].line_no, 2);
        assert_eq!(a.lines[1].new.iter().filter(|s| s.1 == Kind::New).count(), 2);

        let files: Vec<_> = r.hits.iter().map(|h| (h.path.clone(), h.rel.clone())).collect();
        let rep = apply(&files, &query, &re);
        assert_eq!((rep.files_changed, rep.replacements), (2, 4));
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "baz bar\r\nbaz baz\r\nnone\r\n", "CRLF kept");
        assert_eq!(fs::read_to_string(d.join("sub/b.rs")).unwrap(), "let baz = 1; // Foo\n");
        let (n, failed) = undo(rep.undo.as_ref().unwrap(), &d);
        assert_eq!((n, failed.len()), (2, 0));
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "foo bar\r\nfoo foo\r\nnone\r\n");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn options() {
        let d = tmp("opt");
        fs::write(d.join("a.txt"), "Foo foo food $x\n").unwrap();
        let count = |query: &Query| {
            let re = build_regex(query).unwrap();
            search(&d, query, &re, &AtomicBool::new(false)).unwrap().matches
        };
        assert_eq!(count(&Query { case: false, ..q("foo", "") }), 3);
        assert_eq!(count(&Query { word: true, ..q("foo", "") }), 1);
        assert_eq!(count(&q("$x", "")), 1, "literal by default");
        assert_eq!(count(&Query { regex: true, ..q(r"fo+d?", "") }), 2);
        let query = Query { regex: true, ..q(r"(f)(oo)d", "$2$1") };
        let re = build_regex(&query).unwrap();
        let r = search(&d, &query, &re, &AtomicBool::new(false)).unwrap();
        apply(&[(r.hits[0].path.clone(), "a".into())], &query, &re);
        assert_eq!(fs::read_to_string(d.join("a.txt")).unwrap(), "Foo foo oof $x\n");
        assert!(build_regex(&Query { regex: true, ..q("(", "") }).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
