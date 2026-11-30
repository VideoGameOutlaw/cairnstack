//! branch, switch, checkout.

use super::{Cx, Opts, Pathspec};
use crate::bail;
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::index::Index;
use crate::object::Kind;
use crate::refs::{valid_name, LogEntry, RefVal, Update};
use crate::repo::Repo;
use crate::say;
use crate::walk::History;
use crate::wt::checkout::{reset_hard, switch as switch_trees};

pub fn branch(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["d|delete", "D", "m|move", "M", "c|copy", "f|force", "a|all", "r|remotes", "l|list", "v|verbose", "show-current", "u|set-upstream-to=", "unset-upstream", "contains?", "merged?", "no-merged?", "format=", "t|track?", "no-track", "q|quiet", "sort="],
    )?;
    let repo = cx.repo()?;
    let args = o.paths();
    let head = repo.refs.head_branch()?;
    let who = || -> Result<String> { Ok(repo.committer()?.format()) };
    if o.has("show-current") {
        if let Some(h) = head {
            say!(cx, "{}", crate::rev::short_ref(&h));
        }
        return Ok(0);
    }
    if o.has("d") || o.has("D") {
        let mut lines = Vec::new();
        for a in &args {
            let full = if o.has("r") { format!("refs/remotes/{}", a) } else { format!("refs/heads/{}", a) };
            let Some(id) = repo.refs.id(&full)? else {
                return Err(Error::with_code(1, format!("branch '{}' not found", a)));
            };
            if head.as_deref() == Some(&full) {
                return Err(Error::with_code(1, format!("cannot delete branch '{}' used by worktree at '{}'", a, repo.work_tree.as_ref().unwrap_or(&repo.git_dir).display())));
            }
            if !o.has("D") && !o.has("f") {
                let up = crate::rev::upstream(repo, &full).and_then(|u| repo.refs.id(&u).ok().flatten());
                let base = match up {
                    Some(u) => u,
                    None => crate::rev::parse_commit(repo, "HEAD")?,
                };
                if !History::new(repo).is_ancestor(&id, &base)? {
                    return Err(Error::with_code(1, format!("the branch '{}' is not fully merged", a)));
                }
            }
            lines.push(format!("Deleted branch {} (was {}).", a, repo.abbrev(&id)));
            repo.refs.transaction(vec![Update::delete(&full, Some(id))])?;
            let sec = format!("branch.{}", a);
            if repo.config.entries.iter().any(|e| e.key.starts_with(&format!("{}.", sec))) {
                crate::config::edit_section(&repo.config_path(), &sec, None)?;
            }
        }
        if !o.has("q") {
            for l in lines {
                say!(cx, "{}", l);
            }
        }
        return Ok(0);
    }
    if o.has("m") || o.has("M") || o.has("c") {
        let (from, to) = match &args[..] {
            [t] => (head.clone().ok_or_else(|| crate::err!("cannot rename the current branch while not on any."))?, t),
            [f, t] => (format!("refs/heads/{}", f), t),
            _ => bail!("branch name required"),
        };
        let full = format!("refs/heads/{}", to);
        if !valid_name(&full) || to.starts_with('-') {
            bail!("'{}' is not a valid branch name", to);
        }
        let id = repo.refs.id(&from)?;
        if from != full && repo.refs.id(&full)?.is_some() && !o.has("M") && !o.has("f") {
            bail!("a branch named '{}' already exists", to);
        }
        if let Some(id) = id {
            let word = if o.has("c") { "copied" } else { "renamed" };
            let log = Some((who()?, format!("Branch: {} {} to {}", word, from, full)));
            let mut old_log = repo.refs.log(&from)?;
            if !o.has("c") && from != full {
                // Delete first so a/b can become a.
                repo.refs.transaction(vec![Update::delete(&from, Some(id))])?;
            }
            repo.refs.transaction(vec![Update::set(&full, id, None, log.clone())])?;
            if let Some((w, m)) = log {
                old_log.push(LogEntry { old: id, new: id, who: w, msg: m });
                repo.refs.rewrite_log(&full, &old_log)?;
            }
        }
        if !o.has("c") && head.as_deref() == Some(&from) {
            repo.refs.set_symref("HEAD", &full, None)?;
        }
        let (a, b) = (from.trim_start_matches("refs/heads/"), to);
        if !o.has("c") && repo.config.entries.iter().any(|e| e.key.starts_with(&format!("branch.{}.", a))) {
            crate::config::edit_section(&repo.config_path(), &format!("branch.{}", a), Some(&format!("branch.{}", b)))?;
        }
        return Ok(0);
    }
    if let Some(u) = o.get("u") {
        let b = match args.first() {
            Some(a) => format!("refs/heads/{}", a),
            None => head.ok_or_else(|| crate::err!("no current branch"))?,
        };
        let Some((full, _)) = crate::rev::dwim_ref(repo, u)? else { bail!("the requested upstream branch '{}' does not exist", u) };
        set_tracking(repo, crate::rev::short_ref(&b), &full)?;
        let (bs, us) = (crate::rev::short_ref(&b).to_string(), crate::rev::short_ref(&full).to_string());
        say!(cx, "branch '{}' set up to track '{}'.", bs, us);
        return Ok(0);
    }
    if o.has("unset-upstream") {
        let b = args.first().cloned().or(head.map(|h| crate::rev::short_ref(&h).to_string())).unwrap_or_default();
        for k in ["remote", "merge"] {
            crate::config::edit(&repo.config_path(), &format!("branch.{}.{}", b, k), crate::config::Edit::Unset)?;
        }
        return Ok(0);
    }
    let listing = o.has("l") || o.has("a") || o.has("r") || o.has("contains") || o.has("merged") || o.has("no-merged") || args.is_empty();
    if !listing {
        let name = &args[0];
        let full = format!("refs/heads/{}", name);
        if !valid_name(&full) || name.starts_with('-') || name == "HEAD" {
            bail!("'{}' is not a valid branch name", name);
        }
        let start = args.get(1).map_or("HEAD", String::as_str);
        let id = crate::rev::parse_commit(repo, start)?;
        let old = repo.refs.id(&full)?;
        if old.is_some() && !o.has("f") {
            bail!("a branch named '{}' already exists", name);
        }
        if old.is_some() && head.as_deref() == Some(&full) {
            bail!("cannot force update the branch '{}' used by worktree at '{}'", name, repo.wt()?.display());
        }
        let msg = if old.is_some() { format!("branch: Reset to {}", start) } else { format!("branch: Created from {}", start) };
        repo.refs.transaction(vec![Update::set(&full, id, Some(old), Some((who()?, msg)))])?;
        auto_track(repo, name, start, &o)?;
        return Ok(0);
    }
    let mut rows: Vec<(String, Oid)> = Vec::new();
    if !o.has("r") {
        rows.extend(repo.refs.list("refs/heads/")?);
    }
    if o.has("a") || o.has("r") {
        rows.extend(repo.refs.list("refs/remotes/")?);
    }
    let h = History::new(repo);
    let tip = |k: &str| -> Result<Option<Oid>> {
        match o.get(k) {
            Some(v) => Ok(Some(crate::rev::parse_commit(repo, if v.is_empty() { "HEAD" } else { v })?)),
            None => Ok(None),
        }
    };
    if let Some(c) = tip("contains")? {
        rows = keep(rows, |r| h.is_ancestor(&c, &r.1))?;
    }
    if let Some(c) = tip("merged")? {
        rows = keep(rows, |r| h.is_ancestor(&r.1, &c))?;
    }
    if let Some(c) = tip("no-merged")? {
        rows = keep(rows, |r| Ok(!h.is_ancestor(&r.1, &c)?))?;
    }
    if !args.is_empty() {
        rows.retain(|r| args.iter().any(|a| crate::wt::wildmatch::wildmatch(a.as_bytes(), crate::rev::short_ref(&r.0).as_bytes(), 0)));
    }
    let mut s = String::new();
    if let Some(f) = o.get("format") {
        for (n, id) in &rows {
            s.push_str(&super::plumbing::ref_format(repo, f, n, id)?);
            s.push('\n');
        }
        cx.print(&s)?;
        return Ok(0);
    }
    let disp = |n: &str| if o.has("a") && n.starts_with("refs/remotes/") { n[5..].to_string() } else { crate::rev::short_ref(n).to_string() };
    let detached = if head.is_none() && !o.has("r") { repo.refs.head_id()? } else { None };
    let dname = detached.map(|d| format!("(HEAD detached at {})", repo.abbrev(&d)));
    let w = rows.iter().map(|r| disp(&r.0).len()).chain(dname.iter().map(|d| d.len())).max().unwrap_or(0);
    if let (Some(d), Some(n)) = (detached, &dname) {
        s.push_str(&format!("* {}\n", if o.has("v") { format!("{:w$} {} {}", n, repo.abbrev(&d), repo.odb.commit(&d)?.subject()) } else { n.clone() }));
    }
    for (n, id) in &rows {
        let mark = if head.as_deref() == Some(n) { '*' } else { ' ' };
        let mut line = format!("{} {}", mark, disp(n));
        if let Ok(Some(RefVal::Sym(t))) = repo.refs.read(n) {
            line.push_str(&format!(" -> {}", crate::rev::short_ref(&t)));
        } else if o.has("v") {
            line = format!("{} {:w$} {} ", mark, disp(n), repo.abbrev(id));
            if let Some(u) = crate::rev::upstream(repo, n).and_then(|u| repo.refs.id(&u).ok().flatten()) {
                match super::status::ahead_behind(repo, *id, u)? {
                    (0, 0) => {}
                    (a, 0) => line.push_str(&format!("[ahead {}] ", a)),
                    (0, b) => line.push_str(&format!("[behind {}] ", b)),
                    (a, b) => line.push_str(&format!("[ahead {}, behind {}] ", a, b)),
                }
            }
            line.push_str(&repo.odb.commit(id)?.subject());
        }
        s.push_str(&line);
        s.push('\n');
    }
    cx.print(&s)?;
    Ok(0)
}

