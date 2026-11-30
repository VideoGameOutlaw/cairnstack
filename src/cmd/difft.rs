//! diff and the rendering of file changes shared by show, log -p and friends.

use super::{quote_path, Cx, Opts, Pathspec};
use crate::bail;
use crate::diff::rename::{detect, percent, RenameOpts, DEFAULT_SCORE, MAX_SCORE};
use crate::diff::tree::{diff_trees, FileDiff, Side};
use crate::diff::unified::{stat, unified, Colors, ANSI, PLAIN};
use crate::diff::word::{word_diff, Style};
use crate::diff::{is_binary, Algorithm, Opts as LineOpts, Ws};
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::index::Index;
use crate::object::{Kind, MODE_GITLINK};
use crate::repo::Repo;
use crate::wt::attr::{Attrs, Value};
use crate::wt::status::{diff_files, diff_index};
use std::rc::Rc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Out {
    Patch,
    Stat,
    ShortStat,
    NumStat,
    NameOnly,
    NameStatus,
    Raw,
    Summary,
    None,
}

pub struct Render {
    pub outs: Vec<Out>,
    pub line: LineOpts,
    pub ctx: usize,
    pub word: Option<Style>,
    pub word_re: Option<crate::regex::Regex>,
    pub colors: Colors,
    pub renames: Option<RenameOpts>,
    pub full_index: bool,
    pub binary: bool,
    pub text: bool,
    pub reverse: bool,
    pub z: bool,
    pub find_harder: bool,
    pub filter: Option<String>,
    pub no_prefix: bool,
}

pub const SPECS: &[&str] = &[
    "p|u|patch", "s|no-patch", "stat?", "shortstat", "numstat", "name-only", "name-status", "raw", "summary", "patch-with-stat",
    "U|unified=", "minimal", "patience", "histogram", "diff-algorithm=", "w|ignore-all-space", "b|ignore-space-change",
    "ignore-space-at-eol", "M|find-renames?", "C|find-copies?", "find-copies-harder", "no-renames", "word-diff?",
    "word-diff-regex=", "color?", "no-color", "full-index", "binary", "a|text", "R", "z", "diff-filter=", "no-indent-heuristic",
    "indent-heuristic", "no-prefix", "color-words?", "abbrev?", "exit-code", "quiet", "no-ext-diff",
];

/// Parse `50%`, `5` (meaning .5) or `.75` into a score.
fn score(s: &str) -> u32 {
    if s.is_empty() {
        return DEFAULT_SCORE;
    }
    let pct = s.ends_with('%');
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    let v: f64 = digits.parse().unwrap_or(50.0);
    let f = if pct { v / 100.0 } else { v / 10f64.powi(digits.len() as i32) };
    (f.min(1.0) * MAX_SCORE as f64) as u32
}

pub fn use_color(repo: &Repo, o: &Opts) -> bool {
    use std::io::IsTerminal;
    match o.get("color").or(repo.config.get("color.ui")) {
        _ if o.has("no-color") => false,
        Some("always") | Some("") => true,
        Some("never" | "false") => false,
        _ => std::io::stdout().is_terminal() && std::env::var("TERM").is_ok_and(|t| t != "dumb"),
    }
}

