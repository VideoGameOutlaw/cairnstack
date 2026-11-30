//! Enumerating the objects a transfer or repack needs.

use crate::bail;
use crate::error::Result;
use crate::hash::Oid;
use crate::object::{Kind, MODE_GITLINK};
use crate::odb::packer::Item;
use crate::repo::Repo;
use crate::walk::{History, RevWalk};
use std::collections::HashSet;

/// Longest path followed into trees, so hostile nesting cannot exhaust the stack.
pub const MAX_PATH: usize = 8192;

/// Partial clone filters.
#[derive(Clone, Debug, PartialEq)]
pub enum Filter {
    BlobNone,
    BlobLimit(usize),
    TreeDepth(usize),
}

impl Filter {
    pub fn parse(s: &str) -> Result<Filter> {
        if s == "blob:none" {
            return Ok(Filter::BlobNone);
        }
        if let Some(n) = s.strip_prefix("blob:limit=").and_then(crate::config::parse_int) {
            return Ok(Filter::BlobLimit(n.max(0) as usize));
        }
        if let Some(n) = s.strip_prefix("tree:").and_then(|n| n.parse().ok()) {
            return Ok(Filter::TreeDepth(n));
        }
        bail!("invalid filter-spec '{}'", s)
    }
}

#[derive(Default)]
pub struct Request {
    pub wants: Vec<Oid>,
    pub haves: Vec<Oid>,
    pub filter: Option<Filter>,
    /// Commits whose parents are cut off.
    pub shallow: HashSet<Oid>,
    /// Commits the receiver has without their parents.
    pub client_shallow: HashSet<Oid>,
}

/// Objects to send, and objects the receiver surely has (for thin packs).
pub fn collect(repo: &Repo, r: &Request) -> Result<(Vec<Item>, Vec<Item>)> {
    let mut seen: HashSet<Oid> = HashSet::new();
    let mut out: Vec<Item> = Vec::new();
    let mut bases: Vec<Item> = Vec::new();
    let mut w = RevWalk::new(repo);
    let mut trees: Vec<Oid> = Vec::new();
    let mut roots: Vec<(Oid, Kind)> = Vec::new();
    for h in &r.haves {
        // Unknown haves are simply not common.
        if let Ok(c) = crate::rev::peel(repo, h, Some(Kind::Commit)) {
            w.hide(c);
        }
    }
    let mut commit_tips = Vec::new();
    for t in &r.wants {
        let mut o = *t;
        loop {
            let (k, _) = repo.odb.header(&o)?;
            match k {
                Kind::Tag => {
                    if seen.insert(o) {
                        out.push(Item { oid: o, kind: k, name: vec![] });
                    }
                    o = repo.odb.tag(&o)?.object;
                }
                Kind::Commit => {
                    commit_tips.push(o);
                    break;
                }
                k => {
                    roots.push((o, k));
                    break;
                }
            }
        }
    }
    let commits: Vec<Oid> = if r.shallow.is_empty() && r.client_shallow.is_empty() {
        for c in commit_tips {
            w.push(c);
        }
        w.run()?
    } else {
        shallow_walk(repo, r, &commit_tips)?
    };
    let hist = History::new(repo);
    let send: HashSet<Oid> = commits.iter().copied().collect();
    // Trees of the boundary and of the haves are on the other side already.
    let mut edge: HashSet<Oid> = r.haves.iter().filter_map(|h| crate::rev::peel(repo, h, Some(Kind::Commit)).ok()).collect();
    if !r.haves.is_empty() {
        for c in &commits {
            if r.shallow.contains(c) {
                continue;
            }
            edge.extend(hist.info(c)?.parents.iter().filter(|p| !send.contains(p)));
        }
    }
    let mut theirs: HashSet<Oid> = HashSet::new();
    for c in edge {
        if let Ok(i) = hist.info(&c) {
            mark(repo, &i.tree, &mut Vec::new(), &mut theirs, &mut bases)?;
        }
    }
    seen.extend(theirs);
    for c in &commits {
        if seen.insert(*c) {
            out.push(Item { oid: *c, kind: Kind::Commit, name: vec![] });
        }
        trees.push(hist.info(c)?.tree);
    }
    for t in trees {
        tree(repo, &t, &mut Vec::new(), 1, &r.filter, &mut seen, &mut out)?;
    }
    for (o, k) in roots {
        match k {
            Kind::Tree => tree(repo, &o, &mut Vec::new(), 0, &None, &mut seen, &mut out)?,
            _ => {
                if seen.insert(o) {
                    out.push(Item { oid: o, kind: k, name: vec![] });
                }
            }
        }
    }
    // Stable pack order: commits, tags, trees, blobs.
    let rank = |k: Kind| match k {
        Kind::Commit => 0,
        Kind::Tag => 1,
        Kind::Tree => 2,
        Kind::Blob => 3,
    };
    out.sort_by_key(|i| rank(i.kind));
    Ok((out, bases))
}

