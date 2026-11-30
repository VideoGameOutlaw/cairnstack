//! rebase with interactive todo lists and autosquash.

use super::commit::{cleanup, clear_merge_state, edit_message};
use super::merge::{abort_to_head, checkout_outcome, conflict_comment};
use super::sequencer::pick_tree;
use super::{Cx, Opts};
use crate::bail;
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::Oid;
use crate::index::Index;
use crate::merge::text::Favor;
use crate::object::{Commit, Kind};
use crate::refs::{RefVal, Update};
use crate::repo::Repo;
use crate::walk::{History, Order, RevWalk};

#[derive(Clone, Debug)]
struct Step {
    cmd: String,
    id: Option<Oid>,
    rest: String,
}

impl Step {
    fn line(&self) -> String {
        match self.id {
            Some(i) => format!("{} {} {}\n", self.cmd, i, self.rest),
            None => format!("{} {}\n", self.cmd, self.rest),
        }
    }
}

fn parse_todo(repo: &Repo, t: &str) -> Result<Vec<Step>> {
    let mut v = Vec::new();
    for l in t.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (c, rest) = l.split_once(' ').unwrap_or((l, ""));
        let cmd = match c {
            "p" | "pick" => "pick",
            "r" | "reword" => "reword",
            "e" | "edit" => "edit",
            "s" | "squash" => "squash",
            "f" | "fixup" => "fixup",
            "d" | "drop" => "drop",
            "x" | "exec" => "exec",
            "b" | "break" => "break",
            "noop" => continue,
            _ => bail!("invalid command '{}' in rebase todo list", c),
        };
        if matches!(cmd, "exec" | "break") {
            v.push(Step { cmd: cmd.into(), id: None, rest: rest.into() });
            continue;
        }
        let (h, s) = rest.split_once(' ').unwrap_or((rest, ""));
        v.push(Step { cmd: cmd.into(), id: Some(crate::rev::parse_commit(repo, h)?), rest: s.into() });
    }
    Ok(v)
}

/// Move fixup!/squash! commits right after the commit they name.
fn autosquash(repo: &Repo, steps: Vec<Step>) -> Result<Vec<Step>> {
    let mut groups: Vec<Vec<Step>> = Vec::new();
    // Subject of every step already placed, with its group.
    let mut placed: Vec<(String, Oid, usize)> = Vec::new();
    for mut s in steps {
        let Some(id) = s.id else {
            groups.push(vec![s]);
            continue;
        };
        let subj = repo.odb.commit(&id)?.subject();
        let mut target = subj.as_str();
        let mut kind = None;
        while let Some((k, t)) = [("fixup! ", "fixup"), ("squash! ", "squash"), ("amend! ", "fixup")]
            .iter()
            .find_map(|(p, k)| target.strip_prefix(p).map(|t| (*k, t)))
        {
            kind = kind.or(Some(k));
            target = t.trim_start();
        }
        let hit = kind.and_then(|_| {
            placed
                .iter()
                .find(|p| p.0 == target)
                .or_else(|| placed.iter().find(|p| !target.contains(' ') && target.len() >= 4 && p.1.hex().starts_with(target)))
                .or_else(|| placed.iter().find(|p| p.0.starts_with(target)))
                .map(|p| p.2)
        });
        match (hit, kind) {
            (Some(g), Some(k)) => {
                s.cmd = k.into();
                groups[g].push(s);
                placed.push((subj.clone(), id, g));
            }
            _ => {
                groups.push(vec![s]);
                placed.push((subj.clone(), id, groups.len() - 1));
            }
        }
    }
    Ok(groups.into_iter().flatten().collect())
}

/// Identity of a change independent of its position, for dropping duplicates.
fn patch_id(repo: &Repo, c: &Commit) -> Result<Option<Oid>> {
    if c.parents.len() != 1 {
        return Ok(None);
    }
    let mut text = Vec::new();
    for d in super::log::commit_diff(repo, c, 0, &crate::diff::tree::all)? {
        text.extend_from_slice(d.old.as_ref().map_or(&b""[..], |s| &s.path));
        text.push(0);
        text.extend_from_slice(d.new.as_ref().map_or(&b""[..], |s| &s.path));
        text.push(0);
        let (a, b) = (super::difft::content(repo, d.old.as_ref())?, super::difft::content(repo, d.new.as_ref())?);
        let u = crate::diff::unified::unified(&a, &b, Default::default(), 3, &crate::diff::unified::PLAIN);
        text.extend(u.split(|&c| c == b'\n').filter(|l| !l.starts_with(b"@@")).flatten());
    }
    Ok(Some(repo.algo.digest(&text)))
}

