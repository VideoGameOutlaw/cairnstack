//! stash: work in progress saved as commits on refs/stash.

use super::commit::write_commit;
use super::merge::abort_to_head;
use super::{Cx, Opts, Pathspec};
use crate::bail;
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::index::{Entry, Index};
use crate::merge::ort::{merge_trees, Config, Labels};
use crate::refs::Update;
use crate::repo::Repo;
use crate::say;
use crate::wt::attr::Attrs;
use crate::wt::status::{diff_files, diff_index, refresh, untracked, Untracked};

const REF: &str = "refs/stash";

pub fn stash(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let (sub, rest): (&str, &[String]) = match argv.first().map(String::as_str) {
        Some(s @ ("push" | "save" | "list" | "show" | "apply" | "pop" | "drop" | "clear" | "branch" | "create")) => (s, &argv[1..]),
        _ => ("push", argv),
    };
    let o = Opts::parse(rest, &["m|message=", "u|include-untracked", "k|keep-index", "no-keep-index", "index", "q|quiet", "a|all", "p|patch", "stat", "S|staged"])?;
    match sub {
        "push" | "save" | "create" => push(cx, &o, sub),
        "list" => {
            let repo = cx.repo()?;
            let log = repo.refs.log(REF)?;
            let mut s = String::new();
            for (n, e) in log.iter().rev().enumerate() {
                s.push_str(&format!("stash@{{{}}}: {}\n", n, e.msg));
            }
            cx.print(&s)?;
            Ok(0)
        }
        "clear" => {
            let repo = cx.repo()?;
            if let Some(id) = repo.refs.id(REF)? {
                repo.refs.transaction(vec![Update::delete(REF, Some(id))])?;
            }
            Ok(0)
        }
        "show" => {
            let repo = cx.repo()?;
            let (_, id) = find(repo, o.args.first())?;
            let c = repo.odb.commit(&id)?;
            let base = repo.odb.commit(&c.parents[0])?.tree;
            let t = if o.has("p") {
                let mut f = Opts::parse(&["-p".to_string()], super::difft::SPECS)?;
                f.args.clear();
                let r = super::difft::Render::from(repo, &f, super::difft::Out::Patch)?;
                let d = r.refine(repo, crate::diff::tree::diff_trees(&repo.odb, Some(&base), Some(&c.tree), &crate::diff::tree::all)?, None)?;
                r.render(repo, &d)?
            } else {
                super::difft::stat_text(repo, Some(&base), &c.tree)?
            };
            cx.write(&t)?;
            Ok(0)
        }
        "drop" => {
            let repo = cx.repo()?;
            let (n, id) = find(repo, o.args.first())?;
            drop_entry(repo, n)?;
            say!(cx, "Dropped stash@{{{}}} ({})", n, id);
            Ok(0)
        }
        "branch" => {
            let Some(name) = o.args.first().cloned() else { bail!("No branch name specified") };
            let repo = cx.repo()?;
            let (n, id) = find(repo, o.args.get(1))?;
            let base = repo.odb.commit(&id)?.parents[0];
            super::branch::switch(cx, &["-c".into(), name, base.hex()])?;
            let repo = cx.repo()?;
            let ok = apply(repo, &id, true)?;
            if ok {
                drop_entry(repo, n)?;
            }
            Ok(!ok as i32)
        }
        _ => {
            let repo = cx.repo()?;
            let (n, id) = find(repo, o.args.first())?;
            if !apply(repo, &id, o.has("index"))? {
                if sub == "pop" {
                    eprintln!("The stash entry is kept in case you need it again.");
                }
                return Err(Error::exit(1));
            }
            if sub == "pop" {
                drop_entry(repo, n)?;
                if !o.has("q") {
                    say!(cx, "Dropped stash@{{{}}} ({})", n, id);
                }
            }
            Ok(0)
        }
    }
}

fn find(repo: &Repo, arg: Option<&String>) -> Result<(usize, Oid)> {
    let n = match arg {
        None => 0,
        Some(a) => {
            let t = a.strip_prefix("stash@{").and_then(|x| x.strip_suffix('}')).unwrap_or(a);
            t.parse().map_err(|_| crate::err!("{} is not a valid reference", a))?
        }
    };
    let log = repo.refs.log(REF)?;
    if log.is_empty() {
        return Err(Error::with_code(1, "No stash entries found."));
    }
    match log.len().checked_sub(1 + n) {
        Some(i) => Ok((n, log[i].new)),
        None => Err(Error::with_code(1, format!("stash@{{{}}} is not a valid reference", n))),
    }
}

