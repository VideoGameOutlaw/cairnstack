//! Three-way tree merge in the style of git's `ort`: everything is computed on
//! tree objects; the work tree is only touched when the result is checked out.

use super::dirs;
use super::text::{self, Favor, MergeOpts, Style};
use crate::diff::rename::{detect, RenameOpts};
use crate::diff::tree::{diff_trees, Side};
use crate::diff::{is_binary, Algorithm};
use crate::error::Result;
use crate::hash::Oid;
use crate::index::{flatten, Entry, Index};
use crate::object::{MODE_GITLINK, MODE_LINK};
use crate::repo::Repo;
use crate::walk::History;
use std::collections::{BTreeMap, BTreeSet};

/// Path to (mode, id).
pub type Files = BTreeMap<Vec<u8>, (u32, Oid)>;
type File = Option<(u32, Oid)>;

pub struct Labels {
    pub ours: String,
    pub base: String,
    pub theirs: String,
}

pub struct Config {
    pub style: Style,
    pub favor: Favor,
    pub renames: bool,
    pub dir_renames: bool,
}

impl Config {
    pub fn from(repo: &Repo) -> Config {
        Config {
            style: repo.config.get("merge.conflictstyle").and_then(Style::parse).unwrap_or_default(),
            favor: Favor::None,
            renames: repo
                .config
                .get_bool("merge.renames")
                .or(repo.config.get_bool("diff.renames"))
                .unwrap_or(true),
            dir_renames: repo.config.get_bool("merge.directoryrenames") != Some(false),
        }
    }
}

/// A conflicted path: up to three (stage, mode, id).
pub type Stages = Vec<(u8, u32, Oid)>;

pub struct Outcome {
    /// Result tree; conflicted files hold marker text.
    pub tree: Oid,
    pub conflicts: BTreeMap<Vec<u8>, Stages>,
    /// Informational lines, ordered by path.
    pub messages: Vec<String>,
}

impl Outcome {
    pub fn clean(&self) -> bool {
        self.conflicts.is_empty()
    }
    /// Overlay conflict stages onto an index that holds the result tree.
    pub fn apply_conflicts(&self, ix: &mut Index) {
        for (p, st) in &self.conflicts {
            ix.remove(p);
            for &(s, m, o) in st {
                ix.add(Entry::new(p, m, o, s));
            }
        }
    }
}

struct Merger<'a> {
    repo: &'a Repo,
    cfg: &'a Config,
    labels: &'a Labels,
    depth: usize,
    out: Files,
    conflicts: BTreeMap<Vec<u8>, Stages>,
    msgs: BTreeMap<Vec<u8>, Vec<String>>,
}

/// Merge two commits, synthesizing a virtual base when there are several.
pub fn merge_commits(repo: &Repo, ours: &Oid, theirs: &Oid, labels: (&str, &str), cfg: &Config) -> Result<Outcome> {
    let h = History::new(repo);
    let bases = h.merge_bases(ours, &[*theirs])?;
    let (t1, t2) = (h.info(ours)?.tree, h.info(theirs)?.tree);
    let (base, name) = virtual_base(repo, &h, &bases, cfg, 0)?;
    let l = Labels { ours: labels.0.into(), base: name, theirs: labels.1.into() };
    merge_trees(repo, base.as_ref(), &t1, &t2, &l, cfg, 0)
}

/// Tree to use as the base, and its label.
fn virtual_base(repo: &Repo, h: &History, bases: &[Oid], cfg: &Config, depth: usize) -> Result<(Option<Oid>, String)> {
    match bases {
        [] => Ok((None, "empty tree".into())),
        [one] => Ok((Some(h.info(one)?.tree), repo.abbrev(one))),
        _ => {
            // Oldest first; fold them together pairwise.
            let mut order: Vec<Oid> = bases.to_vec();
            order.reverse();
            let mut tree = h.info(&order[0])?.tree;
            let mut members = vec![order[0]];
            for next in &order[1..] {
                let inner = h.merge_bases(next, &members)?;
                let (b, name) = virtual_base(repo, h, &inner, cfg, depth + 1)?;
                let l = Labels {
                    ours: "Temporary merge branch 1".into(),
                    base: name,
                    theirs: "Temporary merge branch 2".into(),
                };
                let t2 = h.info(next)?.tree;
                tree = merge_trees(repo, b.as_ref(), &tree, &t2, &l, cfg, depth + 1)?.tree;
                members.push(*next);
            }
            Ok((Some(tree), "merged common ancestors".into()))
        }
    }
}