fn keep(v: Vec<(String, Oid)>, f: impl Fn(&(String, Oid)) -> Result<bool>) -> Result<Vec<(String, Oid)>> {
    let mut out = Vec::new();
    for r in v {
        if f(&r)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// Record the upstream of a local branch.
pub fn set_tracking(repo: &Repo, branch: &str, up: &str) -> Result<()> {
    use crate::config::{edit, Edit};
    let (remote, merge) = match up.strip_prefix("refs/remotes/").and_then(|r| r.split_once('/')) {
        Some((r, b)) => (r.to_string(), format!("refs/heads/{}", b)),
        None => (".".to_string(), up.to_string()),
    };
    edit(&repo.config_path(), &format!("branch.{}.remote", branch), Edit::Set(&remote))?;
    edit(&repo.config_path(), &format!("branch.{}.merge", branch), Edit::Set(&merge))
}

/// Tracking set up when a branch starts at a remote-tracking ref.
fn auto_track(repo: &Repo, name: &str, start: &str, o: &Opts) -> Result<()> {
    if o.has("no-track") || repo.config.get_bool("branch.autosetupmerge") == Some(false) {
        return Ok(());
    }
    if let Some((full, _)) = crate::rev::dwim_ref(repo, start)? {
        if full.starts_with("refs/remotes/") || (o.has("t") && full.starts_with("refs/heads/")) {
            set_tracking(repo, name, &full)?;
        }
    }
    Ok(())
}

/// Where HEAD is, for reflog messages and display.
fn head_desc(repo: &Repo) -> Result<String> {
    Ok(match repo.refs.head_branch()? {
        Some(b) => crate::rev::short_ref(&b).to_string(),
        None => repo.refs.head_id()?.map_or(String::new(), |o| o.hex()),
    })
}

/// Switch work tree and HEAD to a branch (full ref) or detached commit.
pub fn move_to(repo: &Repo, target: Oid, branch: Option<&str>, name: &str, force: bool) -> Result<()> {
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let old = repo.refs.head_id()?;
    let old_tree = match old {
        Some(o) => Some(repo.odb.commit(&o)?.tree),
        None => None,
    };
    let tree = repo.odb.commit(&target)?.tree;
    if force {
        reset_hard(repo, &mut ix, Some(&tree))?;
    } else {
        switch_trees(repo, &mut ix, old_tree.as_ref(), &tree, "checkout")?;
    }
    ix.save(&repo.index_path())?;
    let from = head_desc(repo)?;
    let who = repo.committer()?.format();
    let msg = format!("checkout: moving from {} to {}", from, name);
    let zero = repo.algo.zero();
    match branch {
        Some(b) => repo.refs.set_symref("HEAD", b, Some((who, msg, old.unwrap_or(zero), target)))?,
        None => repo.refs.transaction(vec![Update { name: "HEAD".into(), new: Some(RefVal::Id(target)), expect: None, log: Some((who, msg)) }])?,
    }
    super::commit::clear_merge_state(repo)
}

fn in_progress(repo: &Repo) -> Option<&'static str> {
    [("MERGE_HEAD", "merging"), ("CHERRY_PICK_HEAD", "cherry-picking"), ("REVERT_HEAD", "reverting"), ("rebase-merge", "rebasing")]
        .iter()
        .find(|(f, _)| repo.git_dir.join(f).exists())
        .map(|x| x.1)
}

fn checked_out_elsewhere(repo: &Repo, b: &str) -> Result<()> {
    for (path, _, head) in super::worktree::list(repo)? {
        if head.as_deref() == Some(b) && Some(&path) != repo.work_tree.as_ref() {
            bail!("'{}' is already used by worktree at '{}'", crate::rev::short_ref(b), path.display());
        }
    }
    Ok(())
}

pub fn switch(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["c|create=", "C|force-create=", "d|detach", "f|force|discard-changes", "q|quiet", "orphan=", "t|track?", "no-track", "guess", "no-guess", "m|merge"],
    )?;
    let repo = cx.repo()?;
    if let Some(w) = in_progress(repo) {
        bail!("cannot switch branch while {}", w);
    }
    let arg = o.args.first().cloned();
    let msg = go(repo, &o, o.get("c"), o.get("C"), arg, true)?;
    if !o.has("q") {
        cx.flush();
        eprint!("{}", msg);
    }
    Ok(0)
}