impl Render {
    pub fn from(repo: &Repo, o: &Opts, default: Out) -> Result<Render> {
        let mut outs = Vec::new();
        for (k, v) in [
            ("raw", Out::Raw), ("stat", Out::Stat), ("patch-with-stat", Out::Stat), ("numstat", Out::NumStat),
            ("shortstat", Out::ShortStat), ("summary", Out::Summary), ("name-only", Out::NameOnly), ("name-status", Out::NameStatus),
        ] {
            if o.has(k) {
                outs.push(v);
            }
        }
        if o.has("p") || o.has("patch-with-stat") || ((o.has("U") || o.has("word-diff")) && outs.is_empty()) {
            outs.push(Out::Patch);
        }
        if outs.is_empty() {
            outs.push(default);
        }
        if o.has("s") {
            outs = vec![Out::None];
        }
        let algo = match o.get("diff-algorithm").or(repo.config.get("diff.algorithm")) {
            Some(a) => Algorithm::parse(a).ok_or_else(|| crate::err!("option diff-algorithm accepts \"myers\", \"minimal\", \"patience\" and \"histogram\""))?,
            None => Algorithm::Myers,
        };
        let algo = if o.has("patience") {
            Algorithm::Patience
        } else if o.has("histogram") {
            Algorithm::Histogram
        } else if o.has("minimal") {
            Algorithm::Minimal
        } else {
            algo
        };
        let ws = if o.has("w") {
            Ws::All
        } else if o.has("b") {
            Ws::Change
        } else if o.has("ignore-space-at-eol") {
            Ws::Eol
        } else {
            Ws::Exact
        };
        let cfg = repo.config.get("diff.renames");
        let copies = o.has("C") || o.has("find-copies-harder") || matches!(cfg, Some("copies" | "copy"));
        let renames = if o.has("no-renames") || (cfg == Some("false") && !copies && !o.has("M")) {
            None
        } else {
            let min = score(o.get("C").filter(|s| !s.is_empty()).or(o.get("M")).unwrap_or(""));
            Some(RenameOpts { min, copies, ..Default::default() })
        };
        let word = match (o.get("word-diff"), o.has("color-words"), o.get("word-diff-regex")) {
            (Some("color"), ..) | (None, true, _) => Some(Style::Color),
            (Some("porcelain"), ..) => Some(Style::Porcelain),
            (Some("none"), ..) => None,
            (Some(_), ..) | (None, _, Some(_)) => Some(Style::Plain),
            _ => None,
        };
        let word_re = match o.get("word-diff-regex").or(o.get("color-words").filter(|s| !s.is_empty())) {
            Some(r) => Some(crate::regex::Regex::new(r, true)?),
            None => None,
        };
        let ctx = match o.get("U").or(repo.config.get("diff.context")) {
            Some(n) => n.parse().map_err(|_| crate::err!("invalid context length '{}'", n))?,
            None => 3,
        };
        Ok(Render {
            outs,
            line: LineOpts { algo, indent: !o.has("no-indent-heuristic") && repo.config.get_bool("diff.indentheuristic") != Some(false), ws },
            ctx,
            word,
            word_re,
            colors: if use_color(repo, o) || o.has("color-words") { ANSI } else { PLAIN },
            renames,
            full_index: o.has("full-index"),
            binary: o.has("binary"),
            text: o.has("a"),
            reverse: o.has("R"),
            z: o.has("z"),
            find_harder: o.has("find-copies-harder"),
            filter: o.get("diff-filter").map(str::to_string),
            no_prefix: o.has("no-prefix") || repo.config.get_bool("diff.noprefix") == Some(true),
        })
    }

    /// Apply -R, rename detection and --diff-filter.
    pub fn refine(&self, repo: &Repo, mut d: Vec<FileDiff>, source_tree: Option<&Oid>) -> Result<Vec<FileDiff>> {
        if self.reverse {
            for x in &mut d {
                std::mem::swap(&mut x.old, &mut x.new);
            }
        }
        if let Some(r) = &self.renames {
            let mut extra = vec![];
            if let (true, Some(t)) = (self.find_harder, source_tree) {
                extra = crate::index::flatten(&repo.odb, t)?.into_iter().map(|(path, mode, oid)| Side { path, mode, oid }).collect();
            }
            let ro = RenameOpts { min: r.min, copies: r.copies, extra_sources: extra, limit: r.limit };
            d = detect(d, &ro, &|s| content(repo, Some(s)))?;
        }
        if let Some(f) = &self.filter {
            let neg: Vec<char> = f.chars().filter(|c| c.is_ascii_lowercase()).map(|c| c.to_ascii_uppercase()).collect();
            let pos: Vec<char> = f.chars().filter(|c| c.is_ascii_uppercase()).collect();
            d.retain(|x| {
                let s = x.status();
                (pos.is_empty() || pos.contains(&s)) && !neg.contains(&s)
            });
        }
        Ok(d)
    }