fn load(repo: &Repo, t: Option<&Oid>) -> Result<Files> {
    match t {
        Some(t) => Ok(flatten(&repo.odb, t)?.into_iter().map(|(p, m, o)| (p, (m, o))).collect()),
        None => Ok(Files::new()),
    }
}

/// Renames from base to a side as new path to old path.
fn renames(repo: &Repo, base: Option<&Oid>, side: &Oid) -> Result<BTreeMap<Vec<u8>, Vec<u8>>> {
    let d = diff_trees(&repo.odb, base, Some(side), &crate::diff::tree::all)?;
    let load = |s: &Side| repo.odb.blob(&s.oid);
    let opts = RenameOpts { limit: 7000, ..Default::default() };
    Ok(detect(d, &opts, &load)?
        .into_iter()
        .filter(|f| f.score.is_some() && !f.copy)
        .filter_map(|f| Some((f.new?.path, f.old?.path)))
        .collect())
}

pub fn merge_trees(repo: &Repo, base: Option<&Oid>, ours: &Oid, theirs: &Oid, labels: &Labels, cfg: &Config, depth: usize) -> Result<Outcome> {
    let empty = |c: BTreeMap<Vec<u8>, Stages>, tree| Outcome { tree, conflicts: c, messages: vec![] };
    if base == Some(theirs) || ours == theirs {
        return Ok(empty(BTreeMap::new(), *ours));
    }
    if base == Some(ours) {
        return Ok(empty(BTreeMap::new(), *theirs));
    }
    let (b, s1, s2) = (load(repo, base)?, load(repo, Some(ours))?, load(repo, Some(theirs))?);
    let (r1, r2) = if cfg.renames && base.is_some() {
        (renames(repo, base, ours)?, renames(repo, base, theirs)?)
    } else {
        Default::default()
    };
    let mut m = Merger {
        repo,
        cfg,
        labels,
        depth,
        out: Files::new(),
        conflicts: BTreeMap::new(),
        msgs: BTreeMap::new(),
    };
    m.run(b, s1, s2, r1, r2)?;
    let tree = write_files(repo, &m.out)?;
    Ok(Outcome { tree, conflicts: m.conflicts, messages: m.msgs.into_values().flatten().collect() })
}

/// Write nested trees for a flat file map.
pub fn write_files(repo: &Repo, f: &Files) -> Result<Oid> {
    let mut ix = Index::new(repo.algo);
    ix.entries = f.iter().map(|(p, (m, o))| Entry::new(p, *m, *o, 0)).collect();
    ix.write_tree(&repo.odb)
}

/// A path's three versions plus where each came from.
#[derive(Clone, Default)]
struct Slot {
    v: [File; 3],
    /// Original path per stage when a rename moved it here.
    from: [Option<Vec<u8>>; 3],
    /// Extra conflict reason already reported (e.g. rename/delete, location).
    forced: bool,
}