/// Shared by switch and checkout; returns the message to print.
fn go(repo: &Repo, o: &Opts, create: Option<&str>, force_create: Option<&str>, arg: Option<String>, strict: bool) -> Result<String> {
    let force = o.has("f");
    if let Some(n) = o.get("orphan") {
        let full = format!("refs/heads/{}", n);
        if !valid_name(&full) || repo.refs.id(&full)?.is_some() {
            bail!("a branch named '{}' already exists", n);
        }
        if strict {
            let mut ix = Index::load(&repo.index_path(), repo.algo)?;
            let old = super::status::head_tree(repo)?;
            let empty = repo.odb.write_tree(vec![])?;
            switch_trees(repo, &mut ix, old.as_ref(), &empty, "checkout")?;
            ix.save(&repo.index_path())?;
        }
        repo.refs.set_symref("HEAD", &full, None)?;
        return Ok(format!("Switched to a new branch '{}'\n", n));
    }
    if let Some(n) = create.or(force_create) {
        let full = format!("refs/heads/{}", n);
        if !valid_name(&full) || n.starts_with('-') {
            bail!("'{}' is not a valid branch name", n);
        }
        let exists = repo.refs.id(&full)?;
        if exists.is_some() && create.is_some() {
            bail!("a branch named '{}' already exists", n);
        }
        let start = arg.as_deref().unwrap_or("HEAD");
        if arg.is_none() && repo.refs.head_id()?.is_none() {
            repo.refs.set_symref("HEAD", &full, None)?;
            return Ok(format!("Switched to a new branch '{}'\n", n));
        }
        let id = crate::rev::parse_commit(repo, start)?;
        let who = repo.committer()?.format();
        // Refuse a blocked switch before creating the branch.
        move_check(repo, id, force)?;
        let msg = if exists.is_some() { format!("branch: Reset to {}", start) } else { format!("branch: Created from {}", start) };
        let from_head = repo.refs.head_branch()?;
        if from_head.as_deref() != Some(&full) {
            repo.refs.transaction(vec![Update::set(&full, id, Some(exists), Some((who, msg)))])?;
            move_to(repo, id, Some(&full), n, force)?;
        } else {
            move_to(repo, id, Some(&full), n, force)?;
            repo.refs.transaction(vec![Update::set(&full, id, Some(exists), Some((who, msg)))])?;
        }
        auto_track(repo, n, start, o)?;
        let verb = if exists.is_some() { "Reset branch" } else { "Switched to a new branch" };
        return Ok(format!("{} '{}'\n", verb, n));
    }
    let Some(mut name) = arg else {
        if o.has("d") {
            let id = crate::rev::parse_commit(repo, "HEAD")?;
            move_to(repo, id, None, &id.hex(), force)?;
            return Ok(String::new());
        }
        bail!("missing branch or commit argument")
    };
    if name == "-" {
        name = crate::rev::previous_branch(repo, 1)?.ok_or_else(|| crate::err!("invalid reference: @{{-1}}"))?;
    }
    let full = format!("refs/heads/{}", name);
    if !o.has("d") {
        if let Some(id) = valid_name(&full).then(|| repo.refs.id(&full)).transpose()?.flatten() {
            checked_out_elsewhere(repo, &full)?;
            let same = repo.refs.head_branch()?.as_deref() == Some(&full);
            move_to(repo, id, Some(&full), &name, force)?;
            return Ok(if same { format!("Already on '{}'\n", name) } else { format!("Switched to branch '{}'\n", name) });
        }
    }
    // A name that only exists on one remote creates a tracking branch.
    if !o.has("d") && !o.has("no-guess") && crate::rev::dwim_ref(repo, &name)?.is_none() {
        let hits: Vec<(String, Oid)> = repo.refs.list("refs/remotes/")?.into_iter().filter(|(n, _)| n.split('/').skip(3).collect::<Vec<_>>().join("/") == name).collect();
        if let [(up, id)] = &hits[..] {
            move_check(repo, *id, force)?;
            let who = repo.committer()?.format();
            repo.refs.transaction(vec![Update::set(&full, *id, Some(None), Some((who, format!("branch: Created from {}", up))))])?;
            move_to(repo, *id, Some(&full), &name, force)?;
            set_tracking(repo, &name, up)?;
            return Ok(format!("Switched to a new branch '{}'\n", name));
        }
    }
    let Some(id) = crate::rev::try_parse(repo, &name)? else { bail!("invalid reference: {}", name) };
    let id = crate::rev::peel(repo, &id, Some(Kind::Commit))?;
    if strict && !o.has("d") {
        bail!("a branch is expected, got commit '{}'", name);
    }
    move_to(repo, id, None, &name, force)?;
    Ok(format!("HEAD is now at {} {}\n", repo.abbrev(&id), repo.odb.commit(&id)?.subject()))
}

