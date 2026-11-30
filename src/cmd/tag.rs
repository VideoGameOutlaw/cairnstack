//! tag, describe.

use super::{Cx, Opts};
use crate::bail;
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::object::{Kind, Tag};
use crate::refs::{valid_name, Update};
use crate::say;
use crate::walk::{History, RevWalk};
use std::collections::HashMap;

pub fn tag(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["a|annotate", "m|message=", "F|file=", "d|delete", "f|force", "l|list", "n?", "v|verify", "contains?", "points-at=", "format=", "sort="])?;
    let repo = cx.repo()?;
    let args = o.paths();
    if o.has("d") {
        let mut lines = Vec::new();
        for a in &args {
            let full = format!("refs/tags/{}", a);
            let Some(id) = repo.refs.id(&full)? else {
                return Err(Error::with_code(1, format!("tag '{}' not found.", a)));
            };
            repo.refs.transaction(vec![Update::delete(&full, Some(id))])?;
            lines.push(format!("Deleted tag '{}' (was {})", a, repo.abbrev(&id)));
        }
        for l in lines {
            say!(cx, "{}", l);
        }
        return Ok(0);
    }
    if args.is_empty() || o.has("l") || o.has("contains") || o.has("points-at") {
        let mut s = String::new();
        let h = History::new(repo);
        for (n, id) in repo.refs.list("refs/tags/")? {
            let short = n.trim_start_matches("refs/tags/");
            if !args.is_empty() && !args.iter().any(|a| crate::wt::wildmatch::wildmatch(a.as_bytes(), short.as_bytes(), 0)) {
                continue;
            }
            if let Some(c) = o.get("contains") {
                let c = crate::rev::parse_commit(repo, if c.is_empty() { "HEAD" } else { c })?;
                match crate::rev::peel(repo, &id, Some(Kind::Commit)) {
                    Ok(t) if h.is_ancestor(&c, &t)? => {}
                    _ => continue,
                }
            }
            if let Some(p) = o.get("points-at") {
                if crate::rev::peel(repo, &id, None)? != crate::rev::parse(repo, p)? {
                    continue;
                }
            }
            match (o.get("format"), o.has("n")) {
                (Some(f), _) => s.push_str(&super::plumbing::ref_format(repo, f, &n, &id)?),
                (None, true) => {
                    let ob = repo.odb.read(&id)?;
                    let msg = match ob.kind {
                        Kind::Tag => Tag::parse(&ob.data)?.message,
                        Kind::Commit => crate::object::Commit::parse(&ob.data)?.message,
                        _ => vec![],
                    };
                    s.push_str(&format!("{:15} {}", short, crate::object::subject_of(&msg)));
                }
                _ => s.push_str(short),
            }
            s.push('\n');
        }
        cx.print(&s)?;
        return Ok(0);
    }
    let name = &args[0];
    let full = format!("refs/tags/{}", name);
    if !valid_name(&full) || name.starts_with('-') {
        bail!("'{}' is not a valid tag name.", name);
    }
    let target = crate::rev::parse(repo, args.get(1).map_or("HEAD", String::as_str))?;
    let old = repo.refs.id(&full)?;
    if old.is_some() && !o.has("f") {
        bail!("tag '{}' already exists", name);
    }
    let mut id = target;
    if o.has("a") || o.has("m") || o.has("F") {
        let msg = match o.get("F") {
            Some(f) => String::from_utf8_lossy(&crate::fsx::read(std::path::Path::new(f))?).into_owned(),
            None if o.has("m") => o.all("m").join("\n\n"),
            None => super::commit::edit_message(repo, "")?,
        };
        let msg = super::commit::cleanup(&msg, false);
        if msg.is_empty() {
            bail!("no tag message?");
        }
        let t = Tag {
            object: target,
            kind: repo.odb.header(&target)?.0,
            name: name.as_bytes().to_vec(),
            tagger: repo.committer()?.format().into_bytes(),
            message: msg.into_bytes(),
        };
        id = repo.odb.write(Kind::Tag, &t.serialize())?;
    }
    repo.refs.transaction(vec![Update::set(&full, id, Some(old), None)])?;
    if let Some(prev) = old.filter(|p| *p != id) {
        let s = repo.abbrev(&prev);
        say!(cx, "Updated tag '{}' (was {})", name, s);
    }
    Ok(0)
}

pub fn describe(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["tags", "all", "long", "always", "abbrev=", "dirty?", "match=", "exact-match"])?;
    let repo = cx.repo()?;
    let id = crate::rev::parse_commit(repo, o.args.first().map_or("HEAD", String::as_str))?;
    let mut names: HashMap<Oid, (u8, String)> = HashMap::new();
    for (n, t) in repo.refs.list(if o.has("all") { "refs/" } else { "refs/tags/" })? {
        let annotated = repo.odb.header(&t)?.0 == Kind::Tag;
        if !annotated && !o.has("tags") && !o.has("all") {
            continue;
        }
        let Ok(c) = crate::rev::peel(repo, &t, Some(Kind::Commit)) else { continue };
        let short = if o.has("all") { n[5..].to_string() } else { n[10..].to_string() };
        if o.get("match").is_some_and(|m| !crate::wt::wildmatch::wildmatch(m.as_bytes(), short.as_bytes(), 0)) {
            continue;
        }
        let rank = annotated as u8 + (n.starts_with("refs/tags/") as u8);
        let e = names.entry(c).or_insert((rank, short.clone()));
        if rank > e.0 {
            *e = (rank, short);
        }
    }
    let abbrev: usize = o.get("abbrev").and_then(|a| a.parse().ok()).unwrap_or(repo.abbrev_len());
    let mut best: Option<(usize, Oid)> = None;
    if names.contains_key(&id) {
        best = Some((0, id));
    } else if !o.has("exact-match") {
        let mut w = RevWalk::new(repo);
        w.push(id);
        // Nearest candidate by number of commits not reachable from it.
        for c in w.run()?.into_iter().filter(|c| names.contains_key(c)).take(10) {
            let mut k = RevWalk::new(repo);
            k.push(id);
            k.hide(c);
            let n = k.run()?.len();
            if best.is_none_or(|b| n < b.0) {
                best = Some((n, c));
            }
        }
    }
    let mut s = match best {
        Some((0, c)) if !o.has("long") => names[&c].1.clone(),
        Some((_, c)) if abbrev == 0 => names[&c].1.clone(),
        Some((n, c)) => format!("{}-{}-g{}", names[&c].1, n, repo.odb.abbrev(&id, abbrev)),
        None if o.has("always") => repo.odb.abbrev(&id, abbrev),
        None => bail!("No names found, cannot describe anything."),
    };
    if let Some(d) = o.get("dirty") {
        let t = repo.odb.commit(&id)?.tree;
        if !super::difft::tree_vs_worktree(repo, &t, &|_, _| true)?.is_empty() {
            s.push_str(if d.is_empty() { "-dirty" } else { d });
        }
    }
    say!(cx, "{}", s);
    Ok(0)
}