    /// Render everything requested.
    pub fn render(&self, repo: &Repo, d: &[FileDiff]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        for (n, kind) in self.outs.iter().enumerate() {
            if n > 0 && *kind == Out::Patch && !out.is_empty() && !d.is_empty() {
                out.push(b'\n');
            }
            match kind {
                Out::None => {}
                Out::Patch => self.patch(repo, d, &mut out)?,
                Out::Stat => self.diffstat(repo, d, &mut out)?,
                Out::ShortStat => out.extend(self.totals(repo, d)?.into_bytes()),
                Out::Summary => out.extend(summary(d).into_bytes()),
                _ => self.lists(repo, d, *kind, &mut out)?,
            }
        }
        Ok(out)
    }

    fn lists(&self, repo: &Repo, d: &[FileDiff], kind: Out, out: &mut Vec<u8>) -> Result<()> {
        let q = |p: &[u8]| if self.z { String::from_utf8_lossy(p).into_owned() } else { quote_path(p) };
        let (sep, end) = if self.z { ("\0", "\0") } else { ("\t", "\n") };
        for x in d {
            let st = match x.score {
                Some(s) => format!("{}{:03}", x.status(), percent(s)),
                None => x.status().to_string(),
            };
            let names = match (&x.score, &x.old) {
                (Some(_), Some(o)) => format!("{}{}{}", q(&o.path), sep, q(x.path())),
                _ => q(x.path()),
            };
            let line = match kind {
                Out::NameOnly => format!("{}{}", q(x.path()), end),
                Out::NameStatus => format!("{}{}{}{}", st, sep, names, end),
                Out::Raw => {
                    let f = |s: &Option<Side>| s.as_ref().map_or((0, repo.algo.zero()), |s| (s.mode, s.oid));
                    let (a, b) = (f(&x.old), f(&x.new));
                    let ab = |o: Oid| if o.is_zero() { o.short(repo.abbrev_len()) } else { repo.abbrev(&o) };
                    // Content known only from the work tree shows as zeros.
                    let bo = if repo.odb.has(&b.1) { b.1 } else { repo.algo.zero() };
                    format!(":{:06o} {:06o} {} {} {}{}{}{}", a.0, b.0, ab(a.1), ab(bo), st, sep, names, end)
                }
                _ => {
                    let (a, b) = (content(repo, x.old.as_ref())?, content(repo, x.new.as_ref())?);
                    let names = match (&x.score, &x.old) {
                        (Some(_), Some(o)) if !self.z => pretty_rename(&o.path, x.path()),
                        _ => q(x.path()),
                    };
                    if x.unmerged {
                        format!("0\t0\t{}{}", names, end)
                    } else if is_binary(&a) || is_binary(&b) {
                        format!("-\t-\t{}{}", names, end)
                    } else {
                        let (p, m) = stat(&a, &b, self.line);
                        format!("{}\t{}\t{}{}", p, m, names, end)
                    }
                }
            };
            out.extend_from_slice(line.as_bytes());
        }
        Ok(())
    }

    fn totals(&self, repo: &Repo, d: &[FileDiff]) -> Result<String> {
        let (mut add, mut del) = (0, 0);
        for x in d.iter().filter(|x| !x.unmerged) {
            let (a, b) = (content(repo, x.old.as_ref())?, content(repo, x.new.as_ref())?);
            if !is_binary(&a) && !is_binary(&b) {
                let (p, m) = stat(&a, &b, self.line);
                add += p;
                del += m;
            }
        }
        Ok(total_line(d.iter().filter(|x| !x.unmerged).count(), add, del))
    }