fn dir(repo: &Repo) -> std::path::PathBuf {
    repo.git_dir.join("rebase-merge")
}

fn get(repo: &Repo, f: &str) -> Result<Option<String>> {
    Ok(fsx::read_opt(&dir(repo).join(f))?.map(|d| String::from_utf8_lossy(&d).trim_end().to_string()))
}

fn put(repo: &Repo, f: &str, s: &str) -> Result<()> {
    fsx::write_file(&dir(repo).join(f), format!("{}\n", s).as_bytes())
}

fn set_head(repo: &Repo, id: Oid, msg: &str) -> Result<()> {
    let who = repo.committer()?.format();
    repo.refs.transaction(vec![Update { name: "HEAD".into(), new: Some(RefVal::Id(id)), expect: None, log: Some((who, msg.into())) }])
}

pub fn rebase(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["i|interactive", "onto=", "abort", "continue", "skip", "quit", "autosquash", "no-autosquash", "root", "f|force-rebase|no-ff", "keep-empty", "x|exec=", "X=", "autostash", "empty=", "q|quiet", "m|merge", "reapply-cherry-picks", "no-keep-empty"],
    )?;
    let repo = cx.repo()?;
    let d = dir(repo);
    if o.has("abort") || o.has("quit") {
        if !d.exists() {
            bail!("no rebase in progress");
        }
        if o.has("abort") {
            let name = get(repo, "head-name")?.unwrap_or_default();
            let orig = get(repo, "orig-head")?.and_then(Oid::parse).ok_or_else(|| crate::err!("corrupt rebase state"))?;
            if name.starts_with("refs/") {
                let who = repo.committer()?.format();
                let cur = repo.refs.head_id()?.unwrap_or(orig);
                repo.refs.set_symref("HEAD", &name, Some((who, format!("rebase (abort): returning to {}", name), cur, orig)))?;
            } else {
                set_head(repo, orig, &format!("rebase (abort): returning to {}", orig))?;
            }
            let mut ix = Index::load(&repo.index_path(), repo.algo)?;
            abort_to_head(repo, &mut ix)?;
        }
        clear_merge_state(repo)?;
        fsx::remove_tree(&d)?;
        return Ok(0);
    }
    if o.has("continue") || o.has("skip") {
        if !d.exists() {
            bail!("no rebase in progress");
        }
        let mut ix = Index::load(&repo.index_path(), repo.algo)?;
        if o.has("skip") {
            abort_to_head(repo, &mut ix)?;
            clear_merge_state(repo)?;
            fsx::remove_if(&d.join("stopped"))?;
            fsx::remove_if(&d.join("amend"))?;
        } else {
            if !ix.unmerged().is_empty() {
                bail!("you must edit all merge conflicts and then mark them as resolved using git add");
            }
            finish_stopped(repo, &mut ix)?;
        }
        return run(cx);
    }
    if d.exists() {
        bail!("It seems that there is already a rebase-merge directory, and I wonder if you are in the middle of another rebase.");
    }
    let Some(head) = repo.refs.head_id()? else { bail!("cannot rebase an unborn branch") };
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    crate::wt::status::refresh(repo, &mut ix)?;
    let ht = repo.odb.commit(&head)?.tree;
    if !crate::wt::status::diff_files(repo, &ix, &|_, _| true)?.is_empty() {
        return Err(Error::with_code(1, "cannot rebase: You have unstaged changes.\nPlease commit or stash them."));
    }
    if !crate::wt::status::diff_index(repo, Some(&ht), &ix, &|_, _| true)?.is_empty() {
        return Err(Error::with_code(1, "cannot rebase: Your index contains uncommitted changes.\nPlease commit or stash them."));
    }
    let mut args = o.args.clone();
    let root = o.has("root");
    let upstream = if root { None } else if args.is_empty() { Some("@{upstream}".to_string()) } else { Some(args.remove(0)) };
    if let Some(b) = args.first() {
        let full = format!("refs/heads/{}", b);
        let id = crate::rev::parse_commit(repo, b)?;
        let is_branch = repo.refs.id(&full)?.is_some();
        super::branch::move_to(repo, id, is_branch.then_some(full.as_str()), b, false)?;
    }
    let head = repo.refs.head_id()?.unwrap_or(head);
    let head_name = repo.refs.head_branch()?.unwrap_or_else(|| "detached HEAD".into());
    let up = match &upstream {
        Some(u) => Some(crate::rev::parse_commit(repo, u)?),
        None => None,
    };
    let onto_name = o.get("onto").map(str::to_string).or(upstream.clone());
    let Some(onto_name) = onto_name else { bail!("--root needs --onto here") };
    let onto = match onto_name.split_once("...") {
        Some((a, b)) => {
            let (x, y) = (crate::rev::parse_commit(repo, if a.is_empty() { "HEAD" } else { a })?, crate::rev::parse_commit(repo, if b.is_empty() { "HEAD" } else { b })?);
            History::new(repo).merge_bases(&x, &[y])?.first().copied().ok_or_else(|| crate::err!("no merge base"))?
        }
        None => crate::rev::parse_commit(repo, &onto_name)?,
    };
    // Commits to replay: in HEAD, not upstream, merges dropped, oldest first.
    let mut w = RevWalk::new(repo);
    w.push(head);
    if let Some(u) = up {
        w.hide(u);
    }
    w.order = Order::Topo;
    w.reverse = true;
    let list = w.run()?;
    let h = History::new(repo);
    let mut theirs = std::collections::HashSet::new();
    if let (Some(u), false) = (up, o.has("reapply-cherry-picks")) {
        let mut w = RevWalk::new(repo);
        w.push(u);
        w.hide(head);
        for c in w.run()? {
            theirs.extend(patch_id(repo, &repo.odb.commit(&c)?)?);
        }
    }
    let mut steps = Vec::new();
    for c in &list {
        let ci = repo.odb.commit(c)?;
        if ci.parents.len() > 1 || patch_id(repo, &ci)?.is_some_and(|p| theirs.contains(&p) && !theirs.is_empty() && !is_empty(repo, &ci)) {
            continue;
        }
        steps.push(Step { cmd: "pick".into(), id: Some(*c), rest: ci.subject() });
    }
    let squash = o.has("autosquash") || (o.has("i") && repo.config.get_bool("rebase.autosquash") == Some(true));
    if squash && !o.has("no-autosquash") {
        steps = autosquash(repo, steps)?;
    }
    if !o.all("x").is_empty() {
        let mut v = Vec::new();
        for (k, s) in steps.iter().enumerate() {
            v.push(s.clone());
            let next_folds = steps.get(k + 1).is_some_and(|n| matches!(n.cmd.as_str(), "fixup" | "squash"));
            if !next_folds {
                v.extend(o.all("x").iter().map(|x| Step { cmd: "exec".into(), id: None, rest: x.clone() }));
            }
        }
        steps = v;
    }
    // Nothing to do when the branch already sits on top of `onto`.
    let linear = list.iter().all(|c| h.info(c).is_ok_and(|i| i.parents.len() <= 1));
    if up == Some(onto) && linear && !o.has("i") && !o.has("f") && o.all("x").is_empty() && !squash && h.is_ancestor(&onto, &head)? && steps.len() == list.len() {
        let msg = format!("Current branch {} is up to date.", crate::rev::short_ref(&head_name));
        crate::say!(cx, "{}", msg);
        return Ok(0);
    }
    if o.has("i") {
        let mut t: String = steps.iter().map(Step::line).collect();
        if t.is_empty() {
            t = "noop\n".into();
        }
        let p = repo.git_dir.join("cairn-rebase-todo");
        fsx::write_file(&p, t.as_bytes())?;
        let ed = std::env::var("GIT_SEQUENCE_EDITOR").ok().or_else(|| repo.config.get("sequence.editor").map(str::to_string));
        match ed {
            Some(e) if e != ":" => {
                if !std::process::Command::new("sh").arg("-c").arg(format!("{} \"$@\"", e)).arg(&e).arg(&p).status()?.success() {
                    bail!("there was a problem with the sequence editor");
                }
            }
            Some(_) => {}
            None => super::edit_file(repo, &p)?,
        }
        steps = parse_todo(repo, &String::from_utf8_lossy(&fsx::read(&p)?))?;
        fsx::remove_if(&p)?;
        if steps.is_empty() {
            bail!("nothing to do");
        }
    }
    let t = repo.odb.commit(&onto)?.tree;
    let cur = repo.odb.commit(&head)?.tree;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    crate::wt::checkout::switch(repo, &mut ix, Some(&cur), &t, "checkout")?;
    ix.save(&repo.index_path())?;
    super::reset::set_orig_head(repo, head)?;
    fsx::mkdir_all(&d)?;
    put(repo, "head-name", &head_name)?;
    put(repo, "orig-head", &head.hex())?;
    put(repo, "onto", &onto.hex())?;
    put(repo, "interactive", "")?;
    fsx::write_file(&d.join("git-rebase-todo"), steps.iter().map(Step::line).collect::<String>().as_bytes())?;
    set_head(repo, onto, &format!("rebase (start): checkout {}", onto_name))?;
    run(cx)
}