/// Commits reachable from tips without crossing shallow boundaries or haves.
fn shallow_walk(repo: &Repo, r: &Request, tips: &[Oid]) -> Result<Vec<Oid>> {
    let h = History::new(repo);
    // What the client has: ancestors of haves, cut at its own shallow commits.
    let mut have: HashSet<Oid> = HashSet::new();
    let mut st: Vec<Oid> = r.haves.iter().filter_map(|h| crate::rev::peel(repo, h, Some(Kind::Commit)).ok()).collect();
    while let Some(c) = st.pop() {
        if have.insert(c) && !r.client_shallow.contains(&c) {
            st.extend(h.info(&c)?.parents.iter().copied());
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut st: Vec<Oid> = tips.to_vec();
    let mut visited_have = HashSet::new();
    while let Some(c) = st.pop() {
        if have.contains(&c) {
            // Deepening: a shallow commit of the client that is no longer a
            // boundary needs its parents sent.
            if visited_have.insert(c) && !r.shallow.contains(&c) {
                st.extend(h.info(&c)?.parents.iter().copied());
            }
            continue;
        }
        if !seen.insert(c) {
            continue;
        }
        out.push(c);
        if !r.shallow.contains(&c) {
            st.extend(h.info(&c)?.parents.iter().copied());
        }
    }
    let mut timed = Vec::new();
    for c in out {
        timed.push((h.info(&c)?.time, c));
    }
    timed.sort_by(|a, b| b.cmp(a));
    Ok(timed.into_iter().map(|x| x.1).collect())
}

fn mark(repo: &Repo, t: &Oid, path: &mut Vec<u8>, seen: &mut HashSet<Oid>, bases: &mut Vec<Item>) -> Result<()> {
    if path.len() > MAX_PATH {
        bail!("tree nesting too deep");
    }
    if !repo.odb.has(t) || !seen.insert(*t) {
        return Ok(());
    }
    bases.push(Item { oid: *t, kind: Kind::Tree, name: path.clone() });
    for e in repo.odb.tree(t)? {
        let n = path.len();
        path.extend_from_slice(&e.name);
        if e.is_tree() {
            path.push(b'/');
            mark(repo, &e.oid, path, seen, bases)?;
        } else if e.mode != MODE_GITLINK && seen.insert(e.oid) && repo.odb.has(&e.oid) {
            bases.push(Item { oid: e.oid, kind: Kind::Blob, name: path.clone() });
        }
        path.truncate(n);
    }
    Ok(())
}

fn tree(repo: &Repo, t: &Oid, path: &mut Vec<u8>, depth: usize, f: &Option<Filter>, seen: &mut HashSet<Oid>, out: &mut Vec<Item>) -> Result<()> {
    if let Some(Filter::TreeDepth(d)) = f {
        if depth > *d {
            return Ok(());
        }
    }
    if path.len() > MAX_PATH {
        bail!("tree nesting too deep");
    }
    if !seen.insert(*t) {
        return Ok(());
    }
    out.push(Item { oid: *t, kind: Kind::Tree, name: path.clone() });
    for e in repo.odb.tree(t)? {
        let n = path.len();
        path.extend_from_slice(&e.name);
        if e.is_tree() {
            path.push(b'/');
            tree(repo, &e.oid, path, depth + 1, f, seen, out)?;
        } else if e.mode != MODE_GITLINK && !seen.contains(&e.oid) {
            let skip = match f {
                Some(Filter::BlobNone) => true,
                Some(Filter::BlobLimit(l)) => repo.odb.header(&e.oid)?.1 >= *l,
                Some(Filter::TreeDepth(d)) => depth + 1 > *d,
                None => false,
            };
            if !skip {
                seen.insert(e.oid);
                out.push(Item { oid: e.oid, kind: Kind::Blob, name: path.clone() });
            }
        }
        path.truncate(n);
    }
    Ok(())
}
