//! worktree and sparse-checkout.

use super::{Cx, Opts};
use crate::bail;
use crate::config::{edit, Edit};
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::Oid;
use crate::index::Index;
use crate::refs::{RefBackend, RefVal, Refs, Update};
use crate::repo::Repo;
use crate::say;
use crate::wt::checkout::{apply_sparse, reset_hard};
use crate::wt::sparse::cone_patterns;
use std::path::PathBuf;

/// (path, HEAD id, branch ref) of every worktree, main first.
pub fn list(repo: &Repo) -> Result<Vec<(PathBuf, Option<Oid>, Option<String>)>> {
    let mut out = Vec::new();
    let open = |g: &PathBuf| Refs::new(repo.refs.backend, g.clone(), repo.common.clone(), repo.algo);
    let main = open(&repo.common);
    let bare = repo.config.get_bool("core.bare") == Some(true);
    let mp = if bare { repo.common.clone() } else { repo.common.parent().unwrap_or(&repo.common).to_path_buf() };
    out.push((mp, main.head_id()?, main.head_branch()?));
    let Ok(rd) = std::fs::read_dir(repo.common.join("worktrees")) else { return Ok(out) };
    let mut dirs: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for d in dirs {
        let Some(g) = fsx::read_opt(&d.join("gitdir"))? else { continue };
        let p = PathBuf::from(String::from_utf8_lossy(&g).trim());
        let r = open(&d);
        out.push((p.parent().unwrap_or(&p).to_path_buf(), r.head_id()?, r.head_branch()?));
    }
    Ok(out)
}

pub fn worktree(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let Some(sub) = argv.first() else { bail!("usage: cairn worktree (add|list|remove|prune)") };
    let o = Opts::parse(&argv[1..], &["b=", "B=", "d|detach", "f|force", "porcelain", "n|dry-run", "v", "q"])?;
    let repo = cx.repo()?;
    match sub.as_str() {
        "list" => {
            let mut s = String::new();
            let all = list(repo)?;
            let w = all.iter().map(|x| x.0.display().to_string().len()).max().unwrap_or(0);
            for (p, h, b) in all {
                let hs = h.unwrap_or(repo.algo.zero());
                if o.has("porcelain") {
                    s.push_str(&format!("worktree {}\nHEAD {}\n{}\n\n", p.display(), hs, b.map_or("detached".into(), |b| format!("branch {}", b))));
                } else {
                    let t = b.map_or("(detached HEAD)".into(), |b| format!("[{}]", crate::rev::short_ref(&b)));
                    s.push_str(&format!("{:w$}  {} {}\n", p.display(), repo.abbrev(&hs), t));
                }
            }
            cx.print(&s)?;
            Ok(0)
        }
        "add" => add(cx, &o),
        "remove" => {
            let Some(p) = o.args.first() else { bail!("worktree path required") };
            let full = std::env::current_dir()?.join(p).canonicalize().map_err(|_| crate::err!("'{}' is not a working tree", p))?;
            let sub = Repo::open(&full, &cx.over)?;
            if sub.git_dir == sub.common {
                bail!("'{}' is a main working tree", p);
            }
            let ix = Index::load(&sub.index_path(), sub.algo)?;
            let st = super::status::collect(&sub, &ix, crate::wt::status::Untracked::Normal, false, &Default::default())?;
            let clean = st.staged.is_empty() && st.unstaged.is_empty() && st.unmerged.is_empty() && st.untracked.is_empty();
            if !o.has("f") && !clean {
                bail!("'{}' contains modified or untracked files, use --force to delete it", p);
            }
            fsx::remove_tree(&full)?;
            fsx::remove_tree(&sub.git_dir)?;
            Ok(0)
        }
        "prune" => {
            if let Ok(rd) = std::fs::read_dir(repo.common.join("worktrees")) {
                for e in rd.flatten() {
                    let g = fsx::read_opt(&e.path().join("gitdir"))?.unwrap_or_default();
                    let p = PathBuf::from(String::from_utf8_lossy(&g).trim());
                    if !p.exists() && !e.path().join("locked").exists() && !o.has("n") {
                        fsx::remove_tree(&e.path())?;
                    }
                }
            }
            Ok(0)
        }
        s => bail!("unknown worktree subcommand: {}", s),
    }
}