/// Dry run of a switch on a scratch copy of the index.
fn move_check(repo: &Repo, target: Oid, force: bool) -> Result<()> {
    if !force && !Index::load(&repo.index_path(), repo.algo)?.unmerged().is_empty() {
        bail!("you need to resolve your current index first");
    }
    repo.odb.commit(&target).map(|_| ())
}

pub fn checkout(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["b=", "B=", "d|detach", "f|force", "q|quiet", "orphan=", "t|track?", "no-track", "ours", "theirs", "guess", "no-guess", "m|merge", "conflict=", "p|patch"],
    )?;
    let repo = cx.repo()?;
    // Decide between switching and restoring paths.
    let (rev, paths): (Option<String>, Vec<String>) = match (&o.rest, o.args.split_first()) {
        (Some(r), None) => (None, r.clone()),
        (Some(r), Some((f, _))) => (Some(f.clone()), r.clone()),
        (None, Some((f, tail))) if o.get("b").is_none() && o.get("B").is_none() => {
            let is_rev = f == "-" || crate::rev::try_parse(repo, f).is_ok_and(|x| x.is_some());
            let p = super::path_arg(repo, f);
            let is_path = std::fs::symlink_metadata(repo.wt_path(&p)?).is_ok() || Index::load(&repo.index_path(), repo.algo)?.contains(&p);
            if is_rev {
                (Some(f.clone()), tail.to_vec())
            } else if is_path {
                (None, o.args.clone())
            } else {
                (Some(f.clone()), tail.to_vec())
            }
        }
        (None, f) => (f.map(|x| x.0.clone()), vec![]),
    };
    if !paths.is_empty() {
        let src = match &rev {
            Some(r) => Some(Some(crate::rev::peel(repo, &crate::rev::parse(repo, r)?, Some(Kind::Tree))?)),
            None => None,
        };
        let spec = Pathspec::parse(repo, &paths)?;
        let mut ix = Index::load(&repo.index_path(), repo.algo)?;
        let side = if o.has("ours") { 2 } else if o.has("theirs") { 3 } else { 0 };
        let n = checkout_paths(repo, &mut ix, &spec, &paths, src, side)?;
        ix.save(&repo.index_path())?;
        if !o.has("q") && rev.is_none() {
            eprintln!("Updated {} path{} from the index", n, if n == 1 { "" } else { "s" });
        }
        return Ok(0);
    }
    if o.rest.is_some() && rev.is_none() {
        return Ok(0);
    }
    if rev.is_none() && o.get("b").is_none() && o.get("B").is_none() && o.get("orphan").is_none() && !o.has("d") {
        if o.has("f") {
            let mut ix = Index::load(&repo.index_path(), repo.algo)?;
            let t = super::status::head_tree(repo)?;
            reset_hard(repo, &mut ix, t.as_ref())?;
            ix.save(&repo.index_path())?;
        }
        return Ok(0);
    }
    let msg = go(repo, &o, o.get("b"), o.get("B"), rev, false)?;
    if !o.has("q") {
        eprint!("{}", msg);
    }
    Ok(0)
}

