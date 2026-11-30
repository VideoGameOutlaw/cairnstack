//! merge, merge-tree, merge-file.

use super::commit::{advance_head, clear_merge_state, write_commit};
use super::{Cx, Opts};
use crate::bail;
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::Oid;
use crate::index::Index;
use crate::merge::ort::{merge_commits, merge_trees, Config, Labels, Outcome};
use crate::merge::text::{self, Favor, MergeOpts, Style};
use crate::object::Kind;
use crate::repo::Repo;
use crate::say;
use crate::walk::History;
use crate::wt::checkout::{reset_hard, switch};

/// Update index and work tree to a merge outcome on top of HEAD's tree.
pub fn checkout_outcome(repo: &Repo, head_tree: Option<&Oid>, out: &Outcome, verb: &str) -> Result<()> {
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let dirty = crate::wt::status::diff_index(repo, head_tree, &ix, &|_, _| true)?;
    // Staged changes are only tolerated when they already equal the result.
    for d in &dirty {
        let want = crate::rev::tree_path(repo, &out.tree, d.path())?;
        let have = ix.get(d.path(), 0).map(|e| (e.mode, e.oid));
        if want.map(|e| (crate::object::canon_mode(e.mode), e.oid)) != have {
            let mut s = format!("Your local changes to the following files would be overwritten by {}:\n", verb);
            dirty.iter().for_each(|d| s.push_str(&format!("  {}\n", String::from_utf8_lossy(d.path()))));
            return Err(Error::with_code(2, s.trim_end().to_string()));
        }
    }
    switch(repo, &mut ix, head_tree, &out.tree, verb).map_err(|e| Error { code: if verb == "merge" { 2 } else { 1 }, ..e })?;
    out.apply_conflicts(&mut ix);
    ix.save(&repo.index_path())
}

/// Commented list of conflicted paths for MERGE_MSG.
pub fn conflict_comment(out: &Outcome) -> String {
    let mut s = String::from("\n# Conflicts:\n");
    out.conflicts.keys().for_each(|p| s.push_str(&format!("#\t{}\n", String::from_utf8_lossy(p))));
    s
}

fn merge_name(repo: &Repo, arg: &str) -> Result<String> {
    Ok(match crate::rev::dwim_ref(repo, arg)? {
        Some((f, _)) if f.starts_with("refs/heads/") => format!("branch '{}'", arg),
        Some((f, _)) if f.starts_with("refs/remotes/") => format!("remote-tracking branch '{}'", arg),
        Some((f, _)) if f.starts_with("refs/tags/") => format!("tag '{}'", arg),
        _ => format!("commit '{}'", arg),
    })
}