    fn diffstat(&self, repo: &Repo, d: &[FileDiff], out: &mut Vec<u8>) -> Result<()> {
        // (name, added, deleted, binary sizes)
        let mut rows: Vec<(String, usize, usize, Option<(usize, usize)>)> = Vec::new();
        for x in d {
            let name = match (&x.score, &x.old) {
                (Some(_), Some(o)) => pretty_rename(&o.path, x.path()),
                _ => quote_path(x.path()),
            };
            if x.unmerged {
                rows.push((name, usize::MAX, 0, None));
                continue;
            }
            let (a, b) = (content(repo, x.old.as_ref())?, content(repo, x.new.as_ref())?);
            if is_binary(&a) || is_binary(&b) {
                rows.push((name, 0, 0, Some((a.len(), b.len()))));
            } else {
                let (p, m) = stat(&a, &b, self.line);
                if p + m > 0 || x.score.is_some() || x.status() != 'M' || x.old.as_ref().map(|s| s.mode) != x.new.as_ref().map(|s| s.mode) {
                    rows.push((name, p, m, None));
                }
            }
        }
        if rows.is_empty() {
            return Ok(());
        }
        let width = 80usize;
        let max_change = rows.iter().filter(|r| r.1 != usize::MAX).map(|r| r.1 + r.2).max().unwrap_or(0);
        let number_w = max_change.to_string().len().max(if rows.iter().any(|r| r.3.is_some()) { 3 } else { 0 });
        let max_len = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0);
        let mut name_w = max_len;
        let mut graph_w = max_change;
        if name_w + number_w + 6 + graph_w > width {
            if graph_w > width * 3 / 8 - number_w - 6 {
                graph_w = (width * 3 / 8 - number_w - 6).max(6);
            }
            if name_w > width - number_w - 6 - graph_w {
                name_w = width - number_w - 6 - graph_w;
            } else {
                graph_w = width - number_w - 6 - name_w;
            }
        }
        let (mut add, mut del) = (0, 0);
        for (name, p, m, bin) in &rows {
            let n = name.chars().count();
            let shown = if n > name_w {
                let cut: String = name.chars().skip(n - (name_w - 3)).collect();
                let cut = match cut.find('/') {
                    Some(i) => cut[i..].to_string(),
                    None => cut,
                };
                format!("...{}", cut)
            } else {
                name.clone()
            };
            let pad = " ".repeat(name_w.saturating_sub(shown.chars().count()));
            if *p == usize::MAX {
                out.extend_from_slice(format!(" {}{} | {}\n", shown, pad, "Unmerged").as_bytes());
                continue;
            }
            if let Some((a, b)) = bin {
                let t = if a == b && a == &0 { "Bin".to_string() } else { format!("Bin {} -> {} bytes", a, b) };
                out.extend_from_slice(format!(" {}{} | {:>w$}\n", shown, pad, t, w = number_w).as_bytes());
                continue;
            }
            add += p;
            del += m;
            let (mut gp, mut gm) = (*p, *m);
            if graph_w <= max_change {
                let scale = |n: usize, w: usize, max: usize| if n == 0 { 0 } else { 1 + n * (w - 1) / max };
                let mut total = scale(p + m, graph_w, max_change);
                if total < 2 && *p > 0 && *m > 0 {
                    total = 2;
                }
                if p < m {
                    gp = scale(*p, graph_w, max_change);
                    gm = total - gp;
                } else {
                    gm = scale(*m, graph_w, max_change);
                    gp = total - gm;
                }
            }
            let c = &self.colors;
            let bar = format!(
                "{}{}{}{}{}{}",
                if gp > 0 { c.new } else { "" }, "+".repeat(gp), if gp > 0 { c.reset } else { "" },
                if gm > 0 { c.old } else { "" }, "-".repeat(gm), if gm > 0 { c.reset } else { "" }
            );
            let sp = if p + m > 0 { " " } else { "" };
            out.extend_from_slice(format!(" {}{} | {:>w$}{}{}\n", shown, pad, p + m, sp, bar, w = number_w).as_bytes());
        }
        out.extend_from_slice(total_line(rows.iter().filter(|r| r.1 != usize::MAX).count(), add, del).as_bytes());
        Ok(())
    }

    fn patch(&self, repo: &Repo, d: &[FileDiff], out: &mut Vec<u8>) -> Result<()> {
        let attrs = Attrs::new(repo)?;
        for x in d {
            if x.unmerged {
                out.extend_from_slice(format!("* Unmerged path {}\n", quote_path(x.path())).as_bytes());
                continue;
            }
            // A type change is shown as a deletion and a creation.
            if x.status() == 'T' {
                self.one(repo, &attrs, &FileDiff::new(x.old.clone(), None), out)?;
                self.one(repo, &attrs, &FileDiff::new(None, x.new.clone()), out)?;
            } else {
                self.one(repo, &attrs, x, out)?;
            }
        }
        Ok(())
    }

    fn one(&self, repo: &Repo, attrs: &Attrs, x: &FileDiff, out: &mut Vec<u8>) -> Result<()> {
        let (a, b) = (content(repo, x.old.as_ref())?, content(repo, x.new.as_ref())?);
        let op = x.old.as_ref().or(x.new.as_ref()).map_or(&b""[..], |s| &s.path);
        let np = x.path();
        let (pa, pb) = match (self.no_prefix, self.reverse) {
            (true, _) => ("", ""),
            (_, true) => ("b/", "a/"),
            _ => ("a/", "b/"),
        };
        let name = |pre: &str, p: &[u8]| {
            let mut v = pre.as_bytes().to_vec();
            v.extend_from_slice(p);
            quote_path(&v)
        };
        let mut head = format!("diff --git {} {}\n", name(pa, op), name(pb, np));
        let (om, nm) = (x.old.as_ref().map(|s| s.mode), x.new.as_ref().map(|s| s.mode));
        match (om, nm) {
            (None, Some(m)) => head.push_str(&format!("new file mode {:06o}\n", m)),
            (Some(m), None) => head.push_str(&format!("deleted file mode {:06o}\n", m)),
            (Some(a), Some(b)) if a != b => head.push_str(&format!("old mode {:06o}\nnew mode {:06o}\n", a, b)),
            _ => {}
        }
        if let Some(s) = x.score {
            let w = if x.copy { "copy" } else { "rename" };
            head.push_str(&format!("similarity index {}%\n{} from {}\n{} to {}\n", percent(s), w, quote_path(op), w, quote_path(np)));
        }
        let ident = |s: &Option<Side>| s.as_ref().map_or(repo.algo.zero(), |s| s.oid);
        let (oi, ni) = (ident(&x.old), ident(&x.new));
        let diff_attr = attrs.get(np, "diff");
        let binary = !self.text && diff_attr != Value::Set && (is_binary(&a) || is_binary(&b) || diff_attr == Value::Unset);
        let mut body = Vec::new();
        if oi != ni {
            let n = if self.full_index || (self.binary && binary) { repo.algo.hex_len() } else { repo.abbrev_len() };
            let ab = |o: Oid| if o.is_zero() { o.short(n) } else { repo.odb.abbrev(&o, n) };
            head.push_str(&format!("index {}..{}", ab(oi), ab(ni)));
            match (om, nm) {
                (Some(x), Some(y)) if x == y => head.push_str(&format!(" {:06o}\n", x)),
                _ => head.push('\n'),
            }
            let (fa, fb) = (
                if x.old.is_some() { name(pa, op) } else { "/dev/null".into() },
                if x.new.is_some() { name(pb, np) } else { "/dev/null".into() },
            );
            if binary {
                body = if self.binary {
                    binary_patch(&a, &b)
                } else {
                    format!("Binary files {} and {} differ\n", fa, fb).into_bytes()
                };
            } else {
                let t = match self.word {
                    Some(st) => word_diff(&a, &b, self.line, self.ctx, st, self.word_re.as_ref(), &self.colors),
                    None => unified(&a, &b, self.line, self.ctx, &self.colors),
                };
                if !t.is_empty() {
                    // A name with a space gets a tab so patch tools can parse it.
                    let tab = |s: &str| if s.contains(' ') { "\t" } else { "" };
                    body.extend_from_slice(format!("--- {}{}\n+++ {}{}\n", fa, tab(&fa), fb, tab(&fb)).as_bytes());
                    let hl = body.len();
                    body.extend(t);
                    if !self.colors.meta.is_empty() {
                        let colored = paint(&String::from_utf8_lossy(&body[..hl]), &self.colors);
                        body.splice(..hl, colored.into_bytes());
                    }
                } else if x.score.is_none() && om == nm {
                    // Only whitespace differences under -w: nothing to show.
                    return Ok(());
                }
            }
        }
        if self.colors.meta.is_empty() {
            out.extend_from_slice(head.as_bytes());
        } else {
            out.extend_from_slice(paint(&head, &self.colors).as_bytes());
        }
        out.extend(body);
        Ok(())
    }
}

