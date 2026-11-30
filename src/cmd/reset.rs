//! reset and restore.

use super::{Cx, Opts, Pathspec};
use crate::bail;
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::index::{flatten, Entry, Index};
use crate::object::Kind;
use crate::refs::Update;
use crate::repo::Repo;
use crate::say;
use crate::wt::attr::Attrs;
use crate::wt::checkout::{remove_path, reset_hard, switch, write_entry};
use crate::wt::status::{diff_files, refresh};

pub fn set_orig_head(repo: &Repo, o: Oid) -> Result<()> {
    repo.refs.transaction(vec![Update::set("ORIG_HEAD", o, None, None)])
}

pub fn reset(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["soft", "mixed", "hard", "merge", "keep", "q|quiet", "N|intent-to-add"])?;
    let repo = cx.repo()?;
    let (revs, paths) = super::revs_and_paths(repo, &o)?;
    if revs.len() > 1 {
        bail!("reset takes one revision");
    }
    let name = revs.first().map_or("HEAD", String::as_str);
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    if !paths.is_empty() {
        for f in ["soft", "hard", "merge", "keep"] {
            if o.has(f) {
                bail!("Cannot do {} reset with paths.", f);
            }
        }
        let tree = match (repo.refs.head_id()?, revs.is_empty()) {
            (None, true) => None,
            _ => Some(crate::rev::peel(repo, &crate::rev::parse(repo, name)?, Some(Kind::Tree))?),
        };
        let spec = Pathspec::parse(repo, &paths)?;
        copy_from_tree(repo, &mut ix, tree.as_ref(), &spec)?;
        refresh(repo, &mut ix)?;
        ix.save(&repo.index_path())?;
        return Ok(0);
    }
    let old = repo.refs.head_id()?;
    let target = match (old, revs.is_empty()) {
        (None, true) => None,
        _ => Some(crate::rev::parse_commit(repo, name)?),
    };
    let tree = match target {
        Some(t) => Some(repo.odb.commit(&t)?.tree),
        None => None,
    };
    if o.has("soft") && !ix.unmerged().is_empty() {
        bail!("Cannot do a soft reset in the middle of a merge.");
    }
    if o.has("hard") {
        reset_hard(repo, &mut ix, tree.as_ref())?;
    } else if o.has("keep") || o.has("merge") {
        let cur = match old {
            Some(h) => Some(repo.odb.commit(&h)?.tree),
            None => None,
        };
        let Some(t) = tree else { bail!("no commit to reset to") };
        if o.has("merge") && !ix.unmerged().is_empty() {
            reset_hard(repo, &mut ix, Some(&t))?;
        } else {
            switch(repo, &mut ix, cur.as_ref(), &t, "reset")?;
        }
    } else if !o.has("soft") {
        ix.read_tree(&repo.odb, tree.as_ref())?;
        if !repo.is_bare() {
            refresh(repo, &mut ix)?;
        }
        if let Some(sp) = crate::wt::sparse::Sparse::load(repo)? {
            ix.entries.iter_mut().for_each(|e| e.skip_worktree = !sp.included(&e.path));
        }
    }
    if !o.has("soft") {
        ix.save(&repo.index_path())?;
    }
    if let Some(t) = target {
        if let Some(h) = old {
            set_orig_head(repo, h)?;
        }
        let who = repo.committer()?.format();
        repo.refs.update(Update::set("HEAD", t, None, Some((who, format!("reset: moving to {}", name)))))?;
    }
    super::commit::clear_merge_state(repo)?;
    if o.has("hard") && !o.has("q") {
        if let Some(t) = target {
            let (a, s) = (repo.abbrev(&t), repo.odb.commit(&t)?.subject());
            say!(cx, "HEAD is now at {} {}", a, s);
        }
    } else if !o.has("soft") && !o.has("q") && !repo.is_bare() {
        let d = diff_files(repo, &ix, &|_, _| true)?;
        if !d.is_empty() {
            let mut s = String::from("Unstaged changes after reset:\n");
            for x in d {
                s.push_str(&format!("{}\t{}\n", x.status(), super::quote_path(x.path())));
            }
            cx.print(&s)?;
        }
    }
    Ok(0)
}

/// Make selected index entries match a tree. Returns the paths that matched.
fn copy_from_tree(repo: &Repo, ix: &mut Index, tree: Option<&Oid>, spec: &Pathspec) -> Result<Vec<Vec<u8>>> {
    let want = match tree {
        Some(t) => flatten(&repo.odb, t)?,
        None => vec![],
    };
    let mut hit = Vec::new();
    let mut gone: Vec<Vec<u8>> = ix.entries.iter().filter(|e| spec.matches(&e.path)).map(|e| e.path.clone()).collect();
    gone.dedup();
    for (p, m, oid) in want {
        if !spec.matches(&p) {
            continue;
        }
        gone.retain(|g| *g != p);
        let same = ix.get(&p, 0).is_some_and(|e| e.mode == m && e.oid == oid && !e.intent_to_add);
        if !same {
            let mut e = Entry::new(&p, m, oid, 0);
            e.skip_worktree = ix.get(&p, 0).is_some_and(|x| x.skip_worktree);
            ix.add(e);
        }
        hit.push(p);
    }
    for p in gone {
        ix.remove(&p);
        hit.push(p);
    }
    Ok(hit)
}

