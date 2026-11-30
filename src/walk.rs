//! History traversal: cached commit facts, revision walks, merge bases.

use crate::error::Result;
use crate::fsx;
use crate::hash::Oid;
use crate::odb::commitgraph::CommitGraph;
use crate::repo::Repo;
use std::cell::{OnceCell, RefCell};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::rc::Rc;

/// What traversal needs to know about a commit.
#[derive(Debug)]
pub struct Info {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    pub time: i64,
    /// Generation from the commit-graph, when known.
    pub generation: Option<u64>,
}

pub struct History<'a> {
    pub repo: &'a Repo,
    cache: RefCell<HashMap<Oid, Rc<Info>>>,
    graph: OnceCell<Option<CommitGraph>>,
    shallow: OnceCell<HashSet<Oid>>,
}

/// Commits whose parents are intentionally absent.
pub fn shallow_set(repo: &Repo) -> HashSet<Oid> {
    let d = fsx::read_opt(&repo.common.join("shallow")).ok().flatten().unwrap_or_default();
    d.split(|&c| c == b'\n').filter_map(Oid::parse).collect()
}

impl<'a> History<'a> {
    pub fn new(repo: &'a Repo) -> History<'a> {
        History { repo, cache: RefCell::default(), graph: OnceCell::new(), shallow: OnceCell::new() }
    }

    pub fn graph(&self) -> Option<&CommitGraph> {
        self.graph
            .get_or_init(|| {
                if self.repo.config.get_bool("core.commitgraph") == Some(false) || !self.shallow().is_empty() {
                    return None;
                }
                CommitGraph::open(self.repo.odb.dir(), self.repo.algo).ok().flatten()
            })
            .as_ref()
    }

    pub fn shallow(&self) -> &HashSet<Oid> {
        self.shallow.get_or_init(|| shallow_set(self.repo))
    }

    pub fn info(&self, o: &Oid) -> Result<Rc<Info>> {
        if let Some(i) = self.cache.borrow().get(o) {
            return Ok(i.clone());
        }
        let from_graph = self.graph().and_then(|g| g.find(o).map(|p| g.info(p)));
        let i = match from_graph {
            Some(i) => Rc::new(i),
            None => {
                let c = self.repo.odb.commit(o)?;
                let parents = if self.shallow().contains(o) { vec![] } else { c.parents.clone() };
                Rc::new(Info { tree: c.tree, parents, time: c.commit_time(), generation: None })
            }
        };
        self.cache.borrow_mut().insert(*o, i.clone());
        Ok(i)
    }

    /// Best common ancestors, newest first.
    pub fn merge_bases(&self, a: &Oid, others: &[Oid]) -> Result<Vec<Oid>> {
        if others.contains(a) {
            return Ok(vec![*a]);
        }
        let mut res = self.paint(a, others)?;
        if res.len() > 1 {
            // Remove bases reachable from other bases.
            let mut keep = Vec::new();
            for (i, b) in res.iter().enumerate() {
                let rest: Vec<Oid> = res.iter().enumerate().filter(|(j, _)| *j != i).map(|x| *x.1).collect();
                let mut red = false;
                for r in &rest {
                    if self.is_ancestor(b, r)? {
                        red = true;
                        break;
                    }
                }
                if !red {
                    keep.push(*b);
                }
            }
            res = keep;
        }
        Ok(res)
    }

    /// Paint down to common ancestors.
    fn paint(&self, a: &Oid, others: &[Oid]) -> Result<Vec<Oid>> {
        const P1: u8 = 1;
        const P2: u8 = 2;
        const STALE: u8 = 4;
        const RESULT: u8 = 8;
        let mut flags: HashMap<Oid, u8> = HashMap::new();
        let mut q: BinaryHeap<(i64, std::cmp::Reverse<u64>, Oid)> = BinaryHeap::new();
        let mut n = 0u64;
        let mut put = |q: &mut BinaryHeap<_>, o: Oid, t: i64| {
            n += 1;
            q.push((t, std::cmp::Reverse(n), o));
        };
        flags.insert(*a, P1);
        put(&mut q, *a, self.info(a)?.time);
        for o in others {
            *flags.entry(*o).or_default() |= P2;
            put(&mut q, *o, self.info(o)?.time);
        }
        let mut res: Vec<Oid> = Vec::new();
        while q.iter().any(|e| flags[&e.2] & STALE == 0) {
            let Some((_, _, c)) = q.pop() else { break };
            let mut f = flags[&c] & (P1 | P2 | STALE);
            if f == P1 | P2 {
                let e = flags.entry(c).or_default();
                if *e & RESULT == 0 {
                    *e |= RESULT;
                    res.push(c);
                }
                f |= STALE;
            }
            for p in &self.info(&c)?.parents {
                let e = flags.entry(*p).or_default();
                if *e & f == f {
                    continue;
                }
                *e |= f;
                let t = self.info(p)?.time;
                put(&mut q, *p, t);
            }
        }
        res.retain(|o| flags[o] & STALE == 0);
        let mut timed: Vec<(i64, Oid)> = Vec::new();
        for o in res {
            timed.push((self.info(&o)?.time, o));
        }
        timed.sort_by(|x, y| y.0.cmp(&x.0));
        Ok(timed.into_iter().map(|x| x.1).collect())
    }

    /// Whether `anc` is reachable from `desc`.
    pub fn is_ancestor(&self, anc: &Oid, desc: &Oid) -> Result<bool> {
        let gen = self.info(anc)?.generation;
        let mut seen = HashSet::from([*desc]);
        let mut st = vec![*desc];
        while let Some(c) = st.pop() {
            if c == *anc {
                return Ok(true);
            }
            let i = self.info(&c)?;
            if let (Some(g), Some(h)) = (gen, i.generation) {
                if h <= g {
                    continue;
                }
            }
            st.extend(i.parents.iter().filter(|p| seen.insert(**p)));
        }
        Ok(false)
    }

    /// All ancestors of the tips, including themselves.
    pub fn ancestors(&self, tips: &[Oid]) -> Result<HashSet<Oid>> {
        let mut seen: HashSet<Oid> = tips.iter().copied().collect();
        let mut st: Vec<Oid> = seen.iter().copied().collect();
        while let Some(c) = st.pop() {
            st.extend(self.info(&c)?.parents.iter().filter(|p| seen.insert(**p)));
        }
        Ok(seen)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// Commit date, parents may precede other children.
    Date,
    /// Topological, following one line of history at a time.
    Topo,
    /// Topological, ties broken by commit date.
    TopoDate,
}

/// A configurable revision walk.
pub struct RevWalk<'a> {
    pub hist: History<'a>,
    tips: Vec<Oid>,
    hidden: Vec<Oid>,
    pub order: Order,
    pub reverse: bool,
    pub first_parent: bool,
}

impl<'a> RevWalk<'a> {
    pub fn new(repo: &'a Repo) -> RevWalk<'a> {
        RevWalk {
            hist: History::new(repo),
            tips: vec![],
            hidden: vec![],
            order: Order::Date,
            reverse: false,
            first_parent: false,
        }
    }
    pub fn push(&mut self, o: Oid) {
        self.tips.push(o);
    }
    pub fn tips(&self) -> &[Oid] {
        &self.tips
    }
    pub fn hide(&mut self, o: Oid) {
        self.hidden.push(o);
    }

    fn parents(&self, o: &Oid) -> Result<Vec<Oid>> {
        let mut p = self.hist.info(o)?.parents.clone();
        if self.first_parent {
            p.truncate(1);
        }
        Ok(p)
    }

    pub fn run(&mut self) -> Result<Vec<Oid>> {
        let mut v = self.limit(usize::MAX)?;
        if self.order != Order::Date {
            v = self.topo(v)?;
        }
        if self.reverse {
            v.reverse();
        }
        Ok(v)
    }

    /// Like `run` but may stop early once `n` commits are known.
    pub fn run_max(&mut self, n: usize) -> Result<Vec<Oid>> {
        if self.order == Order::Date && !self.reverse && self.hidden.is_empty() {
            return self.limit(n);
        }
        let mut v = self.run()?;
        v.truncate(n);
        Ok(v)
    }

    /// Date-ordered walk with exclusion.
    fn limit(&self, max: usize) -> Result<Vec<Oid>> {
        let mut n = 0u64;
        let mut q: BinaryHeap<(i64, std::cmp::Reverse<u64>, Oid)> = BinaryHeap::new();
        // Presence means seen; true means uninteresting.
        let mut state: HashMap<Oid, bool> = HashMap::new();
        let mut live = 0usize;
        for (list, hide) in [(&self.hidden, true), (&self.tips, false)] {
            for o in list {
                match state.get(o) {
                    Some(_) => {}
                    None => {
                        state.insert(*o, hide);
                        n += 1;
                        q.push((self.hist.info(o)?.time, std::cmp::Reverse(n), *o));
                        live += !hide as usize;
                    }
                }
            }
        }
        let mut queued: HashSet<Oid> = q.iter().map(|e| e.2).collect();
        let mut out: Vec<Oid> = Vec::new();
        let mut oldest = i64::MAX;
        let mut slop = 5;
        while let Some(&(t, _, c)) = q.peek() {
            if live == 0 && (self.hidden.is_empty() || t < oldest) {
                // Keep going a little to survive small clock skew.
                slop -= 1;
                if slop < 0 || out.is_empty() {
                    break;
                }
            } else {
                slop = 5;
            }
            q.pop();
            queued.remove(&c);
            let dead = state[&c];
            if !dead {
                live -= 1;
                out.push(c);
                oldest = oldest.min(t);
                if out.len() >= max {
                    break;
                }
            }
            let parents = if dead { self.hist.info(&c)?.parents.clone() } else { self.parents(&c)? };
            for p in parents {
                match state.get(&p).copied() {
                    None => {
                        let time = match self.hist.info(&p) {
                            Ok(i) => i.time,
                            // Hidden history may be absent locally.
                            Err(_) if dead => continue,
                            Err(e) => return Err(e),
                        };
                        state.insert(p, dead);
                        n += 1;
                        q.push((time, std::cmp::Reverse(n), p));
                        queued.insert(p);
                        live += !dead as usize;
                    }
                    Some(false) if dead => {
                        // Propagate to everything already seen below.
                        let mut st = vec![p];
                        while let Some(x) = st.pop() {
                            if state.get(&x) != Some(&false) {
                                continue;
                            }
                            state.insert(x, true);
                            if queued.contains(&x) {
                                live -= 1;
                            } else {
                                st.extend(self.hist.info(&x)?.parents.iter().copied());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        out.retain(|o| !state[o]);
        Ok(out)
    }

    /// Git's topological sort: children before parents.
    fn topo(&self, list: Vec<Oid>) -> Result<Vec<Oid>> {
        let set: HashSet<Oid> = list.iter().copied().collect();
        let mut indeg: HashMap<Oid, usize> = HashMap::new();
        let mut parents: HashMap<Oid, Vec<Oid>> = HashMap::new();
        for c in &list {
            let p: Vec<Oid> = self.parents(c)?.into_iter().filter(|p| set.contains(p)).collect();
            for x in &p {
                *indeg.entry(*x).or_default() += 1;
            }
            parents.insert(*c, p);
        }
        let tips: Vec<Oid> = list.iter().filter(|c| !indeg.contains_key(*c)).copied().collect();
        let mut out = Vec::with_capacity(list.len());
        if self.order == Order::Topo {
            let mut st: Vec<Oid> = tips.into_iter().rev().collect();
            while let Some(c) = st.pop() {
                out.push(c);
                for p in &parents[&c] {
                    if let Some(d) = indeg.get_mut(p) {
                        *d -= 1;
                        if *d == 0 {
                            st.push(*p);
                        }
                    }
                }
            }
        } else {
            let mut q = BinaryHeap::new();
            let mut n = 0u64;
            for t in tips {
                n += 1;
                q.push((self.hist.info(&t)?.time, std::cmp::Reverse(n), t));
            }
            while let Some((_, _, c)) = q.pop() {
                out.push(c);
                for p in &parents[&c] {
                    if let Some(d) = indeg.get_mut(p) {
                        *d -= 1;
                        if *d == 0 {
                            n += 1;
                            q.push((self.hist.info(p)?.time, std::cmp::Reverse(n), *p));
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Parsed revision arguments.
#[derive(Default, Debug, Clone)]
pub struct RevArgs {
    pub tips: Vec<Oid>,
    pub hidden: Vec<Oid>,
}

impl RevArgs {
    /// Add one argument; false when it is not a revision.
    pub fn add(&mut self, repo: &Repo, a: &str) -> Result<bool> {
        let c = |s: &str| -> Result<Option<Oid>> {
            match crate::rev::try_parse(repo, if s.is_empty() { "HEAD" } else { s })? {
                Some(o) => Ok(Some(crate::rev::peel(repo, &o, Some(crate::object::Kind::Commit))?)),
                None => Ok(None),
            }
        };
        if let Some((a, b)) = a.split_once("...") {
            let (Some(x), Some(y)) = (c(a)?, c(b)?) else { return Ok(false) };
            self.hidden.extend(History::new(repo).merge_bases(&x, &[y])?);
            self.tips.extend([x, y]);
            return Ok(true);
        }
        if let Some((a, b)) = a.split_once("..") {
            let (Some(x), Some(y)) = (c(a)?, c(b)?) else { return Ok(false) };
            self.hidden.push(x);
            self.tips.push(y);
            return Ok(true);
        }
        if let Some(x) = a.strip_prefix('^') {
            let Some(x) = c(x)? else { return Ok(false) };
            self.hidden.push(x);
            return Ok(true);
        }
        match c(a)? {
            Some(x) => {
                self.tips.push(x);
                Ok(true)
            }
            None => Ok(false),
        }
    }
    pub fn add_refs(&mut self, repo: &Repo, prefix: &str) -> Result<()> {
        for (_, o) in repo.refs.list(prefix)? {
            if let Ok(c) = crate::rev::peel(repo, &o, Some(crate::object::Kind::Commit)) {
                self.tips.push(c);
            }
        }
        Ok(())
    }
}