impl Merger<'_> {
    fn say(&mut self, path: &[u8], m: String) {
        self.msgs.entry(path.to_vec()).or_default().push(m);
    }

    fn run(&mut self, b: Files, s1: Files, s2: Files, mut r1: BTreeMap<Vec<u8>, Vec<u8>>, mut r2: BTreeMap<Vec<u8>, Vec<u8>>) -> Result<()> {
        let mut slots: BTreeMap<Vec<u8>, Slot> = BTreeMap::new();
        for (i, f) in [&b, &s1, &s2].into_iter().enumerate() {
            for (p, v) in f {
                slots.entry(p.clone()).or_default().v[i] = Some(*v);
            }
        }
        let (l1, l2) = (self.labels.ours.clone(), self.labels.theirs.clone());
        if self.cfg.dir_renames {
            let d1 = dirs::renamed_dirs(&b, &s1, &r1);
            let d2 = dirs::renamed_dirs(&b, &s2, &r2);
            for (side, dm, od, ren, label, other) in
                [(2usize, &d1, &d2, &mut r2, &l2, &l1), (1, &d2, &d1, &mut r1, &l1, &l2)]
            {
                self.relocate(&mut slots, side, dm, od, ren, &b, label, other);
            }
        }
        let inv = |r: &BTreeMap<Vec<u8>, Vec<u8>>| -> BTreeMap<Vec<u8>, Vec<u8>> {
            r.iter().map(|(n, o)| (o.clone(), n.clone())).collect()
        };
        let (i1, i2) = (inv(&r1), inv(&r2));
        let sources: BTreeSet<Vec<u8>> = i1.keys().chain(i2.keys()).cloned().collect();
        for src in sources {
            let Some(bf) = b.get(&src).copied() else { continue };
            match (i1.get(&src), i2.get(&src)) {
                (Some(n1), Some(n2)) if n1 == n2 => {
                    let s = slots.entry(n1.clone()).or_default();
                    s.v[0] = Some(bf);
                    s.from = [Some(src.clone()), None, None];
                    self.clear(&mut slots, &src, &[0]);
                }
                (Some(n1), Some(n2)) => self.one_to_two(&mut slots, &src, n1, n2, bf)?,
                (Some(n), None) => self.one_side(&mut slots, &src, n, 1, bf)?,
                (None, Some(n)) => self.one_side(&mut slots, &src, n, 2, bf)?,
                (None, None) => {}
            }
        }
        self.process_all(slots)
    }

    /// Drop stages of a path; remove the slot when nothing is left.
    fn clear(&self, slots: &mut BTreeMap<Vec<u8>, Slot>, p: &[u8], stages: &[usize]) {
        if let Some(s) = slots.get_mut(p) {
            for &i in stages {
                s.v[i] = None;
            }
            if s.v.iter().all(Option::is_none) {
                slots.remove(p);
            }
        }
    }

    /// Move files `side` added under directories the other side renamed.
    #[allow(clippy::too_many_arguments)]
    fn relocate(
        &mut self,
        slots: &mut BTreeMap<Vec<u8>, Slot>,
        side: usize,
        dm: &BTreeMap<Vec<u8>, Vec<u8>>,
        own: &BTreeMap<Vec<u8>, Vec<u8>>,
        ren: &mut BTreeMap<Vec<u8>, Vec<u8>>,
        b: &Files,
        label: &str,
        other: &str,
    ) {
        if dm.is_empty() {
            return;
        }
        let adds: Vec<Vec<u8>> =
            slots.iter().filter(|(p, s)| s.v[side].is_some() && !b.contains_key(*p)).map(|x| x.0.clone()).collect();
        for p in adds {
            let Some((n, od, nd)) = dirs::relocate(&p, dm) else { continue };
            // Both sides renaming the directory, or renaming into each other, is left alone.
            if own.contains_key(&od) || own.values().any(|t| *t == nd) && own.contains_key(&nd) {
                continue;
            }
            if n == p || slots.get(&n).is_some_and(|s| s.v.iter().any(Option::is_some)) {
                continue;
            }
            let f = slots.get_mut(&p).and_then(|s| s.v[side].take());
            self.clear(slots, &p, &[]);
            let s = slots.entry(n.clone()).or_default();
            s.v[side] = f;
            s.forced = true;
            let show = |x: &[u8]| String::from_utf8_lossy(x).into_owned();
            let msg = match ren.remove(&p) {
                Some(old) => {
                    ren.insert(n.clone(), old.clone());
                    format!(
                        "CONFLICT (file location): {} renamed to {} in {}, inside a directory that was renamed in {}, suggesting it should perhaps be moved to {}.",
                        show(&old), show(&p), label, other, show(&n)
                    )
                }
                None => format!(
                    "CONFLICT (file location): {} added in {} inside a directory that was renamed in {}, suggesting it should perhaps be moved to {}.",
                    show(&p), label, other, show(&n)
                ),
            };
            self.say(&n, msg);
        }
    }

    /// A rename on one side only.
    fn one_side(
        &mut self,
        slots: &mut BTreeMap<Vec<u8>, Slot>,
        src: &[u8],
        dst: &[u8],
        side: usize,
        bf: (u32, Oid),
    ) -> Result<()> {
        let other = 3 - side;
        let at_src = slots.get(src).and_then(|s| s.v[other]);
        let mine = slots.get(dst).and_then(|s| s.v[side]);
        let occupied = slots.get(dst).and_then(|s| s.v[other]);
        let show = |x: &[u8]| String::from_utf8_lossy(x).into_owned();
        // The source path may have been reused by a new file on the renaming side.
        self.clear(slots, src, &[0]);
        let label = |i: usize| if i == 1 { &self.labels.ours } else { &self.labels.theirs };
        let Some(theirs) = at_src else {
            let msg = format!(
                "CONFLICT (rename/delete): {} renamed to {} in {}, but deleted in {}.",
                show(src), show(dst), label(side), label(other)
            );
            let s = slots.entry(dst.to_vec()).or_default();
            s.v[0] = Some(bf);
            s.from[0] = Some(src.to_vec());
            if occupied.is_none() {
                s.forced = true;
                self.say(dst, msg);
            } else {
                s.v[0] = None;
                self.say(dst, msg);
            }
            return Ok(());
        };
        self.clear(slots, src, &[other]);
        if occupied.is_some() {
            // rename/add or rename/rename(2to1): merge first, then collide.
            let mut v = [Some(bf), None, None];
            v[side] = mine;
            v[other] = Some(theirs);
            let mut from = [Some(src.to_vec()), None, None];
            from[side] = Some(dst.to_vec());
            from[other] = Some(src.to_vec());
            let (f, _) = self.content(dst, &v, &from, 1)?;
            let slot = slots.entry(dst.to_vec()).or_default();
            slot.v[side] = f;
            slot.v[0] = None;
            return Ok(());
        }
        let s = slots.entry(dst.to_vec()).or_default();
        s.v[0] = Some(bf);
        s.v[other] = Some(theirs);
        s.from[0] = Some(src.to_vec());
        s.from[other] = Some(src.to_vec());
        Ok(())
    }

    /// Both sides renamed the same file differently.
    fn one_to_two(&mut self, slots: &mut BTreeMap<Vec<u8>, Slot>, src: &[u8], n1: &[u8], n2: &[u8], bf: (u32, Oid)) -> Result<()> {
        let show = |x: &[u8]| String::from_utf8_lossy(x).into_owned();
        let f1 = slots.get(n1).and_then(|s| s.v[1]);
        let f2 = slots.get(n2).and_then(|s| s.v[2]);
        let from = [Some(src.to_vec()), Some(n1.to_vec()), Some(n2.to_vec())];
        let (merged, _) = self.content(n1, &[Some(bf), f1, f2], &from, 0)?;
        self.clear(slots, src, &[0]);
        let msg = format!(
            "CONFLICT (rename/rename): {} renamed to {} in {} and to {} in {}.",
            show(src), show(n1), self.labels.ours, show(n2), self.labels.theirs
        );
        self.say(src, msg);
        if self.depth > 0 {
            // A virtual base keeps the original name.
            for p in [n1, n2] {
                self.clear(slots, p, &[1, 2]);
            }
            if let Some(m) = merged {
                self.out.insert(src.to_vec(), m);
            }
            return Ok(());
        }
        self.conflicts.entry(src.to_vec()).or_default().push((1, bf.0, bf.1));
        for (p, stage, f) in [(n1, 1usize, f1), (n2, 2, f2)] {
            let other = 3 - stage;
            if slots.get(p).is_some_and(|s| s.v[other].is_some()) {
                // The destination is also used by the other side: add/add there.
                if let Some(s) = slots.get_mut(p) {
                    s.v[stage] = merged;
                }
                continue;
            }
            self.clear(slots, p, &[stage]);
            if let (Some(_), Some(m)) = (f, merged) {
                self.conflicts.entry(p.to_vec()).or_default().push((stage as u8 + 1, m.0, m.1));
                self.out.insert(p.to_vec(), m);
            }
        }
        Ok(())
    }

    fn process_all(&mut self, slots: BTreeMap<Vec<u8>, Slot>) -> Result<()> {
        let mut later: Vec<(Vec<u8>, Slot)> = Vec::new();
        for (p, s) in slots {
            // Files that may collide with a directory wait until the rest is known.
            later.push((p, s));
        }
        // Deepest paths first, so directories exist before files at their name.
        later.sort_by(|a, b| b.0.cmp(&a.0));
        for (p, s) in later {
            self.process(&p, s)?;
        }
        Ok(())
    }

    fn dir_exists(&self, p: &[u8]) -> bool {
        let mut d = p.to_vec();
        d.push(b'/');
        self.out.range(d.clone()..).next().is_some_and(|(k, _)| k.starts_with(&d))
    }

    fn unique(&self, p: &[u8], label: &str) -> Vec<u8> {
        let mut base = p.to_vec();
        base.push(b'~');
        base.extend(label.bytes().map(|c| if c == b'/' { b'_' } else { c }));
        let mut n = base.clone();
        let mut k = 0;
        while self.out.contains_key(&n) || self.dir_exists(&n) {
            n = base.clone();
            n.extend_from_slice(format!("_{}", k).as_bytes());
            k += 1;
        }
        n
    }

    /// Store a result, moving it aside when a directory occupies the name.
    fn put(&mut self, p: &[u8], f: (u32, Oid), side: usize, stages: Option<Stages>) {
        if self.dir_exists(p) {
            let label = if side == 2 { self.labels.theirs.clone() } else { self.labels.ours.clone() };
            let n = self.unique(p, &label);
            if self.depth == 0 {
                self.say(p, format!(
                    "CONFLICT (file/directory): directory in the way of {} from {}; moving it to {} instead.",
                    String::from_utf8_lossy(p), label, String::from_utf8_lossy(&n)
                ));
            }
            let st = stages.unwrap_or_else(|| vec![(side as u8 + 1, f.0, f.1)]);
            self.conflicts.insert(n.clone(), st);
            self.out.insert(n, f);
            return;
        }
        if let Some(st) = stages {
            self.conflicts.entry(p.to_vec()).or_default().extend(st);
        }
        self.out.insert(p.to_vec(), f);
    }

    fn process(&mut self, p: &[u8], s: Slot) -> Result<()> {
        let [b, a, t] = s.v;
        let stages = |v: &[File; 3]| -> Stages {
            v.iter().enumerate().filter_map(|(i, f)| f.map(|f| (i as u8 + 1, f.0, f.1))).collect()
        };
        let show = String::from_utf8_lossy(p).into_owned();
        // A relocated file keeps a conflict mark even when its content is settled.
        let trivial = if a == t {
            Some((a, 1))
        } else if b == a {
            Some((t, 2))
        } else if b == t {
            Some((a, 1))
        } else {
            None
        };
        let renamed_delete = s.forced && b.is_some();
        if let (Some((r, side)), false) = (trivial, renamed_delete) {
            if let Some(f) = r {
                let st = s.forced.then(|| stages(&s.v));
                self.put(p, f, side, st);
            }
            return Ok(());
        }
        match (a, t) {
            (Some(x), Some(y)) => {
                let same_type = x.0 & 0o170000 == y.0 & 0o170000;
                if !same_type {
                    return self.distinct(p, b, x, y);
                }
                let (f, clean) = self.content(p, &s.v, &s.from, 0)?;
                let Some(f) = f else { return Ok(()) };
                if !clean {
                    let kind = match (b.is_some(), f.0) {
                        (_, MODE_GITLINK) => "submodule",
                        (true, _) => "content",
                        (false, _) => "add/add",
                    };
                    self.say(p, format!("CONFLICT ({}): Merge conflict in {}", kind, show));
                }
                let st = (!clean || s.forced).then(|| stages(&s.v));
                self.put(p, f, 1, st);
            }
            (None, None) => {}
            (x, y) => {
                let side = if x.is_some() { 1 } else { 2 };
                let Some(f) = x.or(y) else { return Ok(()) };
                let (ml, dl) = if side == 1 {
                    (&self.labels.ours, &self.labels.theirs)
                } else {
                    (&self.labels.theirs, &self.labels.ours)
                };
                if !s.forced {
                    let msg = format!(
                        "CONFLICT (modify/delete): {} deleted in {} and modified in {}.  Version {} of {} left in tree.",
                        show, dl, ml, ml, show
                    );
                    self.say(p, msg);
                }
                let keep = if self.depth > 0 { b.unwrap_or(f) } else { f };
                self.put(p, keep, side, Some(stages(&s.v)));
            }
        }
        Ok(())
    }

    /// The two sides have different object types at one path.
    fn distinct(&mut self, p: &[u8], b: File, x: (u32, Oid), y: (u32, Oid)) -> Result<()> {
        let reg = |m: u32| m & 0o170000 == 0o100000;
        let (rename_a, rename_b) = match (reg(x.0), reg(y.0)) {
            (true, false) => (true, false),
            (false, true) => (false, true),
            _ => (true, true),
        };
        let show = String::from_utf8_lossy(p).into_owned();
        let what = if rename_a && rename_b { "renamed both of them" } else { "renamed one of them" };
        let msg = format!(
            "CONFLICT (distinct types): {} had different types on each side; {} so each can be recorded somewhere.",
            show, what
        );
        self.say(p, msg);
        let same = |f: File, o: (u32, Oid)| f.filter(|f| f.0 & 0o170000 == o.0 & 0o170000);
        for (f, stage, ren) in [(x, 2u8, rename_a), (y, 3, rename_b)] {
            let label = if stage == 2 { self.labels.ours.clone() } else { self.labels.theirs.clone() };
            let path = if ren { self.unique(p, &label) } else { p.to_vec() };
            let mut st = Vec::new();
            if let Some(o) = same(b, f) {
                st.push((1, o.0, o.1));
            }
            st.push((stage, f.0, f.1));
            self.conflicts.insert(path.clone(), st);
            self.out.insert(path, f);
        }
        Ok(())
    }

    /// Merge the content and mode of one path. Returns (result, clean).
    fn content(&mut self, p: &[u8], v: &[File; 3], from: &[Option<Vec<u8>>; 3], extra: usize) -> Result<(File, bool)> {
        let [b, Some(a), Some(t)] = *v else {
            return Ok((v[1].or(v[2]), true));
        };
        let mut clean = true;
        // Mode: the side that changed it wins.
        let mode = if a.0 == t.0 || b.is_some_and(|b| b.0 == t.0) {
            a.0
        } else if b.is_some_and(|b| b.0 == a.0) {
            t.0
        } else {
            clean = false;
            a.0
        };
        if a.1 == t.1 {
            return Ok((Some((mode, a.1)), clean));
        }
        let typ = |f: (u32, Oid)| f.0 & 0o170000;
        let base = b.filter(|b| typ(*b) == typ(a));
        if base.is_some_and(|b| b.1 == a.1) {
            return Ok((Some((mode, t.1)), clean));
        }
        if base.is_some_and(|b| b.1 == t.1) {
            return Ok((Some((mode, a.1)), clean));
        }
        if a.0 == MODE_LINK || a.0 == MODE_GITLINK {
            let pick = match (self.depth, self.cfg.favor, base) {
                (1.., _, Some(b)) => b.1,
                (0, Favor::Theirs, _) => return Ok((Some((mode, t.1)), true)),
                (0, Favor::Ours, _) => return Ok((Some((mode, a.1)), true)),
                _ => a.1,
            };
            return Ok((Some((mode, pick)), false));
        }
        let empty = std::rc::Rc::new(Vec::new());
        let d0 = match base {
            Some(b) => self.repo.odb.blob(&b.1)?,
            None => empty,
        };
        let (d1, d2) = (self.repo.odb.blob(&a.1)?, self.repo.odb.blob(&t.1)?);
        let show = String::from_utf8_lossy(p).into_owned();
        let attrs = crate::wt::attr::Attrs::new(self.repo)?.all(p);
        let driver = attrs.get("merge").cloned();
        use crate::wt::attr::Value;
        let binary = [&d0, &d1, &d2].iter().any(|d| is_binary(d)) || driver == Some(Value::Unset);
        let union = matches!(&driver, Some(Value::Str(s)) if s == "union");
        self.say(p, format!("Auto-merging {}", show));
        if binary {
            let pick = match (self.depth, self.cfg.favor) {
                (1.., _) => match base {
                    Some(b) => b.1,
                    None => self.repo.odb.write(crate::object::Kind::Blob, b"")?,
                },
                (_, Favor::Ours) => return Ok((Some((mode, a.1)), clean)),
                (_, Favor::Theirs) => return Ok((Some((mode, t.1)), clean)),
                _ => a.1,
            };
            let msg = format!(
                "warning: Cannot merge binary files: {} ({} vs. {})",
                show, self.labels.ours, self.labels.theirs
            );
            self.say(p, msg);
            return Ok((Some((mode, pick)), false));
        }
        // Labels carry the path when the versions come from different names.
        let name = |i: usize| from[i].as_deref().unwrap_or(p);
        let tag = |l: &str, i: usize| {
            if name(0) == name(1) && name(1) == name(2) {
                l.to_string()
            } else {
                format!("{}:{}", l, String::from_utf8_lossy(name(i)))
            }
        };
        let size = match attrs.get("conflict-marker-size") {
            Some(Value::Str(s)) => s.parse().unwrap_or(7),
            _ => 7,
        };
        let o = MergeOpts {
            style: self.cfg.style,
            favor: if union { Favor::Union } else if self.depth > 0 { Favor::None } else { self.cfg.favor },
            marker: size + 2 * self.depth + extra,
            ours: &tag(&self.labels.ours, 1),
            base: &tag(&self.labels.base, 0),
            theirs: &tag(&self.labels.theirs, 2),
            algo: Algorithm::Histogram,
        };
        let (text, n) = text::merge(&d0, &d1, &d2, &o);
        let oid = self.repo.odb.write(crate::object::Kind::Blob, &text)?;
        Ok((Some((mode, oid)), clean && n == 0))
    }
}