fn paint(text: &str, c: &Colors) -> String {
    text.lines().map(|l| format!("{}{}{}\n", c.meta, l, c.reset)).collect()
}

fn total_line(files: usize, add: usize, del: usize) -> String {
    if files == 0 {
        return String::new();
    }
    let mut s = format!(" {} file{} changed", files, if files == 1 { "" } else { "s" });
    let pl = |n: usize| if n == 1 { "" } else { "s" };
    if add > 0 || del == 0 {
        s.push_str(&format!(", {} insertion{}(+)", add, pl(add)));
    }
    if del > 0 || add == 0 {
        s.push_str(&format!(", {} deletion{}(-)", del, pl(del)));
    }
    s + "\n"
}

/// `dir/{old => new}/file` form.
fn pretty_rename(a: &[u8], b: &[u8]) -> String {
    let (x, y) = (quote_path(a), quote_path(b));
    if x.starts_with('"') || y.starts_with('"') {
        return format!("{} => {}", x, y);
    }
    let (p, q) = (x.as_bytes(), y.as_bytes());
    let mut pre = 0;
    for i in 0..p.len().min(q.len()) {
        if p[i] != q[i] {
            break;
        }
        if p[i] == b'/' {
            pre = i + 1;
        }
    }
    let mut suf = 0;
    let adj = if pre > 0 { 1 } else { 0 };
    let (mut i, mut j) = (p.len() as i64, q.len() as i64);
    while i > pre as i64 - adj && j > pre as i64 - adj && i > 0 && j > 0 && p[i as usize - 1] == q[j as usize - 1] {
        i -= 1;
        j -= 1;
        if p[i as usize] == b'/' {
            suf = p.len() - i as usize;
        }
    }
    let am = p.len().saturating_sub(pre + suf);
    let bm = q.len().saturating_sub(pre + suf);
    if pre + suf == 0 {
        return format!("{} => {}", x, y);
    }
    format!("{}{{{} => {}}}{}", &x[..pre], &x[pre..pre + am], &y[pre..pre + bm], &x[x.len() - suf..])
}