fn drop_entry(repo: &Repo, n: usize) -> Result<()> {
    let mut log = repo.refs.log(REF)?;
    let i = log.len() - 1 - n;
    log.remove(i);
    // Keep the chain of old ids consistent.
    if i < log.len() {
        log[i].old = if i == 0 { repo.algo.zero() } else { log[i - 1].new };
    }
    match log.last() {
        None => {
            let id = repo.refs.id(REF)?;
            repo.refs.transaction(vec![Update::delete(REF, id)])
        }
        Some(l) => {
            repo.refs.transaction(vec![Update::set(REF, l.new, None, None)])?;
            repo.refs.rewrite_log(REF, &log)
        }
    }
}

fn push(cx: &mut Cx, o: &Opts, sub: &str) -> Result<i32> {
    let repo = cx.repo()?;
    let Some(head) = repo.refs.head_id()? else {
        return Err(Error::with_code(1, "You do not have the initial commit yet"));
    };
    let hc = repo.odb.commit(&head)?;
    let args = if sub == "save" { vec![] } else { o.paths() };
    let spec = Pathspec::parse(repo, &args)?;
    let f = spec.filter();
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    if !ix.unmerged().is_empty() {
        return Err(Error::with_code(1, "Cannot save the current index state: needs merge"));
    }
    refresh(repo, &mut ix)?;
    let staged = diff_index(repo, Some(&hc.tree), &ix, &f)?;
    let wt = diff_files(repo, &ix, &f)?;
    let un = if o.has("u") || o.has("a") { untracked(repo, &ix, Untracked::All, o.has("a"))? } else { Default::default() };
    let mut extra: Vec<Vec<u8>> = un.0.into_iter().chain(un.1).filter(|p| !p.ends_with(b"/") && f(p, false)).collect();
    extra.sort();
    if staged.is_empty() && wt.is_empty() && extra.is_empty() {
        if !o.has("q") {
            say!(cx, "No local changes to save");
        }
        return Ok(0);
    }
    let branch = repo.refs.head_branch()?.map_or("(no branch)".into(), |b| crate::rev::short_ref(&b).to_string());
    let tail = format!("{}: {} {}", branch, repo.abbrev(&head), hc.subject());
    let who = repo.committer()?;
    let author = repo.author()?;
    let idx_tree = ix.clone().write_tree(&repo.odb)?;
    let i_commit = write_commit(repo, idx_tree, vec![head], &author, &who, format!("index on {}\n", tail).as_bytes())?;
    let mut parents = vec![head, i_commit];
    let attrs = Attrs::new(repo)?;
    let mut uix = Index::new(repo.algo);
    for p in &extra {
        super::add::stage(repo, &attrs, &mut uix, p)?;
    }
    if !extra.is_empty() {
        let t = uix.write_tree(&repo.odb)?;
        parents.push(write_commit(repo, t, vec![], &author, &who, format!("untracked files on {}\n", tail).as_bytes())?);
    }
    let mut wix = ix.clone();
    for d in &wt {
        super::add::stage(repo, &attrs, &mut wix, d.path())?;
    }
    let wt_tree = wix.write_tree(&repo.odb)?;
    let given = o.get("m").map(str::to_string).or_else(|| (sub == "save" && !o.args.is_empty()).then(|| o.args.join(" ")));
    let msg = match given {
        Some(m) => format!("On {}: {}", branch, m),
        None => format!("WIP on {}", tail),
    };
    let w = write_commit(repo, wt_tree, parents, &author, &who, msg.as_bytes())?;
    if sub == "create" {
        say!(cx, "{}", w);
        return Ok(0);
    }
    let old = repo.refs.id(REF)?;
    // refs/stash always keeps a log, even where logs are off by default.
    let log_exists = !repo.refs.log(REF)?.is_empty();
    repo.refs.transaction(vec![Update::set(REF, w, Some(old), None)])?;
    let mut log = if log_exists { repo.refs.log(REF)? } else { vec![] };
    log.push(crate::refs::LogEntry { old: old.unwrap_or(repo.algo.zero()), new: w, who: who.format(), msg: msg.clone() });
    repo.refs.rewrite_log(REF, &log)?;
    // Put the work tree back to HEAD (or to the index with -k).
    if args.is_empty() && !o.has("k") {
        abort_to_head(repo, &mut ix)?;
    } else {
        for d in staged.iter().chain(&wt) {
            let p = d.path().to_vec();
            let want = if o.has("k") {
                ix.get(&p, 0).map(|e| (e.mode, e.oid))
            } else {
                crate::rev::tree_path(repo, &hc.tree, &p)?.map(|e| (crate::object::canon_mode(e.mode), e.oid))
            };
            match want {
                Some((m, id)) => {
                    let mut e = Entry::new(&p, m, id, 0);
                    e.stat = crate::wt::checkout::write_entry(repo, &attrs, &p, m, &id)?;
                    ix.add(e);
                }
                None => {
                    crate::wt::checkout::remove_path(repo, &p)?;
                    ix.remove(&p);
                }
            }
        }
        ix.save(&repo.index_path())?;
    }
    for p in &extra {
        crate::wt::checkout::remove_path(repo, p)?;
    }
    if !o.has("q") {
        say!(cx, "Saved working directory and index state {}", msg);
    }
    Ok(0)
}

