//! log, show, shortlog.

use super::difft::{use_color, Out, Render, SPECS};
use super::graph::Graph;
use super::{Cx, Opts, Pathspec};
use crate::bail;
use crate::diff::tree::{diff_trees, same_tree, FileDiff};
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::object::{Commit, Ident, Kind};
use crate::regex::Regex;
use crate::repo::Repo;
use crate::walk::{Order, RevArgs, RevWalk};
use std::collections::{HashMap, HashSet};

/// How commits are printed.
pub struct Format<'a> {
    repo: &'a Repo,
    name: String,
    pub color: bool,
    abbrev_commit: bool,
    date: String,
    decorate: Option<HashMap<Oid, Vec<String>>>,
    /// `tformat`: every entry ends with a newline.
    terminator: bool,
    parents: bool,
}

/// Ref names per commit, as --decorate shows them.
fn decorations(repo: &Repo, full: bool) -> Result<HashMap<Oid, Vec<String>>> {
    let mut m: HashMap<Oid, Vec<String>> = HashMap::new();
    let head = repo.refs.head_branch()?;
    let name = |n: &str| if full { n.to_string() } else { crate::rev::short_ref(n).to_string() };
    // Git lists later refs first, with HEAD in front.
    for (n, o) in repo.refs.list("refs/")?.into_iter().rev() {
        let c = crate::rev::peel(repo, &o, None).unwrap_or(o);
        let mut s = if n.starts_with("refs/tags/") { format!("tag: {}", name(&n)) } else { name(&n) };
        if n == "refs/stash" {
            s = n.clone();
        }
        if head.as_deref() == Some(&n) {
            m.entry(c).or_default().insert(0, format!("HEAD -> {}", s));
        } else {
            m.entry(c).or_default().push(s);
        }
    }
    if let (None, Some(h)) = (head, repo.refs.head_id()?) {
        m.entry(h).or_default().insert(0, "HEAD".into());
    }
    Ok(m)
}