fn is_empty(repo: &Repo, c: &Commit) -> bool {
    c.parents.first().and_then(|p| repo.odb.commit(p).ok()).is_some_and(|p| p.tree == c.tree)
}

/// Commit what the user resolved after a stop.
fn finish_stopped(repo: &Repo, ix: &mut Index) -> Result<()> {
    let d = dir(repo);
    crate::wt::status::refresh(repo, ix)?;
    let tree = ix.write_tree(&repo.odb)?;
    ix.save(&repo.index_path())?;
    let Some(head) = repo.refs.head_id()? else { bail!("corrupt rebase state") };
    let hc = repo.odb.commit(&head)?;
    if let Some(line) = get(repo, "stopped")? {
        let mut it = line.splitn(2, ' ');
        let (cmd, id) = (it.next().unwrap_or("pick").to_string(), it.next().and_then(Oid::parse));
        let Some(id) = id else { bail!("corrupt rebase state") };
        let c = repo.odb.commit(&id)?;
        if tree != hc.tree || matches!(cmd.as_str(), "fixup" | "squash") {
            let msg = match fsx::read_opt(&repo.git_dir.join("MERGE_MSG"))? {
                Some(m) => cleanup(&String::from_utf8_lossy(&m), true),
                None => String::from_utf8_lossy(&c.message).into_owned(),
            };
            conclude(repo, &cmd, head, tree, &c, &msg, "continue")?;
        }
    } else if get(repo, "amend")?.is_some() && tree != hc.tree {
        amend(repo, head, &hc, tree, &hc.message, "rebase (edit)")?;
    }
    fsx::remove_if(&d.join("stopped"))?;
    fsx::remove_if(&d.join("amend"))?;
    clear_merge_state(repo)
}