/// Apply a stash; false on conflicts.
fn apply(repo: &Repo, id: &Oid, restore_index: bool) -> Result<bool> {
    let c = repo.odb.commit(id)?;
    if c.parents.len() < 2 {
        bail!("'{}' is not a stash-like commit", id);
    }
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    if !ix.unmerged().is_empty() {
        return Err(Error::with_code(1, "could not write index: needs merge"));
    }
    refresh(repo, &mut ix)?;
    let cur = ix.clone().write_tree(&repo.odb)?;
    let base = repo.odb.commit(&c.parents[0])?.tree;
    let idx_tree = repo.odb.commit(&c.parents[1])?.tree;
    let cfg = Config::from(repo);
    let l = Labels { ours: "Updated upstream".into(), base: "Stash base".into(), theirs: "Stashed changes".into() };
    let mut want_index = None;
    if restore_index && idx_tree != base && idx_tree != cur {
        let o = merge_trees(repo, Some(&base), &cur, &idx_tree, &l, &cfg, 0)?;
        if !o.clean() {
            return Err(Error::with_code(1, "conflicts in index. Try without --index."));
        }
        want_index = Some(o.tree);
    }
    let out = merge_trees(repo, Some(&base), &cur, &c.tree, &l, &cfg, 0)?;
    // Untracked files first: refuse to overwrite.
    let mut restore = Vec::new();
    if let Some(u) = c.parents.get(2) {
        for (p, m, oid) in crate::index::flatten(&repo.odb, &repo.odb.commit(u)?.tree)? {
            if std::fs::symlink_metadata(repo.wt_path(&p)?).is_ok() {
                eprintln!("{} already exists, no checkout", String::from_utf8_lossy(&p));
                return Err(Error::with_code(1, "could not restore untracked files from stash"));
            }
            restore.push((p, m, oid));
        }
    }
    crate::wt::checkout::switch(repo, &mut ix, Some(&cur), &out.tree, "merge").map_err(|e| Error { code: 1, ..e })?;
    let attrs = Attrs::new(repo)?;
    for (p, m, oid) in restore {
        crate::wt::checkout::write_entry(repo, &attrs, &p, m, &oid)?;
    }
    for m in &out.messages {
        println!("{}", m);
    }
    if !out.clean() {
        // Cleanly merged paths stay unstaged unless new; conflicts keep stages.
        unstage(repo, &mut ix, &cur)?;
        out.apply_conflicts(&mut ix);
        ix.save(&repo.index_path())?;
        return Ok(false);
    }
    unstage(repo, &mut ix, &want_index.unwrap_or(cur))?;
    refresh(repo, &mut ix)?;
    ix.save(&repo.index_path())?;
    Ok(true)
}

/// Reset index entries to a tree but keep newly added files staged.
fn unstage(repo: &Repo, ix: &mut Index, tree: &Oid) -> Result<()> {
    let added: Vec<Entry> = {
        let have: std::collections::HashSet<Vec<u8>> = crate::index::flatten(&repo.odb, tree)?.into_iter().map(|x| x.0).collect();
        ix.entries.iter().filter(|e| !have.contains(&e.path)).cloned().collect()
    };
    ix.read_tree(&repo.odb, Some(tree))?;
    for e in added {
        ix.add(e);
    }
    Ok(())
}