pub fn merge(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["no-ff", "ff", "ff-only", "m|message=", "F=", "abort", "continue", "squash", "no-commit", "commit", "e|edit", "no-edit", "X|strategy-option=", "s|strategy=", "allow-unrelated-histories", "q|quiet", "stat", "no-stat", "n"],
    )?;
    let repo = cx.repo()?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let merging = !super::commit::read_heads(repo, "MERGE_HEAD")?.is_empty();
    if o.has("abort") {
        if !merging {
            bail!("There is no merge to abort (MERGE_HEAD missing).");
        }
        abort_to_head(repo, &mut ix)?;
        clear_merge_state(repo)?;
        return Ok(0);
    }
    if o.has("continue") {
        if !merging {
            bail!("There is no merge in progress (MERGE_HEAD missing).");
        }
        return super::commit::commit(cx, &["--no-edit".to_string()]);
    }
    if merging {
        bail!("You have not concluded your merge (MERGE_HEAD exists).\nPlease, commit your changes before you merge.");
    }
    if !ix.unmerged().is_empty() {
        bail!("Merging is not possible because you have unmerged files.");
    }
    let args = o.paths();
    let arg = match args.first() {
        Some(a) => a.clone(),
        None => "@{upstream}".to_string(),
    };
    if args.len() > 1 {
        return octopus(cx, &args);
    }
    let theirs = crate::rev::parse_commit(repo, &arg).map_err(|e| {
        if crate::rev::try_parse(repo, &arg).ok().flatten().is_none() {
            Error::with_code(1, format!("{} - not something we can merge", arg))
        } else {
            e
        }
    })?;
    let Some(head) = repo.refs.head_id()? else {
        // An unborn branch simply becomes the other commit.
        let t = repo.odb.commit(&theirs)?.tree;
        switch(repo, &mut ix, None, &t, "merge")?;
        ix.save(&repo.index_path())?;
        advance_head(repo, None, theirs, "initial pull")?;
        return Ok(0);
    };
    let h = History::new(repo);
    let bases = h.merge_bases(&head, &[theirs])?;
    super::reset::set_orig_head(repo, head)?;
    if bases.contains(&theirs) {
        say!(cx, "Already up to date.{}", if o.has("squash") { " (nothing to squash)" } else { "" });
        return Ok(0);
    }
    if bases.is_empty() && !o.has("allow-unrelated-histories") {
        bail!("refusing to merge unrelated histories");
    }
    let head_tree = repo.odb.commit(&head)?.tree;
    let no_ff = o.has("no-ff") || (repo.config.get("merge.ff") == Some("false") && !o.has("ff") && !o.has("ff-only"));
    if bases.contains(&head) && !no_ff {
        let t = repo.odb.commit(&theirs)?.tree;
        switch(repo, &mut ix, Some(&head_tree), &t, "merge").map_err(|e| Error { code: 1, ..e })?;
        ix.save(&repo.index_path())?;
        let msg = format!("Updating {}..{}\nFast-forward\n", repo.abbrev(&head), repo.abbrev(&theirs));
        if o.has("squash") {
            fsx::write_file(&repo.git_dir.join("SQUASH_MSG"), squash_message(repo, &head, &theirs)?.as_bytes())?;
            cx.print(&format!("{}Squash commit -- not updating HEAD\n", msg))?;
            return Ok(0);
        }
        advance_head(repo, Some(head), theirs, &format!("merge {}: Fast-forward", arg))?;
        let st = super::difft::stat_text(repo, Some(&head_tree), &t)?;
        if !o.has("q") {
            cx.print(&msg)?;
            if !o.has("no-stat") && !o.has("n") {
                cx.write(&st)?;
            }
        }
        return Ok(0);
    }
    if o.has("ff-only") {
        bail!("Not possible to fast-forward, aborting.");
    }
    let mut cfg = Config::from(repo);
    for x in o.all("X") {
        match x.as_str() {
            "ours" => cfg.favor = Favor::Ours,
            "theirs" => cfg.favor = Favor::Theirs,
            "no-renames" => cfg.renames = false,
            "find-renames" => cfg.renames = true,
            _ => bail!("unknown strategy option: -X{}", x),
        }
    }
    let name = merge_name(repo, &arg)?;
    let into = match repo.refs.head_branch()? {
        Some(b) if b == "refs/heads/master" || b == "refs/heads/main" && repo.config.get("init.defaultbranch") == Some("main") => String::new(),
        Some(b) => format!(" into {}", crate::rev::short_ref(&b)),
        None => " into HEAD".into(),
    };
    let msg = match o.get("m") {
        Some(m) => format!("{}\n", m),
        None => format!("Merge {}{}\n", name, into),
    };
    let out = match o.get("s") {
        Some("ours") => Outcome { tree: head_tree, conflicts: Default::default(), messages: vec![] },
        Some("ort" | "recursive") | None => merge_commits(repo, &head, &theirs, ("HEAD", &arg), &cfg)?,
        Some(s) => bail!("Could not find merge strategy '{}'.", s),
    };
    checkout_outcome(repo, Some(&head_tree), &out, "merge")?;
    let mut text: String = out.messages.iter().map(|m| format!("{}\n", m)).collect();
    if o.has("squash") {
        fsx::write_file(&repo.git_dir.join("SQUASH_MSG"), squash_message(repo, &head, &theirs)?.as_bytes())?;
        text.push_str("Squash commit -- not updating HEAD\n");
        let clean = out.clean();
        cx.print(&text)?;
        return if clean { Ok(0) } else { Err(Error::exit(1)) };
    }
    if !out.clean() || o.has("no-commit") {
        let m = if out.clean() { msg } else { format!("{}{}", msg, conflict_comment(&out)) };
        fsx::write_file(&repo.git_dir.join("MERGE_MSG"), m.as_bytes())?;
        fsx::write_file(&repo.git_dir.join("MERGE_MODE"), if no_ff { b"no-ff" } else { b"" })?;
        fsx::write_file(&repo.git_dir.join("MERGE_HEAD"), format!("{}\n", theirs).as_bytes())?;
        if out.clean() {
            text.push_str("Automatic merge went well; stopped before committing as requested\n");
            cx.print(&text)?;
            return Ok(0);
        }
        text.push_str("Automatic merge failed; fix conflicts and then commit the result.\n");
        cx.print(&text)?;
        return Err(Error::exit(1));
    }
    let id = write_commit(repo, out.tree, vec![head, theirs], &repo.author()?, &repo.committer()?, super::commit::cleanup(&msg, false).as_bytes())?;
    let strat = if o.get("s") == Some("ours") { "ours" } else { "ort" };
    advance_head(repo, Some(head), id, &format!("merge {}: Merge made by the '{}' strategy.", arg, strat))?;
    text.push_str(&format!("Merge made by the '{}' strategy.\n", strat));
    let st = super::difft::stat_text(repo, Some(&head_tree), &out.tree)?;
    if !o.has("q") {
        cx.print(&text)?;
        if !o.has("no-stat") && !o.has("n") {
            cx.write(&st)?;
        }
    }
    Ok(0)
}