pub fn summary(d: &[FileDiff]) -> String {
    let mut s = String::new();
    for x in d {
        match (&x.old, &x.new) {
            (None, Some(n)) => s.push_str(&format!(" create mode {:06o} {}\n", n.mode, quote_path(&n.path))),
            (Some(o), None) => s.push_str(&format!(" delete mode {:06o} {}\n", o.mode, quote_path(&o.path))),
            (Some(o), Some(n)) => {
                if let Some(sc) = x.score {
                    let w = if x.copy { "copy" } else { "rename" };
                    s.push_str(&format!(" {} {} ({}%)\n", w, pretty_rename(&o.path, &n.path), percent(sc)));
                }
                if o.mode != n.mode {
                    let name = if x.score.is_some() { String::new() } else { format!(" {}", quote_path(&n.path)) };
                    s.push_str(&format!(" mode change {:06o} => {:06o}{}\n", o.mode, n.mode, name));
                }
            }
            _ => {}
        }
    }
    s
}

/// Text of a side: a blob, a submodule line, or the work tree file.
pub fn content(repo: &Repo, s: Option<&Side>) -> Result<Rc<Vec<u8>>> {
    let Some(s) = s else { return Ok(Rc::new(vec![])) };
    if s.mode == MODE_GITLINK {
        return Ok(Rc::new(format!("Subproject commit {}\n", s.oid).into_bytes()));
    }
    if let Some(o) = repo.odb.read_opt(&s.oid)? {
        return Ok(o.data);
    }
    if repo.work_tree.is_some() {
        let full = repo.wt_path(&s.path)?;
        if let Ok(m) = std::fs::symlink_metadata(&full) {
            let attrs = Attrs::new(repo)?;
            let d = crate::wt::status::clean_content(repo, &attrs, &s.path, &full, &m)?;
            if repo.algo.object_id("blob", &d)? == s.oid {
                return Ok(Rc::new(d));
            }
        }
    }
    repo.odb.blob(&s.oid)
}