fn amend(repo: &Repo, _head: Oid, old: &Commit, tree: Oid, msg: &[u8], log: &str) -> Result<Oid> {
    let c = Commit { tree, committer: repo.committer()?.format().into_bytes(), message: msg.to_vec(), ..old.clone() };
    let id = repo.odb.write(Kind::Commit, &c.serialize())?;
    set_head(repo, id, &format!("{}: {}", log, c.subject()))?;
    Ok(id)
}

/// Record a step's result as a commit, folding into HEAD for fixup and squash.
fn conclude(repo: &Repo, cmd: &str, head: Oid, tree: Oid, c: &Commit, msg: &str, how: &str) -> Result<()> {
    let hc = repo.odb.commit(&head)?;
    match cmd {
        "fixup" => {
            amend(repo, head, &hc, tree, &hc.message, "rebase (fixup)")?;
        }
        "squash" => {
            let joined = format!("{}\n\n{}", String::from_utf8_lossy(&hc.message).trim_end(), String::from_utf8_lossy(&c.message).trim_end());
            // Subjects that only name the target are noise in the combined text.
            let clean: String = joined.lines().filter(|l| !l.starts_with("squash! ")).map(|l| format!("{}\n", l)).collect();
            let text = if std::env::var("GIT_EDITOR").is_ok_and(|e| e != ":" && e != "true") { edit_message(repo, &clean)? } else { cleanup(&clean, false) };
            amend(repo, head, &hc, tree, text.as_bytes(), "rebase (squash)")?;
        }
        _ => {
            let n = Commit {
                tree,
                parents: vec![head],
                author: c.author.clone(),
                committer: repo.committer()?.format().into_bytes(),
                extra: vec![],
                message: msg.as_bytes().to_vec(),
            };
            let id = repo.odb.write(Kind::Commit, &n.serialize())?;
            set_head(repo, id, &format!("rebase ({}): {}", how, n.subject()))?;
        }
    }
    Ok(())
}