fn squash_message(repo: &Repo, head: &Oid, theirs: &Oid) -> Result<String> {
    let mut w = crate::walk::RevWalk::new(repo);
    w.push(*theirs);
    w.hide(*head);
    let mut s = String::from("Squashed commit of the following:\n");
    for c in w.run()? {
        let ci = repo.odb.commit(&c)?;
        s.push_str(&format!("\ncommit {}\n\n", c));
        String::from_utf8_lossy(&ci.message).lines().for_each(|l| s.push_str(&format!("    {}\n", l)));
    }
    Ok(s)
}

/// Throw away index and work tree changes made by a merge or pick.
pub fn abort_to_head(repo: &Repo, ix: &mut Index) -> Result<()> {
    let t = super::status::head_tree(repo)?;
    reset_hard(repo, ix, t.as_ref())?;
    ix.save(&repo.index_path())
}

/// Merge several clean heads one after another into one commit.
fn octopus(cx: &mut Cx, args: &[String]) -> Result<i32> {
    let repo = cx.repo()?;
    let Some(head) = repo.refs.head_id()? else { bail!("cannot octopus-merge into an unborn branch") };
    let head_tree = repo.odb.commit(&head)?.tree;
    let cfg = Config::from(repo);
    let h = History::new(repo);
    let mut parents = vec![head];
    let mut tree = head_tree;
    let mut names = Vec::new();
    for a in args {
        let c = crate::rev::parse_commit(repo, a)?;
        names.push(format!("'{}'", a));
        let bases = h.merge_bases(&c, &parents)?;
        if bases.contains(&c) {
            continue;
        }
        let base = match bases.first() {
            Some(b) => Some(h.info(b)?.tree),
            None => None,
        };
        let l = Labels { ours: "HEAD".into(), base: "base".into(), theirs: a.clone() };
        let out = merge_trees(repo, base.as_ref(), &tree, &h.info(&c)?.tree, &l, &cfg, 0)?;
        if !out.clean() {
            return Err(Error::with_code(2, "Should not be doing an octopus. Merge with strategy octopus failed."));
        }
        tree = out.tree;
        parents.push(c);
    }
    if parents.len() == 1 {
        say!(cx, "Already up to date.");
        return Ok(0);
    }
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    switch(repo, &mut ix, Some(&head_tree), &tree, "merge")?;
    ix.save(&repo.index_path())?;
    let last = names.pop().unwrap_or_default();
    let list = if names.is_empty() { last } else { format!("{} and {}", names.join(", "), last) };
    let id = write_commit(repo, tree, parents, &repo.author()?, &repo.committer()?, format!("Merge branches {}\n", list).as_bytes())?;
    advance_head(repo, Some(head), id, &format!("merge {}: Merge made by the 'octopus' strategy.", args.join(" ")))?;
    say!(cx, "Merge made by the 'octopus' strategy.");
    Ok(0)
}