impl<'a> Format<'a> {
    pub fn from(repo: &'a Repo, o: &Opts) -> Result<Format<'a>> {
        let mut name = o.get("pretty").map(|s| if s.is_empty() { "medium" } else { s }).unwrap_or("medium").to_string();
        let mut abbrev = o.has("abbrev-commit");
        if o.has("oneline") {
            name = "oneline".into();
            abbrev = true;
        }
        let mut terminator = false;
        if let Some(f) = name.strip_prefix("format:") {
            name = format!("\0{}", f);
        } else if let Some(f) = name.strip_prefix("tformat:") {
            name = format!("\0{}", f);
            terminator = true;
        } else if name.contains('%') {
            name = format!("\0{}", name);
            terminator = true;
        }
        let color = use_color(repo, o);
        use std::io::IsTerminal;
        let deco = match o.get("decorate").or(repo.config.get("log.decorate")) {
            _ if o.has("no-decorate") => None,
            Some("no" | "false") => None,
            Some("full") => Some(true),
            Some("short" | "" | "true") => Some(false),
            _ if std::io::stdout().is_terminal() || name.starts_with('\0') => Some(false),
            _ => None,
        };
        Ok(Format {
            repo,
            color,
            abbrev_commit: abbrev && !o.has("no-abbrev-commit"),
            date: o.get("date").or(repo.config.get("log.date")).unwrap_or("default").to_string(),
            decorate: match deco {
                Some(f) => Some(decorations(repo, f)?),
                None => None,
            },
            terminator,
            parents: o.has("parents"),
            name,
        })
    }

    fn deco(&self, o: &Oid) -> String {
        let Some(v) = self.decorate.as_ref().and_then(|d| d.get(o)) else { return String::new() };
        if !self.color {
            return format!(" ({})", v.join(", "));
        }
        let parts: Vec<String> = v
            .iter()
            .map(|s| match s.strip_prefix("HEAD -> ") {
                Some(b) => format!("\x1b[1;36mHEAD\x1b[m\x1b[33m -> \x1b[m\x1b[1;32m{}\x1b[m", b),
                None if s == "HEAD" => "\x1b[1;36mHEAD\x1b[m".to_string(),
                None if s.starts_with("tag: ") => format!("\x1b[1;33m{}\x1b[m", s),
                None if s.contains('/') => format!("\x1b[1;31m{}\x1b[m", s),
                None => format!("\x1b[1;32m{}\x1b[m", s),
            })
            .collect();
        format!("\x1b[33m (\x1b[m{}\x1b[33m)\x1b[m", parts.join("\x1b[33m, \x1b[m"))
    }

    fn id(&self, o: &Oid) -> String {
        if self.abbrev_commit {
            self.repo.abbrev(o)
        } else {
            o.hex()
        }
    }

    /// Header and message text of a commit, without a trailing newline.
    pub fn commit(&self, o: &Oid, c: &Commit) -> Result<String> {
        let (y, r) = if self.color { ("\x1b[33m", "\x1b[m") } else { ("", "") };
        if let Some(f) = self.name.strip_prefix('\0') {
            return self.custom(f, o, c);
        }
        let mut pid = self.id(o);
        if self.parents {
            for p in &c.parents {
                pid.push_str(&format!(" {}", self.id(p)));
            }
        }
        if self.name == "oneline" {
            return Ok(format!("{}{}{}{} {}", y, pid, r, self.deco(o), c.subject()));
        }
        if self.name == "reference" {
            let a = Ident::parse(&c.author);
            return Ok(format!("{} ({}, {})", self.repo.abbrev(o), c.subject(), crate::date::format(a.time, a.tz, "short")));
        }
        let mut s = format!("{}commit {}{}{}\n", y, pid, r, self.deco(o));
        if self.name == "raw" {
            s.push_str(&format!("tree {}\n", c.tree));
            c.parents.iter().for_each(|p| s.push_str(&format!("parent {}\n", p)));
            s.push_str(&format!("author {}\ncommitter {}\n", String::from_utf8_lossy(&c.author), String::from_utf8_lossy(&c.committer)));
        } else {
            if c.parents.len() > 1 {
                let v: Vec<String> = c.parents.iter().map(|p| self.repo.abbrev(p)).collect();
                s.push_str(&format!("Merge: {}\n", v.join(" ")));
            }
            let (a, m) = (Ident::parse(&c.author), Ident::parse(&c.committer));
            let who = |i: &Ident| format!("{} <{}>", i.name, i.mail);
            let d = |i: &Ident| crate::date::format(i.time, i.tz, &self.date);
            match self.name.as_str() {
                "short" => s.push_str(&format!("Author: {}\n", who(&a))),
                "full" => s.push_str(&format!("Author: {}\nCommit: {}\n", who(&a), who(&m))),
                "fuller" => s.push_str(&format!(
                    "Author:     {}\nAuthorDate: {}\nCommit:     {}\nCommitDate: {}\n",
                    who(&a), d(&a), who(&m), d(&m)
                )),
                "medium" => s.push_str(&format!("Author: {}\nDate:   {}\n", who(&a), d(&a))),
                other => bail!("invalid --pretty format: {}", other),
            }
        }
        let text = String::from_utf8_lossy(&c.message).into_owned();
        let body: String = if self.name == "short" { c.subject() } else { text.trim_start_matches('\n').trim_end().to_string() };
        if !body.is_empty() {
            s.push('\n');
            for l in body.lines() {
                s.push_str(&if l.trim_end().is_empty() && self.name != "raw" { "    \n".to_string() } else { format!("    {}\n", l.trim_end()) });
            }
        }
        s.pop();
        Ok(s)
    }

    fn custom(&self, f: &str, o: &Oid, c: &Commit) -> Result<String> {
        let (a, m) = (Ident::parse(&c.author), Ident::parse(&c.committer));
        let mut s = String::new();
        let b: Vec<char> = f.chars().collect();
        let mut i = 0;
        while i < b.len() {
            if b[i] != '%' || i + 1 >= b.len() {
                s.push(b[i]);
                i += 1;
                continue;
            }
            let rest: String = b[i + 1..].iter().take(12).collect();
            let who = |id: &Ident, k: char| -> Option<String> {
                let d = |m: &str| crate::date::format(id.time, id.tz, m);
                Some(match k {
                    'n' => id.name.clone(),
                    'e' => id.mail.clone(),
                    'l' => id.mail.split('@').next().unwrap_or("").to_string(),
                    'd' => d(&self.date),
                    'D' => d("rfc"),
                    'r' => d("relative"),
                    't' => d("unix"),
                    'i' => d("iso"),
                    'I' => d("iso-strict"),
                    's' => d("short"),
                    _ => return None,
                })
            };
            let names = || self.decorate.as_ref().and_then(|d| d.get(o)).map_or(String::new(), |v| v.join(", "));
            let colors = [("Cred", "\x1b[31m"), ("Cgreen", "\x1b[32m"), ("Cblue", "\x1b[34m"), ("Creset", "\x1b[m")];
            if let Some((n, code)) = colors.iter().find(|(n, _)| rest.starts_with(n)) {
                if self.color {
                    s.push_str(code);
                }
                i += 1 + n.len();
                continue;
            }
            let two = b.get(i + 2).copied().unwrap_or(' ');
            let mut used = 2;
            let v = match b[i + 1] {
                'H' => o.hex(),
                'h' => self.repo.abbrev(o),
                'T' => c.tree.hex(),
                't' => self.repo.abbrev(&c.tree),
                'P' => c.parents.iter().map(|p| p.hex()).collect::<Vec<_>>().join(" "),
                'p' => c.parents.iter().map(|p| self.repo.abbrev(p)).collect::<Vec<_>>().join(" "),
                's' => c.subject(),
                'b' => String::from_utf8_lossy(&c.body()).into_owned(),
                'B' => String::from_utf8_lossy(&c.message).into_owned(),
                'n' => "\n".into(),
                '%' => "%".into(),
                'd' => {
                    let n = names();
                    if n.is_empty() { n } else { format!(" ({})", n) }
                }
                'D' => names(),
                'a' | 'c' => match who(if b[i + 1] == 'a' { &a } else { &m }, two) {
                    Some(v) => {
                        used = 3;
                        v
                    }
                    None => "%".to_string() + &b[i + 1].to_string(),
                },
                'x' => {
                    used = 4;
                    let h: String = b[(i + 2).min(b.len())..(i + 4).min(b.len())].iter().collect();
                    u8::from_str_radix(&h, 16).map_or(String::new(), |v| (v as char).to_string())
                }
                other => format!("%{}", other),
            };
            s.push_str(&v);
            i += used;
        }
        Ok(s)
    }
}

const LOG_SPECS: &[&str] = &[
    "<n>=", "n|max-count=", "skip=", "oneline", "pretty|format=", "graph", "all", "branches", "tags", "remotes", "reverse",
    "topo-order", "date-order", "author-date-order", "first-parent", "merges", "no-merges", "author=", "committer=", "grep=", "i|regexp-ignore-case",
    "E|extended-regexp", "F|fixed-strings", "since|after=", "until|before=", "decorate?", "no-decorate", "date=", "abbrev-commit",
    "no-abbrev-commit", "S=", "G=", "follow", "parents", "m", "c", "cc", "full-history", "L=", "min-parents=", "max-parents=", "walk-reflogs|g", "r", "root", "no-pager",
];

/// Commit-level filters.
struct Select {
    author: Vec<Regex>,
    committer: Vec<Regex>,
    grep: Vec<Regex>,
    since: Option<i64>,
    until: Option<i64>,
    min_p: usize,
    max_p: usize,
    pickaxe: Option<(Vec<u8>, Option<Regex>)>,
}

impl Select {
    fn from(o: &Opts) -> Result<Select> {
        let re = |k: &str| -> Result<Vec<Regex>> {
            o.all(k)
                .iter()
                .map(|s| {
                    if o.has("F") {
                        Ok(Regex::literal(s.as_bytes(), o.has("i")))
                    } else {
                        Regex::with(s.as_bytes(), o.has("E"), o.has("i"))
                    }
                })
                .collect()
        };
        let date = |k: &str| -> Result<Option<i64>> {
            match o.get(k) {
                Some(d) => Ok(Some(crate::date::parse(d).ok_or_else(|| crate::err!("cannot parse date '{}'", d))?.0)),
                None => Ok(None),
            }
        };
        let num = |k: &str, d: usize| o.get(k).and_then(|v| v.parse().ok()).unwrap_or(d);
        Ok(Select {
            author: re("author")?,
            committer: re("committer")?,
            grep: re("grep")?,
            since: date("since")?,
            until: date("until")?,
            min_p: if o.has("merges") { 2 } else { num("min-parents", 0) },
            max_p: if o.has("no-merges") { 1 } else { num("max-parents", usize::MAX) },
            pickaxe: match (o.get("S"), o.get("G")) {
                (Some(s), _) => Some((s.as_bytes().to_vec(), None)),
                (_, Some(g)) => Some((vec![], Some(Regex::new(g, true)?))),
                _ => None,
            },
        })
    }
    fn ok(&self, repo: &Repo, c: &Commit) -> Result<bool> {
        let t = c.commit_time();
        let any = |v: &[Regex], d: &[u8]| v.is_empty() || v.iter().any(|r| r.is_match(d));
        let strip = |d: &[u8]| d[..d.iter().rposition(|&x| x == b'>').map_or(d.len(), |i| i + 1)].to_vec();
        if self.since.is_some_and(|s| t < s)
            || self.until.is_some_and(|u| t > u)
            || c.parents.len() < self.min_p
            || c.parents.len() > self.max_p
            || !any(&self.author, &strip(&c.author))
            || !any(&self.committer, &strip(&c.committer))
            || !any(&self.grep, &c.message)
        {
            return Ok(false);
        }
        if let Some((s, g)) = &self.pickaxe {
            if c.parents.len() > 1 {
                return Ok(false);
            }
            for d in commit_diff(repo, c, 0, &crate::diff::tree::all)? {
                let a = super::difft::content(repo, d.old.as_ref())?;
                let b = super::difft::content(repo, d.new.as_ref())?;
                let hit = match g {
                    None => count(&a, s) != count(&b, s),
                    Some(re) => {
                        let (la, lb) = (crate::diff::split_lines(&a), crate::diff::split_lines(&b));
                        crate::diff::diff(&la, &lb, Default::default())
                            .iter()
                            .any(|c| la[c.a0..c.a1].iter().chain(&lb[c.b0..c.b1]).any(|l| re.is_match(l)))
                    }
                };
                if hit {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        Ok(true)
    }
}

fn count(d: &[u8], s: &[u8]) -> usize {
    let (mut n, mut i) = (0, 0);
    while !s.is_empty() && i + s.len() <= d.len() {
        if d[i..].starts_with(s) {
            n += 1;
            i += s.len();
        } else {
            i += 1;
        }
    }
    n
}

/// Changes of a commit against parent `n` (or the empty tree for a root).
pub fn commit_diff(repo: &Repo, c: &Commit, n: usize, f: &dyn Fn(&[u8], bool) -> bool) -> Result<Vec<FileDiff>> {
    let p = match c.parents.get(n) {
        Some(p) if !crate::walk::shallow_set(repo).contains(p) || repo.odb.has(p) => match repo.odb.commit(p) {
            Ok(c) => Some(c.tree),
            Err(_) => None,
        },
        _ => None,
    };
    diff_trees(&repo.odb, p.as_ref(), Some(&c.tree), f)
}

/// History simplified to commits that touch the paths, with rewritten parents.
fn simplify(w: &RevWalk, repo: &Repo, list: Vec<Oid>, spec: &Pathspec, first_parent: bool) -> Result<(Vec<Oid>, HashMap<Oid, Vec<Oid>>)> {
    let f = spec.filter();
    let mut keep: HashSet<Oid> = HashSet::new();
    let mut follow: HashMap<Oid, Vec<Oid>> = HashMap::new();
    let set: HashSet<Oid> = list.iter().copied().collect();
    for c in &list {
        let i = w.hist.info(c)?;
        let mut parents = i.parents.clone();
        if first_parent {
            parents.truncate(1);
        }
        // A changed-path filter can settle the common single-parent case.
        if let (1, Some(p), Some(g)) = (parents.len(), spec.single(), w.hist.graph()) {
            if g.find(c).and_then(|k| g.maybe_changed(k, p)) == Some(false) {
                follow.insert(*c, parents);
                continue;
            }
        }
        let mut same = None;
        for p in &parents {
            if same_tree(&repo.odb, Some(&w.hist.info(p)?.tree), Some(&i.tree), &f)? {
                same = Some(*p);
                break;
            }
        }
        match (same, parents.is_empty()) {
            (Some(p), _) => {
                follow.insert(*c, vec![p]);
            }
            (None, true) => {
                if !same_tree(&repo.odb, None, Some(&i.tree), &f)? {
                    keep.insert(*c);
                }
                follow.insert(*c, vec![]);
            }
            _ => {
                keep.insert(*c);
                follow.insert(*c, parents);
            }
        }
    }
    // Walk only what simplification leaves reachable.
    let mut reach: HashSet<Oid> = HashSet::new();
    let mut st: Vec<Oid> = w.tips().iter().filter(|t| set.contains(t)).copied().collect();
    while let Some(c) = st.pop() {
        if set.contains(&c) && reach.insert(c) {
            st.extend(follow[&c].iter().copied());
        }
    }
    let rewrite = |p: Oid| -> Option<Oid> {
        let mut c = p;
        loop {
            if !set.contains(&c) {
                return Some(c);
            }
            if keep.contains(&c) {
                return Some(c);
            }
            c = *follow[&c].first()?;
        }
    };
    let mut parents = HashMap::new();
    let mut out = Vec::new();
    for c in list {
        if keep.contains(&c) && reach.contains(&c) {
            let mut v: Vec<Oid> = Vec::new();
            for p in &follow[&c] {
                if let Some(p) = rewrite(*p) {
                    if !v.contains(&p) {
                        v.push(p);
                    }
                }
            }
            parents.insert(c, v);
            out.push(c);
        }
    }
    Ok((out, parents))
}

pub fn log(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let mut specs = SPECS.to_vec();
    specs.extend(LOG_SPECS);
    let o = Opts::parse(argv, &specs)?;
    let repo = cx.repo.as_ref().ok_or_else(|| Error::exit(128))?;
    let mut render = Render::from(repo, &o, Out::None)?;
    let fmt = Format::from(repo, &o)?;
    let (revs, paths) = super::revs_and_paths(repo, &o)?;
    let spec = Pathspec::parse(repo, &paths)?;
    let mut ra = RevArgs::default();
    for r in &revs {
        ra.add(repo, r)?;
    }
    for (k, p) in [("all", "refs/"), ("branches", "refs/heads/"), ("tags", "refs/tags/"), ("remotes", "refs/remotes/")] {
        if o.has(k) {
            ra.add_refs(repo, p)?;
            if k == "all" {
                ra.tips.extend(repo.refs.head_id()?);
            }
        }
    }
    if ra.tips.is_empty() {
        match repo.refs.head_id()? {
            Some(h) => ra.tips.push(h),
            None => {
                let b = repo.refs.head_branch()?.unwrap_or_default();
                bail!("your current branch '{}' does not have any commits yet", crate::rev::short_ref(&b));
            }
        }
    }
    let mut w = RevWalk::new(repo);
    ra.tips.iter().for_each(|t| w.push(*t));
    ra.hidden.iter().for_each(|t| w.hide(*t));
    w.first_parent = o.has("first-parent");
    w.order = if o.has("topo-order") || o.has("graph") {
        Order::Topo
    } else if o.has("date-order") || o.has("author-date-order") {
        Order::TopoDate
    } else {
        Order::Date
    };
    let num = |k: &str| -> Result<Option<usize>> {
        match o.get(k) {
            Some(v) => Ok(Some(v.parse().map_err(|_| crate::err!("'{}': not an integer", v))?)),
            None => Ok(None),
        }
    };
    let max = num("<n>")?.or(num("n")?).unwrap_or(usize::MAX);
    let skip = num("skip")?.unwrap_or(0);
    let sel = Select::from(&o)?;
    let plain = spec.is_empty() && !["author", "committer", "grep", "since", "until", "S", "G", "merges", "no-merges", "min-parents", "max-parents"].iter().any(|k| o.has(k));
    let mut list = if plain && max != usize::MAX { w.run_max(max.saturating_add(skip))? } else { w.run()? };
    let mut parents: HashMap<Oid, Vec<Oid>> = HashMap::new();
    let mut names: HashMap<Oid, Vec<u8>> = HashMap::new();
    if o.has("follow") && spec.single().is_some() {
        list = follow(repo, &w, list, spec.single().unwrap_or(b""), &mut names)?;
    } else if !spec.is_empty() {
        (list, parents) = simplify(&w, repo, list, &spec, w.first_parent)?;
    }
    let mut picked = Vec::new();
    for c in list {
        if sel.ok(repo, &repo.odb.commit(&c)?)? {
            picked.push(c);
        }
    }
    let mut list: Vec<Oid> = picked.into_iter().skip(skip).take(max).collect();
    if o.has("reverse") {
        list.reverse();
    }
    let shown: HashSet<Oid> = list.iter().copied().collect();
    let mut graph = o.has("graph").then(|| Graph::new(fmt.color));
    let show_diff = render.outs != [Out::None];
    if o.has("follow") && render.renames.is_none() {
        render.renames = Some(Default::default());
    }
    let mut out: Vec<u8> = Vec::new();
    for (n, c) in list.iter().enumerate() {
        let ci = repo.odb.commit(c)?;
        let text = fmt.commit(c, &ci)?;
        let mut block = text.into_bytes();
        let custom = fmt.name.starts_with('\0');
        if !block.is_empty() || fmt.terminator {
            block.push(b'\n');
        }
        if show_diff && (ci.parents.len() < 2 || o.has("m") || o.has("first-parent") || o.has("c") || o.has("cc")) && !(ci.parents.len() > 1 && (o.has("c") || o.has("cc"))) {
            let own: Pathspec;
            let sp = match names.get(c) {
                Some(p) => {
                    own = Pathspec::parse(repo, &[format!(":(top,literal){}", String::from_utf8_lossy(p))])?;
                    &own
                }
                None => &spec,
            };
            let f = sp.filter();
            let d = if o.has("follow") && !names.is_empty() {
                let all = commit_diff(repo, &ci, 0, &crate::diff::tree::all)?;
                render.refine(repo, all, None)?.into_iter().filter(|d| f(d.path(), false)).collect()
            } else {
                render.refine(repo, commit_diff(repo, &ci, 0, &f)?, None)?
            };
            let body = render.render(repo, &d)?;
            if !body.is_empty() {
                let has_stat = render.outs.first() == Some(&Out::Stat) && render.outs.contains(&Out::Patch);
                if fmt.name != "oneline" {
                    block.extend_from_slice(if has_stat { b"---\n" } else { b"\n" });
                }
                block.extend(body);
            }
        }
        let sep = fmt.name != "oneline" && !custom || custom && !fmt.terminator && show_diff;
        match graph.as_mut() {
            None => {
                if n > 0 && (sep || custom && !fmt.terminator && show_diff) {
                    out.push(b'\n');
                }
                out.extend(block);
                if n + 1 == list.len() && custom && !fmt.terminator && !show_diff && out.ends_with(b"\n") {
                    // `format:` separates entries; git ends the last without newline
                    // only when the output is not a terminal, which callers rely on.
                    out.pop();
                }
            }
            Some(g) => {
                let ps = match parents.get(c) {
                    Some(p) => p.clone(),
                    None => {
                        let mut p = w.hist.info(c)?.parents.clone();
                        if w.first_parent {
                            p.truncate(1);
                        }
                        p
                    }
                };
                // Parents that will never be shown draw no line.
                let hidden_ok: Vec<Oid> = ps.into_iter().filter(|p| shown.contains(p) || max != usize::MAX).collect();
                let hidden_ok = hidden_ok.into_iter().filter(|p| shown.contains(p) || !ra.hidden.contains(p)).collect();
                // The separator is drawn in the next commit's layout, as git does.
                g.update(*c, hidden_ok);
                if n > 0 && sep {
                    let l = g.padding_line();
                    out.extend_from_slice(l.as_bytes());
                    out.push(b'\n');
                }
                draw(g, &block, &mut out);
            }
        }
        if out.len() > 1 << 16 {
            cx.out.flush_into(&out)?;
            out.clear();
        }
    }
    if graph.is_none() && fmt.name.starts_with('\0') && !fmt.terminator && !out.is_empty() && !show_diff {
        use std::io::IsTerminal;
        if std::io::stdout().is_terminal() {
            out.push(b'\n');
        }
    }
    cx.write(&out)?;
    Ok(0)
}

trait FlushInto {
    fn flush_into(&mut self, d: &[u8]) -> Result<()>;
}
impl<W: std::io::Write> FlushInto for std::io::BufWriter<W> {
    fn flush_into(&mut self, d: &[u8]) -> Result<()> {
        use std::io::Write;
        match self.write_all(d) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(Error::exit(141)),
            r => Ok(r?),
        }
    }
}

fn draw(g: &mut Graph, block: &[u8], out: &mut Vec<u8>) {
    loop {
        let (l, is_commit) = g.next_line();
        out.extend_from_slice(l.as_bytes());
        if is_commit {
            break;
        }
        out.push(b'\n');
    }
    for (k, line) in block.split_inclusive(|&c| c == b'\n').enumerate() {
        if k > 0 {
            let l = g.next_line().0;
            out.extend_from_slice(l.as_bytes());
        }
        out.extend_from_slice(line);
    }
    while !g.finished() {
        let l = g.next_line().0;
        out.extend_from_slice(l.as_bytes());
        out.push(b'\n');
    }
}

/// Follow one file across renames; records the name at each commit.
fn follow(repo: &Repo, w: &RevWalk, list: Vec<Oid>, path: &[u8], names: &mut HashMap<Oid, Vec<u8>>) -> Result<Vec<Oid>> {
    let mut cur = path.to_vec();
    let mut out = Vec::new();
    let load = |s: &crate::diff::tree::Side| repo.odb.blob(&s.oid);
    for c in list {
        let i = w.hist.info(&c)?;
        if i.parents.len() > 1 {
            continue;
        }
        let pt = match i.parents.first() {
            Some(p) => Some(w.hist.info(p)?.tree),
            None => None,
        };
        let me = cur.clone();
        let d = diff_trees(&repo.odb, pt.as_ref(), Some(&i.tree), &|p, dir| if dir { me.starts_with(p) } else { p == me })?;
        let Some(d) = d.into_iter().next() else { continue };
        names.insert(c, cur.clone());
        out.push(c);
        if d.old.is_none() && pt.is_some() {
            let all = diff_trees(&repo.odb, pt.as_ref(), Some(&i.tree), &crate::diff::tree::all)?;
            let r = crate::diff::rename::detect(all, &Default::default(), &load)?;
            if let Some(x) = r.into_iter().find(|x| x.path() == cur && x.score.is_some()) {
                if let Some(s) = x.old {
                    cur = s.path;
                }
            }
        }
    }
    Ok(out)
}

pub fn show(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let mut specs = SPECS.to_vec();
    specs.extend(LOG_SPECS);
    let o = Opts::parse(argv, &specs)?;
    let repo = cx.repo()?;
    let fmt = Format::from(repo, &o)?;
    let render = Render::from(repo, &o, Out::Patch)?;
    let (mut revs, paths) = super::revs_and_paths(repo, &o)?;
    if revs.is_empty() {
        revs.push("HEAD".into());
    }
    let spec = Pathspec::parse(repo, &paths)?;
    let mut out = Vec::new();
    for (n, r) in revs.iter().enumerate() {
        let mut id = crate::rev::parse(repo, r)?;
        if n > 0 {
            out.push(b'\n');
        }
        loop {
            let ob = repo.odb.read(&id)?;
            match ob.kind {
                Kind::Blob => out.extend_from_slice(&ob.data),
                Kind::Tree => {
                    out.extend_from_slice(format!("tree {}\n\n", r).as_bytes());
                    for e in repo.odb.tree(&id)? {
                        out.extend_from_slice(format!("{}{}\n", super::quote_path(&e.name), if e.is_tree() { "/" } else { "" }).as_bytes());
                    }
                }
                Kind::Tag => {
                    let t = repo.odb.tag(&id)?;
                    let who = Ident::parse(&t.tagger);
                    let (y, z) = if fmt.color { ("\x1b[33m", "\x1b[m") } else { ("", "") };
                    out.extend_from_slice(
                        format!(
                            "{}tag {}{}\nTagger: {} <{}>\nDate:   {}\n\n{}\n",
                            y, String::from_utf8_lossy(&t.name), z, who.name, who.mail,
                            crate::date::format(who.time, who.tz, &fmt.date), String::from_utf8_lossy(&t.message)
                        )
                        .as_bytes(),
                    );
                    id = t.object;
                    continue;
                }
                Kind::Commit => {
                    let c = Commit::parse(&ob.data)?;
                    out.extend_from_slice(fmt.commit(&id, &c)?.as_bytes());
                    out.push(b'\n');
                    let f = spec.filter();
                    let body = if c.parents.len() < 2 || o.has("m") || o.has("first-parent") {
                        let d = render.refine(repo, commit_diff(repo, &c, 0, &f)?, None)?;
                        render.render(repo, &d)?
                    } else {
                        merge_body(repo, &c, &render, &f)?
                    };
                    if !body.is_empty() && fmt.name != "oneline" {
                        out.push(b'\n');
                    }
                    out.extend(body);
                }
            }
            break;
        }
    }
    cx.write(&out)?;
    Ok(0)
}

/// For merges, list files that differ from every parent (no combined hunks).
fn merge_body(repo: &Repo, c: &Commit, r: &Render, f: &dyn Fn(&[u8], bool) -> bool) -> Result<Vec<u8>> {
    if r.outs.iter().any(|o| matches!(o, Out::Stat | Out::ShortStat | Out::NumStat)) {
        let d = r.refine(repo, commit_diff(repo, c, 0, f)?, None)?;
        return r.render(repo, &d);
    }
    let first = commit_diff(repo, c, 0, f)?;
    let mut out = Vec::new();
    let mut rest = Vec::new();
    for n in 1..c.parents.len() {
        rest.push(commit_diff(repo, c, n, f)?);
    }
    for d in first {
        if rest.iter().all(|v| v.iter().any(|x| x.path() == d.path())) {
            let line = match r.outs[0] {
                Out::NameStatus => format!("{}\t{}\n", "M".repeat(c.parents.len()), super::quote_path(d.path())),
                Out::NameOnly => format!("{}\n", super::quote_path(d.path())),
                Out::Patch => format!("diff --cc {}\n", super::quote_path(d.path())),
                _ => continue,
            };
            out.extend_from_slice(line.as_bytes());
        }
    }
    Ok(out)
}