/// Execute the remaining todo list.
fn run(cx: &mut Cx) -> Result<i32> {
    let mut text = String::new();
    loop {
        let repo = cx.repo()?;
        let d = dir(repo);
        let todo = d.join("git-rebase-todo");
        let mut steps = parse_todo(repo, &String::from_utf8_lossy(&fsx::read(&todo)?))?;
        if steps.is_empty() {
            break;
        }
        let s = steps.remove(0);
        fsx::write_file(&todo, steps.iter().map(Step::line).collect::<String>().as_bytes())?;
        let Some(head) = repo.refs.head_id()? else { bail!("corrupt rebase state") };
        let stop = |text: &str, m: String| -> Result<i32> {
            print!("{}", text);
            eprintln!("{}", m);
            Err(Error::exit(1))
        };
        match (s.cmd.as_str(), s.id) {
            ("drop", _) => continue,
            ("break", _) => {
                cx.print(&text)?;
                return Ok(0);
            }
            ("exec", _) => {
                let ok = std::process::Command::new("sh").arg("-c").arg(&s.rest).current_dir(repo.wt()?).status()?.success();
                if !ok {
                    return stop(&text, format!("warning: execution failed: {}", s.rest));
                }
                continue;
            }
            (cmd, Some(id)) => {
                let c = repo.odb.commit(&id)?;
                let fold = matches!(cmd, "fixup" | "squash");
                // A commit already in place is kept as is.
                if c.parents == [head] && matches!(cmd, "pick" | "edit" | "reword") {
                    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
                    let ht = repo.odb.commit(&head)?.tree;
                    crate::wt::checkout::switch(repo, &mut ix, Some(&ht), &c.tree, "checkout")?;
                    ix.save(&repo.index_path())?;
                    set_head(repo, id, &format!("rebase ({}): {}", cmd, c.subject()))?;
                } else {
                    let out = pick_tree(repo, &head, &id, false, (c.parents.len() > 1).then_some(1), Favor::None)?;
                    let ht = repo.odb.commit(&head)?.tree;
                    checkout_outcome(repo, Some(&ht), &out, "merge")?;
                    out.messages.iter().for_each(|m| text.push_str(&format!("{}\n", m)));
                    let msg = String::from_utf8_lossy(&c.message).into_owned();
                    if !out.clean() {
                        fsx::write_file(&repo.git_dir.join("MERGE_MSG"), format!("{}{}", msg, conflict_comment(&out)).as_bytes())?;
                        put(repo, "stopped", &format!("{} {}", cmd, id))?;
                        repo.refs.transaction(vec![Update::set("REBASE_HEAD", id, None, None)])?;
                        return stop(&text, format!("error: could not apply {}... {}", repo.abbrev(&id), c.subject()));
                    }
                    if out.tree == ht && !fold && !is_empty(repo, &c) {
                        text.push_str(&format!("dropping {} {} -- patch contents already upstream\n", id, c.subject()));
                        continue;
                    }
                    conclude(repo, cmd, head, out.tree, &c, &msg, cmd)?;
                }
                if cmd == "reword" {
                    let Some(h) = repo.refs.head_id()? else { bail!("corrupt rebase state") };
                    let hc = repo.odb.commit(&h)?;
                    let m = edit_message(repo, &String::from_utf8_lossy(&hc.message))?;
                    amend(repo, h, &hc, hc.tree, m.as_bytes(), "rebase (reword)")?;
                }
                if cmd == "edit" {
                    put(repo, "amend", "")?;
                    return Ok(stop(&text, format!("Stopped at {}...  {}", repo.abbrev(&id), c.subject())).map_or(0, |x| x));
                }
            }
            _ => bail!("corrupt rebase todo list"),
        }
    }
    let repo = cx.repo()?;
    let name = get(repo, "head-name")?.unwrap_or_default();
    let onto = get(repo, "onto")?.unwrap_or_default();
    let orig = get(repo, "orig-head")?.and_then(Oid::parse);
    let Some(head) = repo.refs.head_id()? else { bail!("corrupt rebase state") };
    if name.starts_with("refs/") {
        let who = repo.committer()?.format();
        repo.refs.transaction(vec![Update::set(&name, head, Some(orig), Some((who.clone(), format!("rebase (finish): {} onto {}", name, onto))))])?;
        repo.refs.set_symref("HEAD", &name, Some((who, format!("rebase (finish): returning to {}", name), head, head)))?;
    }
    fsx::remove_tree(&dir(repo))?;
    fsx::remove_if(&repo.git_dir.join("REBASE_HEAD"))?;
    cx.print(&text)?;
    cx.flush();
    eprintln!("Successfully rebased and updated {}.", name);
    Ok(0)
}
