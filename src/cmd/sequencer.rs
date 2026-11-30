//! cherry-pick and revert: applying or undoing commits by three-way merge.

use super::commit::{advance_head, cleanup, clear_merge_state};
use super::merge::{abort_to_head, checkout_outcome, conflict_comment};
use super::{Cx, Opts};
use crate::bail;
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::Oid;
use crate::index::Index;
use crate::merge::ort::{merge_trees, Config, Labels, Outcome};
use crate::merge::text::Favor;
use crate::object::{Commit, Ident, Kind};
use crate::repo::Repo;
use crate::walk::RevWalk;

/// Parent used as merge base for a pick: the only one, or the chosen mainline.
fn parent_of(id: &Oid, c: &Commit, mainline: Option<usize>) -> Result<Option<Oid>> {
    match (c.parents.len(), mainline) {
        (0, None) => Ok(None),
        (1, None) => Ok(Some(c.parents[0])),
        (_, None) => bail!("commit {} is a merge but no -m option was given.", id),
        (n, Some(m)) if n > 1 && m >= 1 && m <= n => Ok(Some(c.parents[m - 1])),
        (1, Some(1)) => Ok(Some(c.parents[0])),
        _ => bail!("mainline was specified but commit {} is not a merge.", id),
    }
}

/// Three-way merge that applies (or reverts) a commit onto HEAD.
pub fn pick_tree(repo: &Repo, head: &Oid, id: &Oid, revert: bool, mainline: Option<usize>, favor: Favor) -> Result<Outcome> {
    let c = repo.odb.commit(id)?;
    let parent = parent_of(id, &c, mainline)?;
    let ptree = match parent {
        Some(p) => repo.odb.commit(&p)?.tree,
        None => repo.odb.write_tree(vec![])?,
    };
    let ht = repo.odb.commit(head)?.tree;
    let name = format!("{} ({})", repo.abbrev(id), c.subject());
    let cfg = Config { favor, ..Config::from(repo) };
    let (base, theirs, l) = if revert {
        (c.tree, ptree, Labels { ours: "HEAD".into(), base: name.clone(), theirs: format!("parent of {}", name) })
    } else {
        (ptree, c.tree, Labels { ours: "HEAD".into(), base: format!("parent of {}", name), theirs: name })
    };
    merge_trees(repo, Some(&base), &ht, &theirs, &l, &cfg, 0)
}

/// Commit a picked tree, keeping the original author.
pub fn commit_pick(repo: &Repo, head: Oid, tree: Oid, from: &Commit, msg: &[u8], log: &str, keep_author: bool) -> Result<Oid> {
    let author = if keep_author { from.author.clone() } else { repo.author()?.format().into_bytes() };
    let c = Commit {
        tree,
        parents: vec![head],
        author,
        committer: repo.committer()?.format().into_bytes(),
        extra: if keep_author { from.extra.split_inclusive(|&c| c == b'\n').filter(|l| l.starts_with(b"encoding ")).flatten().copied().collect() } else { vec![] },
        message: msg.to_vec(),
    };
    let id = repo.odb.write(Kind::Commit, &c.serialize())?;
    advance_head(repo, Some(head), id, log)?;
    Ok(id)
}

fn revert_message(id: &Oid, c: &Commit, mainline: Option<usize>) -> Result<String> {
    let s = c.subject();
    let title = match s.strip_prefix("Revert \"").and_then(|t| t.strip_suffix('"')) {
        Some(t) if !t.starts_with("Revert \"") => format!("Reapply \"{}\"", t),
        _ => format!("Revert \"{}\"", s),
    };
    let tail = match mainline {
        Some(m) => format!(", reversing\nchanges made to {}", c.parents.get(m - 1).map_or(String::new(), |p| p.hex())),
        None => String::new(),
    };
    Ok(format!("{}\n\nThis reverts commit {}{}.\n", title, id, tail))
}

pub fn cherry_pick(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    run(cx, argv, false)
}
pub fn revert(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    run(cx, argv, true)
}