/// `GIT binary patch` with literal forward and reverse hunks.
fn binary_patch(a: &[u8], b: &[u8]) -> Vec<u8> {
    const B85: &[u8; 85] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    let mut out = b"GIT binary patch\n".to_vec();
    for d in [b, a] {
        out.extend_from_slice(format!("literal {}\n", d.len()).as_bytes());
        for ch in crate::zlib::compress(d, 6).chunks(52) {
            let n = ch.len() as u8;
            out.push(if n <= 26 { b'A' + n - 1 } else { b'a' + n - 27 });
            for g in ch.chunks(4) {
                let mut w = [0u8; 4];
                w[..g.len()].copy_from_slice(g);
                let mut v = u32::from_be_bytes(w);
                let mut e = [0u8; 5];
                for k in (0..5).rev() {
                    e[k] = B85[(v % 85) as usize];
                    v /= 85;
                }
                out.extend_from_slice(&e);
            }
            out.push(b'\n');
        }
        out.push(b'\n');
    }
    out
}

/// The short summary commit and merge print.
pub fn summary_line(repo: &Repo, a: Option<&Oid>, b: &Oid) -> Result<String> {
    let r = Render::from(repo, &Opts::default(), Out::ShortStat)?;
    let d = r.refine(repo, diff_trees(&repo.odb, a, Some(b), &crate::diff::tree::all)?, None)?;
    Ok(format!("{}{}", r.totals(repo, &d)?, summary(&d)))
}

/// Diffstat plus summary between two trees, as merge prints.
pub fn stat_text(repo: &Repo, a: Option<&Oid>, b: &Oid) -> Result<Vec<u8>> {
    let r = Render::from(repo, &Opts::default(), Out::Stat)?;
    let d = r.refine(repo, diff_trees(&repo.odb, a, Some(b), &crate::diff::tree::all)?, None)?;
    let mut t = r.render(repo, &d)?;
    t.extend(summary(&d).into_bytes());
    Ok(t)
}

pub fn diff(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let mut specs = SPECS.to_vec();
    specs.extend(["cached|staged", "no-index", "merge-base", "r"]);
    let o = Opts::parse(argv, &specs)?;
    let repo = cx.repo()?;
    let r = Render::from(repo, &o, Out::Patch)?;
    let (revs, paths) = super::revs_and_paths(repo, &o)?;
    let spec = Pathspec::parse(repo, &paths)?;
    let f = spec.filter();
    let tree = |s: &str| -> Result<Oid> { crate::rev::peel(repo, &crate::rev::parse(repo, s)?, Some(Kind::Tree)) };
    let (d, src) = if o.has("cached") {
        let ix = Index::load(&repo.index_path(), repo.algo)?;
        let t = match revs.first() {
            Some(x) => Some(tree(x)?),
            None => super::status::head_tree(repo)?,
        };
        (diff_index(repo, t.as_ref(), &ix, &f)?, t)
    } else {
        match &revs[..] {
            [] => {
                let ix = Index::load(&repo.index_path(), repo.algo)?;
                (diff_files(repo, &ix, &f)?, None)
            }
            [one] => {
                let sides: Option<(String, String)> = if let Some((a, b)) = one.split_once("...") {
                    let (x, y) = (crate::rev::parse_commit(repo, or_head(a))?, crate::rev::parse_commit(repo, or_head(b))?);
                    let mb = crate::walk::History::new(repo).merge_bases(&x, &[y])?;
                    let Some(m) = mb.first() else { bail!("{}: no merge base", one) };
                    Some((m.hex(), or_head(b).into()))
                } else {
                    one.split_once("..").map(|(a, b)| (or_head(a).to_string(), or_head(b).to_string()))
                };
                match sides {
                    Some((a, b)) => {
                        let (a, b) = (tree(&a)?, tree(&b)?);
                        (diff_trees(&repo.odb, Some(&a), Some(&b), &f)?, Some(a))
                    }
                    None if crate::rev::parse(repo, one).and_then(|x| repo.odb.header(&x)).is_ok_and(|h| h.0 == Kind::Blob) => {
                        bail!("comparing a blob with the work tree is not supported")
                    }
                    None => {
                        let t = tree(one)?;
                        (tree_vs_worktree(repo, &t, &f)?, Some(t))
                    }
                }
            }
            [a, b] => {
                let (x, y) = (crate::rev::parse(repo, a)?, crate::rev::parse(repo, b)?);
                if repo.odb.header(&x)?.0 == Kind::Blob && repo.odb.header(&y)?.0 == Kind::Blob {
                    let side = |s: &str, oid| {
                        let path = s.rsplit_once(':').map_or(s, |p| p.1).as_bytes().to_vec();
                        Some(Side { path, mode: 0o100644, oid })
                    };
                    (vec![FileDiff::new(side(a, x), side(b, y))], None)
                } else {
                    let (x, y) = (tree(a)?, tree(b)?);
                    (diff_trees(&repo.odb, Some(&x), Some(&y), &f)?, Some(x))
                }
            }
            _ => bail!("too many revisions"),
        }
    };
    let d = r.refine(repo, d, src.as_ref())?;
    let text = if o.has("quiet") { vec![] } else { r.render(repo, &d)? };
    let differs = !d.is_empty();
    cx.write(&text)?;
    if differs && (o.has("exit-code") || o.has("quiet")) {
        return Err(Error::exit(1));
    }
    Ok(0)
}