/// `checkout <tree> -- paths` overlays: files absent from the tree stay.
fn checkout_paths(repo: &Repo, ix: &mut Index, spec: &Pathspec, args: &[String], src: Option<Option<Oid>>, side: u8) -> Result<usize> {
    let Some(Some(t)) = src else {
        return super::reset::restore_paths(repo, ix, spec, args, None, false, true, side);
    };
    let files: Vec<_> = crate::index::flatten(&repo.odb, &t)?.into_iter().filter(|f| spec.matches(&f.0)).collect();
    let names: Vec<Vec<u8>> = files.iter().map(|f| f.0.clone()).collect();
    if let Some(a) = spec.unmatched(args, &names) {
        return Err(Error::with_code(1, format!("pathspec '{}' did not match any file(s) known to git", a)));
    }
    let attrs = crate::wt::attr::Attrs::new(repo)?;
    let n = files.len();
    for (p, m, oid) in files {
        let mut e = crate::index::Entry::new(&p, m, oid, 0);
        let same = ix.get(&p, 0).is_some_and(|c| c.oid == oid && c.mode == m);
        if same {
            if let Some(c) = ix.get(&p, 0).cloned() {
                if crate::wt::status::wt_changed(repo, &attrs, ix, &c)?.is_none() {
                    continue;
                }
            }
        }
        e.stat = crate::wt::checkout::write_entry(repo, &attrs, &p, m, &oid)?;
        ix.add(e);
    }
    Ok(n)
}