pub fn restore(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["s|source=", "S|staged", "W|worktree", "q|quiet", "ours", "theirs", "m|merge", "conflict=", "overlay", "no-overlay", "ignore-unmerged"])?;
    let repo = cx.repo()?;
    let args = o.paths();
    if args.is_empty() {
        bail!("you must specify path(s) to restore");
    }
    let (staged, worktree) = (o.has("S"), o.has("W") || !o.has("S"));
    let src = match o.get("s") {
        Some(s) => Some(crate::rev::peel(repo, &crate::rev::parse(repo, s)?, Some(Kind::Tree))?),
        None if staged => super::status::head_tree(repo)?,
        None => None,
    };
    let side = if o.has("ours") { 2 } else if o.has("theirs") { 3 } else { 0 };
    let spec = Pathspec::parse(repo, &args)?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    restore_paths(repo, &mut ix, &spec, &args, if o.has("s") || staged { Some(src) } else { None }, staged, worktree, side)?;
    ix.save(&repo.index_path())?;
    Ok(0)
}

/// Shared by restore and `checkout -- paths`. `src` None reads the index.
#[allow(clippy::too_many_arguments)]
pub fn restore_paths(
    repo: &Repo,
    ix: &mut Index,
    spec: &Pathspec,
    args: &[String],
    src: Option<Option<Oid>>,
    staged: bool,
    worktree: bool,
    side: u8,
) -> Result<usize> {
    let attrs = Attrs::new(repo)?;
    let mut tmp = ix.clone();
    if let Some(t) = &src {
        let known: Vec<Vec<u8>> = match t {
            Some(t) => flatten(&repo.odb, t)?.into_iter().map(|x| x.0).collect(),
            None => vec![],
        };
        let mut all = known;
        all.extend(ix.entries.iter().map(|e| e.path.clone()));
        if let Some(a) = spec.unmatched(args, &all) {
            return Err(Error::with_code(1, format!("pathspec '{}' did not match any file(s) known to git", a)));
        }
        copy_from_tree(repo, &mut tmp, t.as_ref(), spec)?;
    } else {
        let all: Vec<Vec<u8>> = ix.entries.iter().map(|e| e.path.clone()).collect();
        if let Some(a) = spec.unmatched(args, &all) {
            return Err(Error::with_code(1, format!("pathspec '{}' did not match any file(s) known to git", a)));
        }
    }
    let mut n = 0;
    if worktree {
        let before: Vec<Vec<u8>> = ix.entries.iter().filter(|e| spec.matches(&e.path)).map(|e| e.path.clone()).collect();
        let picks: Vec<Entry> = tmp.entries.iter().filter(|e| spec.matches(&e.path)).cloned().collect();
        let mut done: Vec<Vec<u8>> = Vec::new();
        for e in &picks {
            if done.contains(&e.path) || e.skip_worktree {
                continue;
            }
            let use_e = if e.stage > 0 {
                if side == 0 {
                    return Err(Error::with_code(1, format!("path '{}' is unmerged", String::from_utf8_lossy(&e.path))));
                }
                match tmp.get(&e.path, side) {
                    Some(x) => x.clone(),
                    None => {
                        let who = if side == 2 { "our" } else { "their" };
                        return Err(Error::with_code(1, format!("path '{}' does not have {} version", String::from_utf8_lossy(&e.path), who)));
                    }
                }
            } else {
                if crate::wt::status::wt_changed(repo, &attrs, &tmp, e)?.is_none() {
                    done.push(e.path.clone());
                    continue;
                }
                e.clone()
            };
            let st = write_entry(repo, &attrs, &e.path, use_e.mode, &use_e.oid)?;
            n += 1;
            if e.stage == 0 {
                if let Some(x) = tmp.get_mut(&e.path, 0) {
                    x.stat = st;
                }
                if let Some(x) = ix.get_mut(&e.path, 0) {
                    if x.oid == use_e.oid && x.mode == use_e.mode {
                        x.stat = st;
                    }
                }
            }
            done.push(e.path.clone());
        }
        // Restoring from a tree without the file removes it.
        for p in before {
            if !tmp.contains(&p) {
                remove_path(repo, &p)?;
                n += 1;
            }
        }
    }
    if staged {
        *ix = tmp;
    }
    refresh(repo, ix)?;
    Ok(n)
}