fn run(cx: &mut Cx, argv: &[String], revert: bool) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["n|no-commit", "m|mainline=", "x", "e|edit", "no-edit", "abort", "continue", "skip", "quit", "X|strategy-option=", "allow-empty", "keep-redundant-commits", "s|signoff", "ff"],
    )?;
    let repo = cx.repo()?;
    let dir = repo.git_dir.join("sequencer");
    let state = if revert { "REVERT_HEAD" } else { "CHERRY_PICK_HEAD" };
    let busy = repo.git_dir.join(state).exists() || dir.exists();
    if o.has("abort") {
        if !busy {
            bail!("no cherry-pick or revert in progress");
        }
        let start = fsx::read_opt(&dir.join("head"))?.and_then(|d| Oid::parse(d.trim_ascii()));
        let mut ix = Index::load(&repo.index_path(), repo.algo)?;
        if let (Some(s), Some(h)) = (start, repo.refs.head_id()?) {
            if s != h {
                advance_head(repo, Some(h), s, &format!("reset: moving to {}", s))?;
            }
        }
        abort_to_head(repo, &mut ix)?;
        clear_merge_state(repo)?;
        fsx::remove_tree(&dir)?;
        return Ok(0);
    }
    if o.has("quit") {
        clear_merge_state(repo)?;
        fsx::remove_tree(&dir)?;
        return Ok(0);
    }
    let mainline = o.get("m").and_then(|m| m.parse().ok());
    let mut todo: Vec<Oid> = Vec::new();
    if o.has("continue") || o.has("skip") {
        if !busy {
            bail!("no cherry-pick or revert in progress");
        }
        if o.has("skip") {
            let mut ix = Index::load(&repo.index_path(), repo.algo)?;
            abort_to_head(repo, &mut ix)?;
            clear_merge_state(repo)?;
        } else if repo.git_dir.join(state).exists() {
            super::commit::commit(cx, &["--no-edit".to_string()])?;
        }
        let d = fsx::read_opt(&dir.join("todo"))?.unwrap_or_default();
        todo.extend(String::from_utf8_lossy(&d).lines().filter_map(|l| l.split(' ').nth(1).and_then(Oid::parse)));
        // The first entry is the one just concluded.
        if !todo.is_empty() {
            todo.remove(0);
        }
    } else {
        let mut ra = crate::walk::RevArgs::default();
        let mut range = false;
        for a in &o.args {
            range |= a.contains("..") || a.starts_with('^');
            if !ra.add(repo, a)? {
                bail!("bad revision '{}'", a);
            }
        }
        if range {
            let mut w = RevWalk::new(repo);
            ra.tips.iter().for_each(|t| w.push(*t));
            ra.hidden.iter().for_each(|t| w.hide(*t));
            w.reverse = !revert;
            todo = w.run()?;
        } else {
            todo = ra.tips;
        }
        if todo.is_empty() {
            bail!("empty commit set passed");
        }
        if busy {
            bail!("a cherry-pick or revert is already in progress");
        }
    }
    let repo = cx.repo()?;
    if todo.len() > 1 {
        fsx::mkdir_all(&dir)?;
        if let Some(h) = repo.refs.head_id()? {
            fsx::write_file(&dir.join("head"), format!("{}\n", h).as_bytes())?;
        }
    }
    let mut text = String::new();
    let favor = match o.get("X") {
        Some("ours") => Favor::Ours,
        Some("theirs") => Favor::Theirs,
        _ => Favor::None,
    };
    for k in 0..todo.len() {
        let id = todo[k];
        if dir.exists() {
            let mut s = String::new();
            for t in &todo[k..] {
                s.push_str(&format!("{} {} {}\n", if revert { "revert" } else { "pick" }, t, repo.odb.commit(t)?.subject()));
            }
            fsx::write_file(&dir.join("todo"), s.as_bytes())?;
        }
        let Some(head) = repo.refs.head_id()? else { bail!("cannot pick onto an unborn branch") };
        let c = repo.odb.commit(&id)?;
        let out = pick_tree(repo, &head, &id, revert, mainline, favor)?;
        let ht = repo.odb.commit(&head)?.tree;
        let verb = if revert { "revert" } else { "cherry-pick" };
        checkout_outcome(repo, Some(&ht), &out, "merge").map_err(|e| Error { code: 1, ..e })?;
        out.messages.iter().for_each(|m| text.push_str(&format!("{}\n", m)));
        let mut msg = if revert { revert_message(&id, &c, mainline)? } else { String::from_utf8_lossy(&c.message).into_owned() };
        if o.has("x") && !revert {
            msg = format!("{}\n\n(cherry picked from commit {})\n", msg.trim_end(), id);
        }
        if !out.clean() {
            let m = format!("{}{}", msg, conflict_comment(&out));
            fsx::write_file(&repo.git_dir.join("MERGE_MSG"), m.as_bytes())?;
            fsx::write_file(&repo.git_dir.join(state), format!("{}\n", id).as_bytes())?;
            cx.print(&text)?;
            cx.flush();
            let repo = cx.repo()?;
            eprintln!("error: could not {} {}... {}", if revert { "revert" } else { "apply" }, repo.abbrev(&id), c.subject());
            return Err(Error::exit(1));
        }
        if o.has("n") {
            continue;
        }
        if out.tree == ht && !o.has("allow-empty") && !o.has("keep-redundant-commits") {
            fsx::write_file(&repo.git_dir.join("MERGE_MSG"), msg.as_bytes())?;
            if !revert {
                fsx::write_file(&repo.git_dir.join(state), format!("{}\n", id).as_bytes())?;
            }
            cx.print(&text)?;
            cx.flush();
            if revert {
                return super::status::nothing(cx);
            }
            eprintln!("The previous cherry-pick is now empty, possibly due to conflict resolution.");
            return Err(Error::exit(1));
        }
        let msg = if revert { cleanup(&msg, false) } else { msg };
        let subj = crate::object::subject_of(msg.as_bytes());
        let new = commit_pick(repo, head, out.tree, &c, msg.as_bytes(), &format!("{}: {}", verb, subj), !revert)?;
        let b = repo.refs.head_branch()?.map_or("detached HEAD".into(), |b| crate::rev::short_ref(&b).to_string());
        text.push_str(&format!("[{} {}] {}\n", b, repo.abbrev(&new), subj));
        if !revert {
            let a = Ident::parse(&c.author);
            text.push_str(&format!(" Date: {}\n", crate::date::format(a.time, a.tz, "default")));
        }
        text.push_str(&super::difft::summary_line(repo, Some(&ht), &out.tree)?);
    }
    fsx::remove_tree(&dir)?;
    clear_merge_state(repo)?;
    cx.print(&text)?;
    Ok(0)
}