fn add(cx: &mut Cx, o: &Opts) -> Result<i32> {
    let repo = cx.repo()?;
    let Some(p) = o.args.first() else { bail!("worktree path required") };
    let path = std::env::current_dir()?.join(p);
    if path.exists() && std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_some()) {
        bail!("'{}' already exists", p);
    }
    let base = path.file_name().map_or("worktree".into(), |n| n.to_string_lossy().into_owned());
    let start = o.args.get(1).cloned();
    let who = repo.committer()?.format();
    let mut branch = None;
    let id;
    if let Some(b) = o.get("b").or(o.get("B")) {
        let full = format!("refs/heads/{}", b);
        id = crate::rev::parse_commit(repo, start.as_deref().unwrap_or("HEAD"))?;
        let old = repo.refs.id(&full)?;
        if old.is_some() && o.has("b") {
            bail!("a branch named '{}' already exists", b);
        }
        repo.refs.transaction(vec![Update::set(&full, id, Some(old), Some((who, format!("branch: Created from {}", start.as_deref().unwrap_or("HEAD")))))])?;
        branch = Some(full);
    } else {
        let name = start.clone().unwrap_or(base.clone());
        let full = format!("refs/heads/{}", name);
        match repo.refs.id(&full)? {
            Some(x) if !o.has("d") => {
                if list(repo)?.iter().any(|w| w.2.as_deref() == Some(&full)) && !o.has("f") {
                    bail!("'{}' is already used by worktree", name);
                }
                id = x;
                branch = Some(full);
            }
            _ if start.is_none() => {
                id = crate::rev::parse_commit(repo, "HEAD")?;
                if !o.has("d") {
                    repo.refs.transaction(vec![Update::set(&full, id, Some(None), Some((who, "branch: Created from HEAD".into())))])?;
                    branch = Some(full);
                }
            }
            _ => id = crate::rev::parse_commit(repo, &name)?,
        }
    }
    let admin = repo.common.join("worktrees");
    fsx::mkdir_all(&admin)?;
    let mut name = base.clone();
    let mut k = 1;
    while admin.join(&name).exists() {
        name = format!("{}{}", base, k);
        k += 1;
    }
    let g = admin.join(&name);
    fsx::mkdir_all(&g)?;
    fsx::mkdir_all(&path)?;
    let path = path.canonicalize()?;
    fsx::write_file(&g.join("gitdir"), format!("{}\n", path.join(".git").display()).as_bytes())?;
    fsx::write_file(&g.join("commondir"), b"../..\n")?;
    fsx::write_file(&path.join(".git"), format!("gitdir: {}\n", g.display()).as_bytes())?;
    if repo.refs.backend == RefBackend::Reftable {
        fsx::write_file(&g.join("HEAD"), b"ref: refs/heads/.invalid\n")?;
        fsx::write_file(&g.join("refs/heads"), b"this repository uses the reftable format\n")?;
        fsx::mkdir_all(&g.join("reftable"))?;
        fsx::write_file(&g.join("reftable/tables.list"), b"")?;
        let r = Refs::new(RefBackend::Reftable, g.clone(), repo.common.clone(), repo.algo);
        match &branch {
            Some(b) => r.set_symref("HEAD", b, None)?,
            None => r.transaction(vec![Update { name: "HEAD".into(), new: Some(RefVal::Id(id)), expect: None, log: None }])?,
        }
    } else {
        let h = branch.as_ref().map_or(format!("{}\n", id), |b| format!("ref: {}\n", b));
        fsx::write_file(&g.join("HEAD"), h.as_bytes())?;
    }
    let sub = Repo::open(&path, &cx.over)?;
    let mut ix = Index::new(sub.algo);
    let t = sub.odb.commit(&id)?.tree;
    reset_hard(&sub, &mut ix, Some(&t))?;
    ix.save(&sub.index_path())?;
    let s = format!("HEAD is now at {} {}", sub.abbrev(&id), sub.odb.commit(&id)?.subject());
    if !o.has("q") {
        say!(cx, "{}", s);
    }
    Ok(0)
}

pub fn sparse(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let Some(sub) = argv.first() else { bail!("usage: cairn sparse-checkout (init|set|add|list|reapply|disable)") };
    let o = Opts::parse(&argv[1..], &["cone", "no-cone", "stdin", "skip-checks"])?;
    let repo = cx.repo()?;
    repo.wt()?;
    let file = repo.git_dir.join("info/sparse-checkout");
    let cfg = repo.config_path();
    let cone = match (o.has("cone"), o.has("no-cone")) {
        (true, _) => true,
        (_, true) => false,
        _ => repo.config.get_bool("core.sparsecheckoutcone").unwrap_or(true),
    };
    let mut args = o.args.clone();
    if o.has("stdin") {
        args.extend(std::io::read_to_string(std::io::stdin())?.lines().map(str::to_string));
    }
    // Directories currently selected in cone mode.
    let current = || -> Result<Vec<String>> {
        let t = String::from_utf8_lossy(&fsx::read_opt(&file)?.unwrap_or_default()).into_owned();
        let l: Vec<&str> = t.lines().collect();
        Ok(l.iter()
            .filter(|x| x.len() > 2 && x.starts_with('/') && x.ends_with('/') && !l.contains(&format!("!{}*/", x).as_str()))
            .map(|x| x.trim_matches('/').to_string())
            .collect())
    };
    match sub.as_str() {
        "list" => {
            if repo.config.get_bool("core.sparsecheckout") != Some(true) {
                bail!("this worktree is not sparse");
            }
            let s = if cone { current()?.iter().map(|d| format!("{}\n", d)).collect() } else { String::from_utf8_lossy(&fsx::read_opt(&file)?.unwrap_or_default()).into_owned() };
            cx.print(&s)?;
            return Ok(0);
        }
        "init" | "set" | "add" => {
            let text = if cone {
                let mut d = if sub == "set" { vec![] } else { current()? };
                d.extend(args);
                cone_patterns(&d)
            } else {
                let mut t = if sub == "add" { String::from_utf8_lossy(&fsx::read_opt(&file)?.unwrap_or_default()).into_owned() } else { String::new() };
                if sub == "init" && args.is_empty() {
                    t = "/*\n!/*/\n".into();
                }
                args.iter().for_each(|a| t.push_str(&format!("{}\n", a)));
                t
            };
            fsx::write_file(&file, text.as_bytes())?;
            edit(&cfg, "core.sparseCheckout", Edit::Set("true"))?;
            edit(&cfg, "core.sparseCheckoutCone", Edit::Set(if cone { "true" } else { "false" }))?;
        }
        "disable" => edit(&cfg, "core.sparseCheckout", Edit::Set("false"))?,
        "reapply" => {}
        s => return Err(Error::with_code(129, format!("unknown subcommand: `{}'", s))),
    }
    let repo = repo.reopen(&cx.over)?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    for p in apply_sparse(&repo, &mut ix)? {
        eprintln!("warning: '{}' has local changes and was left in place", String::from_utf8_lossy(&p));
    }
    ix.save(&repo.index_path())?;
    Ok(0)
}