fn or_head(s: &str) -> &str {
    if s.is_empty() {
        "HEAD"
    } else {
        s
    }
}

/// A tree against the work tree as tracked by the index.
pub fn tree_vs_worktree(repo: &Repo, t: &Oid, f: &dyn Fn(&[u8], bool) -> bool) -> Result<Vec<FileDiff>> {
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let wt = diff_files(repo, &ix, f)?;
    // An unmerged path counts as whatever its work tree file holds.
    let attrs = Attrs::new(repo)?;
    for p in ix.unmerged() {
        ix.remove(&p);
        let full = repo.wt_path(&p)?;
        if let Ok(m) = std::fs::symlink_metadata(&full) {
            if !m.is_dir() {
                let (mode, oid) = crate::wt::status::hash_file(repo, &attrs, &p, &full, &m, false)?;
                ix.add(crate::index::Entry::new(&p, mode, oid, 0));
            }
        }
    }
    for d in wt {
        let p = d.path().to_vec();
        if d.unmerged {
            continue;
        }
        match d.new {
            Some(n) => {
                if let Some(e) = ix.get_mut(&p, 0) {
                    e.mode = n.mode;
                    e.oid = n.oid;
                    e.intent_to_add = false;
                }
            }
            None => {
                ix.remove(&p);
            }
        }
    }
    diff_index(repo, Some(t), &ix, f)
}

pub fn diff_tree(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let mut specs = SPECS.to_vec();
    specs.extend(["r", "root", "t", "no-commit-id", "stdin"]);
    let o = Opts::parse(argv, &specs)?;
    let repo = cx.repo()?;
    let mut r = Render::from(repo, &o, Out::Raw)?;
    r.full_index = r.full_index || !o.has("abbrev");
    if !o.has("M") && !o.has("C") && !o.has("find-copies-harder") {
        r.renames = None;
    }
    let (revs, paths) = super::revs_and_paths(repo, &o)?;
    let spec = Pathspec::parse(repo, &paths)?;
    let tree = |s: &str| -> Result<Oid> { crate::rev::peel(repo, &crate::rev::parse(repo, s)?, Some(Kind::Tree)) };
    let (a, b, id) = match &revs[..] {
        [c] => {
            let c = crate::rev::parse_commit(repo, c)?;
            let ci = repo.odb.commit(&c)?;
            let p = match ci.parents.first() {
                Some(p) => Some(repo.odb.commit(p)?.tree),
                None if o.has("root") => None,
                None => return Ok(0),
            };
            (p, ci.tree, Some(c))
        }
        [a, b] => (Some(tree(a)?), tree(b)?, None),
        _ => bail!("diff-tree needs one or two tree-ish arguments"),
    };
    let d = r.refine(repo, diff_trees(&repo.odb, a.as_ref(), Some(&b), &spec.filter())?, a.as_ref())?;
    let t = r.render(repo, &d)?;
    if let Some(i) = id.filter(|_| !o.has("no-commit-id") && !t.is_empty()) {
        crate::say!(cx, "{}", i);
    }
    cx.write(&t)?;
    Ok(0)
}