pub fn merge_tree(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["write-tree", "name-only", "messages", "no-messages", "merge-base=", "allow-unrelated-histories"])?;
    let repo = cx.repo()?;
    let [a, b] = &o.args[..] else { bail!("usage: cairn merge-tree [--write-tree] <branch1> <branch2>") };
    let (x, y) = (crate::rev::parse_commit(repo, a)?, crate::rev::parse_commit(repo, b)?);
    let cfg = Config::from(repo);
    let out = match o.get("merge-base") {
        Some(m) => {
            let t = |s: &str| -> Result<Oid> { crate::rev::peel(repo, &crate::rev::parse(repo, s)?, Some(Kind::Tree)) };
            let l = Labels { ours: a.clone(), base: m.into(), theirs: b.clone() };
            merge_trees(repo, Some(&t(m)?), &t(a)?, &t(b)?, &l, &cfg, 0)?
        }
        None => merge_commits(repo, &x, &y, (a, b), &cfg)?,
    };
    let mut s = format!("{}\n", out.tree);
    for (p, st) in &out.conflicts {
        if o.has("name-only") {
            s.push_str(&format!("{}\n", super::quote_path(p)));
            continue;
        }
        for (stage, m, id) in st {
            s.push_str(&format!("{:06o} {} {}\t{}\n", m, id, stage, super::quote_path(p)));
        }
    }
    let show = !o.has("no-messages") && (o.has("messages") || !out.clean());
    if show {
        s.push('\n');
        out.messages.iter().for_each(|m| s.push_str(&format!("{}\n", m)));
    }
    let clean = out.clean();
    cx.print(&s)?;
    if clean {
        Ok(0)
    } else {
        Err(Error::exit(1))
    }
}

pub fn merge_file(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["p|stdout", "L=", "diff3", "zdiff3", "ours", "theirs", "union", "q|quiet", "marker-size=", "diff-algorithm="])?;
    let [a, b, c] = &o.args[..] else { bail!("usage: cairn merge-file [-p] <current> <base> <other>") };
    let rd = |p: &String| fsx::read(std::path::Path::new(p));
    let (da, db, dc) = (rd(a)?, rd(b)?, rd(c)?);
    let l = o.all("L");
    let name = |i: usize, d: &String| l.get(i).cloned().unwrap_or(d.clone());
    let (na, nb, nc) = (name(0, a), name(1, b), name(2, c));
    let m = MergeOpts {
        style: if o.has("zdiff3") { Style::Zdiff3 } else if o.has("diff3") { Style::Diff3 } else { Style::Merge },
        favor: if o.has("ours") { Favor::Ours } else if o.has("theirs") { Favor::Theirs } else if o.has("union") { Favor::Union } else { Favor::None },
        marker: o.get("marker-size").and_then(|s| s.parse().ok()).unwrap_or(7),
        ours: &na,
        base: &nb,
        theirs: &nc,
        algo: o.get("diff-algorithm").and_then(crate::diff::Algorithm::parse).unwrap_or_default(),
    };
    let (t, n) = text::merge(&db, &da, &dc, &m);
    if o.has("p") {
        cx.write(&t)?;
    } else {
        fsx::write_file(std::path::Path::new(a), &t)?;
    }
    if n > 0 {
        Err(Error::exit(n.min(127) as i32))
    } else {
        Ok(0)
    }
}
