//! upload-pack: the protocol v2 server side of fetch.

use super::pkt::{self, Pkt};
use crate::bail;
use crate::error::Result;
use crate::hash::Oid;
use crate::objects::{collect, Filter, Request};
use crate::odb::bitmap::BitmapIndex;
use crate::odb::packer::{self, Item, PackOpts};
use crate::refs::RefVal;
use crate::repo::Repo;
use crate::walk::History;
use std::collections::HashSet;
use std::io::{Read, Write};

pub fn advertise(repo: &Repo, w: &mut dyn Write) -> Result<()> {
    pkt::line(w, "version 2")?;
    pkt::line(w, concat!("agent=cairn/", env!("CARGO_PKG_VERSION")))?;
    pkt::line(w, "ls-refs=unborn")?;
    pkt::line(w, "fetch=shallow filter")?;
    pkt::line(w, "server-option")?;
    pkt::line(w, &format!("object-format={}", repo.algo.name()))?;
    pkt::flush(w)
}

/// Serve commands until the client stops. Stateless serves exactly one.
pub fn serve(repo: &Repo, r: &mut dyn Read, w: &mut dyn Write, stateless: bool) -> Result<()> {
    loop {
        let cmd = match pkt::read(r)? {
            Pkt::Eof | Pkt::Flush => return Ok(()),
            p @ Pkt::Data(_) => p.text().unwrap_or_default(),
            _ => bail!("protocol error: expected a command"),
        };
        let Some(cmd) = cmd.strip_prefix("command=").map(str::to_string) else { bail!("protocol error: expected a command") };
        let mut args = Vec::new();
        let mut in_args = false;
        loop {
            match pkt::read(r)? {
                Pkt::Flush => break,
                Pkt::Delim => in_args = true,
                p @ Pkt::Data(_) => {
                    let t = p.text().unwrap_or_default();
                    if in_args {
                        args.push(t);
                    } else if let Some(f) = t.strip_prefix("object-format=") {
                        if f != repo.algo.name() {
                            pkt::write(w, b"ERR mismatched object format")?;
                            bail!("mismatched object format");
                        }
                    }
                }
                _ => bail!("the remote end hung up unexpectedly"),
            }
        }
        match cmd.as_str() {
            "ls-refs" => ls_refs(repo, &args, w)?,
            "fetch" => {
                if let Err(e) = fetch(repo, &args, w) {
                    pkt::write(w, format!("ERR {}", e.msg).as_bytes())?;
                    w.flush()?;
                    return Err(e);
                }
            }
            c => {
                pkt::write(w, format!("ERR unknown command {}", c).as_bytes())?;
                bail!("unknown command {}", c);
            }
        }
        w.flush()?;
        if stateless {
            return Ok(());
        }
    }
}

fn ls_refs(repo: &Repo, args: &[String], w: &mut dyn Write) -> Result<()> {
    let has = |s: &str| args.iter().any(|a| a == s);
    let pre: Vec<&str> = args.iter().filter_map(|a| a.strip_prefix("ref-prefix ")).collect();
    let mut all = vec![("HEAD".to_string(), repo.refs.read("HEAD")?)];
    for (n, v) in repo.refs.list_raw("refs/")? {
        all.push((n, Some(v)));
    }
    for (n, v) in all {
        if !pre.is_empty() && !pre.iter().any(|p| n.starts_with(p)) {
            continue;
        }
        let id = repo.refs.id(&n)?;
        let mut l = match id {
            Some(o) => format!("{} {}", o, n),
            None if n == "HEAD" && has("unborn") => format!("unborn {}", n),
            None => continue,
        };
        if let (Some(RefVal::Sym(t)), true) = (&v, has("symrefs")) {
            l.push_str(&format!(" symref-target:{}", t));
        }
        if let (Some(o), true) = (id, has("peel")) {
            let p = crate::rev::peel(repo, &o, None)?;
            if p != o {
                l.push_str(&format!(" peeled:{}", p));
            }
        }
        pkt::line(w, &l)?;
    }
    pkt::flush(w)
}

/// Commits exactly `depth` steps from the wants (1 is the wants themselves).
fn boundary(h: &History, wants: &[Oid], depth: u32) -> Result<HashSet<Oid>> {
    let mut cur: Vec<Oid> = wants.to_vec();
    let mut seen: HashSet<Oid> = cur.iter().copied().collect();
    for _ in 1..depth {
        let mut next = Vec::new();
        for c in &cur {
            next.extend(h.info(c)?.parents.iter().filter(|p| seen.insert(**p)));
        }
        if next.is_empty() {
            return Ok(HashSet::new());
        }
        cur = next;
    }
    let mut out = HashSet::new();
    for c in cur {
        if !h.info(&c)?.parents.is_empty() {
            out.insert(c);
        }
    }
    Ok(out)
}

fn fetch(repo: &Repo, args: &[String], w: &mut dyn Write) -> Result<()> {
    let mut req = Request::default();
    let (mut done, mut thin, mut ofs, mut depth) = (false, false, false, None);
    for a in args {
        match a.split_once(' ').unwrap_or((a, "")) {
            ("want", o) => {
                let o = Oid::parse_or_err(o)?;
                if !repo.odb.has(&o) {
                    bail!("upload-pack: not our ref {}", o);
                }
                req.wants.push(o);
            }
            ("have", o) => req.haves.push(Oid::parse_or_err(o)?),
            ("shallow", o) => {
                req.client_shallow.insert(Oid::parse_or_err(o)?);
            }
            ("deepen", n) => depth = Some(n.parse::<u32>().map_err(|_| crate::err!("invalid deepen: {}", n))?.max(1)),
            ("deepen-since" | "deepen-not" | "deepen-relative", _) => bail!("unsupported shallow request: {}", a),
            ("filter", f) => req.filter = Some(Filter::parse(f)?),
            ("done", _) => done = true,
            ("thin-pack", _) => thin = true,
            ("ofs-delta", _) => ofs = true,
            _ => {}
        }
    }
    if req.wants.is_empty() {
        return pkt::flush(w);
    }
    req.haves.retain(|o| repo.odb.has(o));
    let had_haves = args.iter().any(|a| a.starts_with("have "));
    if !done {
        pkt::line(w, "acknowledgments")?;
        if req.haves.is_empty() {
            pkt::line(w, "NAK")?;
        }
        for h in &req.haves {
            pkt::line(w, &format!("ACK {}", h))?;
        }
        if req.haves.is_empty() && had_haves {
            return pkt::flush(w);
        }
        pkt::line(w, "ready")?;
        pkt::delim(w)?;
    }
    let h = History::new(repo);
    let own = h.shallow().clone();
    if depth.is_some() || !own.is_empty() {
        let mut tips = Vec::new();
        for o in &req.wants {
            if let Ok(c) = crate::rev::peel(repo, o, Some(crate::object::Kind::Commit)) {
                tips.push(c);
            }
        }
        if let Some(d) = depth {
            req.shallow = boundary(&h, &tips, d)?;
        }
        req.shallow.extend(own);
        pkt::line(w, "shallow-info")?;
        let mut v: Vec<&Oid> = req.shallow.iter().filter(|o| !req.client_shallow.contains(o)).collect();
        v.sort();
        for o in v {
            pkt::line(w, &format!("shallow {}", o))?;
        }
        if depth.is_some() {
            for o in req.client_shallow.iter().filter(|o| !req.shallow.contains(o)) {
                // Only a commit we have can be deepened.
                if repo.odb.has(o) {
                    pkt::line(w, &format!("unshallow {}", o))?;
                }
            }
        }
        pkt::delim(w)?;
    }
    // Without an explicit deepen, the client's own boundaries stay in force.
    if depth.is_none() {
        req.shallow.extend(req.client_shallow.iter().copied());
    }
    let plain = req.shallow.is_empty() && req.client_shallow.is_empty() && req.filter.is_none() && req.haves.is_empty();
    let fast = if plain { bitmap_items(repo, &req.wants) } else { None };
    let (items, bases) = match fast {
        Some(i) => (i, vec![]),
        None => collect(repo, &req)?,
    };
    let b = packer::build(
        &repo.odb,
        items,
        &PackOpts { ofs, bases: if thin { bases } else { vec![] }, level: 1, ..Default::default() },
    )?;
    pkt::line(w, "packfile")?;
    pkt::band(w, 1, &b.data)?;
    pkt::flush(w)
}

/// Full-clone object list straight from a reachability bitmap.
fn bitmap_items(repo: &Repo, wants: &[Oid]) -> Option<Vec<Item>> {
    let ix = BitmapIndex::open(repo)?;
    let mut tips = Vec::new();
    for o in wants {
        // Annotated tags fall back to the walk.
        if repo.odb.header(o).ok()?.0 != crate::object::Kind::Commit {
            return None;
        }
        tips.push(*o);
    }
    let v = ix.objects(repo, &tips, &[])?;
    Some(v.into_iter().map(|(oid, kind)| Item { oid, kind, name: vec![] }).collect())
}
