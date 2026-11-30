//! clone, fetch, push, pull, remote, ls-remote and the server commands.

use super::{Cx, Opts};
use crate::bail;
use crate::config::{edit, edit_section, Edit};
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::net::client::{check_connected, Client, RemoteRef};
use crate::net::push::{absolute, push as send, Cmd};
use crate::net::refspec::Refspec;
use crate::net::{http, receive, upload};
use crate::object::Kind;
use crate::refs::Update;
use crate::repo::{init, InitOpts, Repo};
use crate::say;
use crate::walk::History;
use std::path::{Path, PathBuf};

fn remote_url(repo: &Repo, name: &str) -> Result<String> {
    Ok(match repo.config.get(&format!("remote.{}.url", name)) {
        Some(u) => absolute(repo, u),
        None if name.contains('/') || Path::new(name).exists() => name.to_string(),
        None => bail!("'{}' does not appear to be a git repository", name),
    })
}

fn default_remote(repo: &Repo) -> Result<String> {
    let b = repo.refs.head_branch()?.unwrap_or_default();
    Ok(repo.config.get(&format!("branch.{}.remote", crate::rev::short_ref(&b))).unwrap_or("origin").to_string())
}

fn prefixes(specs: &[Refspec], tags: bool) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for s in specs {
        match s.src.split_once('*') {
            Some((a, _)) => v.push(a.to_string()),
            None if s.src.starts_with("refs/") || s.src == "HEAD" => v.push(s.src.clone()),
            None => {
                for p in ["", "refs/", "refs/tags/", "refs/heads/"] {
                    v.push(format!("{}{}", p, s.src));
                }
            }
        }
    }
    if tags {
        v.push("refs/tags/".into());
    }
    v
}

/// The advertised ref a short source name means.
fn find_src<'a>(refs: &'a [RemoteRef], src: &str) -> Option<&'a RemoteRef> {
    ["", "refs/", "refs/tags/", "refs/heads/"].iter().find_map(|p| refs.iter().find(|r| r.name == format!("{}{}", p, src)))
}

pub fn clone(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["bare", "depth=", "filter=", "b|branch=", "single-branch", "no-single-branch", "n|no-checkout", "o|origin=", "q|quiet", "u|upload-pack=", "mirror", "no-tags", "ref-format=", "sparse", "no-local", "l|local"],
    )?;
    let Some(url) = o.args.first() else { bail!("You must specify a repository to clone.") };
    let bare = o.has("bare") || o.has("mirror");
    let trimmed = url.trim_end_matches('/').trim_end_matches("/.git");
    let mut base = trimmed.rsplit('/').next().unwrap_or(trimmed).trim_end_matches(".git").to_string();
    if bare {
        base.push_str(".git");
    }
    let dir = PathBuf::from(o.args.get(1).cloned().unwrap_or(base));
    if dir.exists() && std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some()) {
        bail!("destination path '{}' already exists and is not an empty directory.", dir.display());
    }
    let full = match url.contains("://") {
        true => url.clone(),
        false => std::env::current_dir()?.join(url).canonicalize().map_err(|_| crate::err!("repository '{}' does not exist", url))?.to_string_lossy().into_owned(),
    };
    let mut c = Client::connect(&full, o.get("u"))?;
    let refs = c.ls_refs(&["HEAD".into(), "refs/heads/".into(), "refs/tags/".into()])?;
    let head = refs.iter().find(|r| r.name == "HEAD");
    let branch = head.and_then(|h| h.symref.as_deref()).map_or("master", crate::rev::short_ref).to_string();
    let existed = dir.exists();
    let run = |c: &mut Client| -> Result<()> {
        let g = init(&dir, &InitOpts { bare, algo: c.algo, reftable: o.get("ref-format") == Some("reftable"), branch: branch.clone() })?;
        let cfg = g.join("config");
        let origin = o.get("o").unwrap_or("origin");
        let set = |k: &str, v: &str| edit(&cfg, k, Edit::Set(v));
        set(&format!("remote.{}.url", origin), &full)?;
        let want_branch = o.get("b").unwrap_or(&branch).to_string();
        let single = (o.has("single-branch") || o.has("depth")) && !o.has("no-single-branch");
        let spec = if o.has("mirror") {
            "+refs/*:refs/*".to_string()
        } else if single {
            format!("+refs/heads/{b}:refs/remotes/{o}/{b}", b = want_branch, o = origin)
        } else {
            format!("+refs/heads/*:refs/remotes/{}/*", origin)
        };
        if !bare || o.has("mirror") {
            set(&format!("remote.{}.fetch", origin), &spec)?;
        }
        if let Some(f) = o.get("filter") {
            set("core.repositoryformatversion", "1")?;
            set("extensions.partialclone", origin)?;
            set(&format!("remote.{}.promisor", origin), "true")?;
            set(&format!("remote.{}.partialclonefilter", origin), f)?;
            if let Some(u) = o.get("u") {
                set(&format!("remote.{}.uploadpack", origin), u)?;
            }
        }
        let repo = Repo::open(&dir, &cx.over)?;
        crate::net::promisor::install(&repo);
        let rs = Refspec::parse(if bare && !o.has("mirror") { "+refs/heads/*:refs/heads/*" } else { &spec })?;
        let mut ups = Vec::new();
        let mut wants = Vec::new();
        for r in &refs {
            let Some(id) = r.id else { continue };
            if let Some(d) = rs.map(&r.name) {
                wants.push(id);
                ups.push(Update::set(&d, id, None, None));
            } else if r.name.starts_with("refs/tags/") && !o.has("no-tags") && !single {
                wants.push(id);
                ups.push(Update::set(&r.name, id, None, None));
            }
        }
        let depth = match o.get("depth") {
            Some(d) => Some(d.parse::<u32>().ok().filter(|d| *d > 0).ok_or_else(|| crate::err!("depth {} is not a positive number", d))?),
            None => None,
        };
        // A detached or tag target must be fetched as well.
        let target = find_src(&refs, &format!("refs/heads/{}", want_branch)).or_else(|| find_src(&refs, &format!("refs/tags/{}", want_branch)));
        if o.has("b") && target.is_none() {
            bail!("Remote branch {} not found in upstream {}", want_branch, origin);
        }
        wants.extend(target.and_then(|t| t.id));
        if let (Some(h), None) = (head.and_then(|h| h.id), head.and_then(|h| h.symref.as_ref())) {
            wants.push(h);
        }
        c.fetch(&repo, &wants, depth, o.get("filter"), false)?;
        check_connected(&repo, &wants, &[])?;
        repo.refs.transaction(ups)?;
        let who = repo.committer().map(|i| i.format()).unwrap_or_else(|_| format!("cairn <cairn@localhost> {} +0000", crate::date::now()));
        let log = Some((who, format!("clone: from {}", full)));
        let mut co = None;
        match target {
            Some(t) if t.name.starts_with("refs/heads/") => {
                if let Some(id) = t.id {
                    if !bare {
                        repo.refs.set_symref("HEAD", &t.name, None)?;
                        repo.refs.transaction(vec![Update::set(&t.name, id, None, log)])?;
                        let full_up = format!("refs/remotes/{}/{}", origin, want_branch);
                        super::branch::set_tracking(&repo, &want_branch, &full_up)?;
                    } else {
                        repo.refs.set_symref("HEAD", &t.name, None)?;
                    }
                    co = Some(id);
                }
            }
            _ => {
                if let Some(id) = target.and_then(|t| t.id).or(head.filter(|h| h.symref.is_none()).and_then(|h| h.id)) {
                    let id = crate::rev::peel(&repo, &id, Some(Kind::Commit))?;
                    repo.refs.transaction(vec![Update { name: "HEAD".into(), new: Some(crate::refs::RefVal::Id(id)), expect: None, log }])?;
                    co = Some(id);
                }
            }
        }
        if !bare && !o.has("mirror") && head.is_some_and(|h| h.symref.is_some() && h.id.is_some()) && (!single || want_branch == branch) {
            repo.refs.set_symref(&format!("refs/remotes/{}/HEAD", origin), &format!("refs/remotes/{}/{}", origin, branch), None)?;
        }
        if let (Some(id), false) = (co, bare || o.has("n")) {
            let mut ix = crate::index::Index::new(repo.algo);
            let t = repo.odb.commit(&id)?.tree;
            crate::wt::checkout::reset_hard(&repo, &mut ix, Some(&t))?;
            ix.save(&repo.index_path())?;
        }
        Ok(())
    };
    if !o.has("q") {
        eprintln!("Cloning into '{}'...", dir.display());
    }
    let r = run(&mut c);
    if r.is_err() && !existed {
        let _ = std::fs::remove_dir_all(&dir);
    }
    if r.is_ok() && refs.is_empty() && !o.has("q") {
        eprintln!("warning: You appear to have cloned an empty repository.");
    }
    r.map(|_| 0)
}

pub fn ls_remote(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["heads|h|branches", "tags|t", "symref", "refs", "q", "upload-pack="])?;
    let name = o.args.first().cloned().unwrap_or("origin".into());
    let _ = cx.load();
    let url = match cx.repo() {
        Ok(r) => remote_url(r, &name)?,
        Err(_) => name,
    };
    let mut pre = Vec::new();
    if o.has("heads") {
        pre.push("refs/heads/".to_string());
    }
    if o.has("tags") {
        pre.push("refs/tags/".to_string());
    }
    for r in Client::connect(&url, o.get("upload-pack"))?.ls_refs(&pre)? {
        let Some(id) = r.id else { continue };
        if !o.args[1.min(o.args.len())..].is_empty() && !o.args[1..].iter().any(|p| r.name == *p || r.name.ends_with(&format!("/{}", p))) {
            continue;
        }
        if let (Some(s), true) = (&r.symref, o.has("symref")) {
            say!(cx, "ref: {}\t{}", s, r.name);
        }
        say!(cx, "{}\t{}", id, r.name);
        if let (Some(p), false) = (r.peeled, o.has("refs")) {
            say!(cx, "{}\t{}^{{}}", p, r.name);
        }
    }
    Ok(0)
}

pub fn fetch(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["all", "depth=", "deepen=", "unshallow", "p|prune", "t|tags", "n|no-tags", "f|force", "q|quiet", "filter=", "upload-pack=", "v|verbose", "refetch"],
    )?;
    let repo = cx.repo()?;
    let names = if o.has("all") {
        repo.config.subsections("remote")
    } else {
        vec![o.args.first().cloned().map_or_else(|| default_remote(repo), Ok)?]
    };
    let mut text = String::new();
    for n in &names {
        text.push_str(&fetch_one(repo, n, &o, if o.has("all") { &[] } else { &o.args[1.min(o.args.len())..] })?);
    }
    if !o.has("q") {
        eprint!("{}", text);
    }
    Ok(0)
}

fn fetch_one(repo: &Repo, name: &str, o: &Opts, specs: &[String]) -> Result<String> {
    let url = remote_url(repo, name)?;
    let conf: Vec<Refspec> = repo.config.get_all(&format!("remote.{}.fetch", name)).into_iter().map(Refspec::parse).collect::<Result<_>>()?;
    let given: Vec<Refspec> = specs.iter().map(|s| Refspec::parse(s)).collect::<Result<_>>()?;
    let use_specs = if given.is_empty() { conf.clone() } else { given.clone() };
    let cmd = o.get("upload-pack").map(str::to_string).or(repo.config.get(&format!("remote.{}.uploadpack", name)).map(str::to_string));
    let mut c = Client::connect(&url, cmd.as_deref())?;
    if c.algo != repo.algo {
        bail!("mismatched algorithms: client {}; server {}", repo.algo.name(), c.algo.name());
    }
    let mut pre = prefixes(&use_specs, !o.has("n"));
    if use_specs.is_empty() {
        pre.push("HEAD".into());
    }
    let refs = c.ls_refs(&pre)?;
    // (source name, id, destination, forced)
    let mut plan: Vec<(String, Oid, Option<String>, bool)> = Vec::new();
    for s in &use_specs {
        if s.src.contains('*') {
            for r in &refs {
                if let (Some(id), Some(d)) = (r.id, s.map(&r.name)) {
                    plan.push((r.name.clone(), id, Some(d), s.force));
                }
            }
            continue;
        }
        let src = if s.src.is_empty() { "HEAD" } else { &s.src };
        let Some(r) = find_src(&refs, src).filter(|r| r.id.is_some()) else {
            bail!("couldn't find remote ref {}", src);
        };
        let id = r.id.unwrap_or(repo.algo.zero());
        let dst = s.dst.as_ref().filter(|d| !d.is_empty()).map(|d| {
            if d.starts_with("refs/") {
                d.clone()
            } else if r.name.starts_with("refs/tags/") {
                format!("refs/tags/{}", d)
            } else {
                format!("refs/heads/{}", d)
            }
        });
        plan.push((r.name.clone(), id, dst, s.force));
        // Opportunistic update of the remote-tracking ref.
        if !given.is_empty() {
            for k in &conf {
                if let Some(d) = k.map(&r.name) {
                    plan.push((r.name.clone(), id, Some(d), k.force));
                }
            }
        }
    }
    if use_specs.is_empty() {
        if let Some(id) = refs.iter().find(|r| r.name == "HEAD").and_then(|r| r.id) {
            plan.push(("HEAD".into(), id, None, false));
        }
    }
    let mut wants: Vec<Oid> = plan.iter().map(|p| p.1).collect();
    if o.has("t") {
        for r in refs.iter().filter(|r| r.name.starts_with("refs/tags/")) {
            if let Some(id) = r.id {
                wants.push(id);
                plan.push((r.name.clone(), id, Some(r.name.clone()), false));
            }
        }
    }
    let depth = match (o.get("depth").or(o.get("deepen")), o.has("unshallow")) {
        (_, true) => Some(0x7fff_ffff),
        (Some(d), _) => Some(d.parse().map_err(|_| crate::err!("invalid depth '{}'", d))?),
        _ => None,
    };
    let filter = o.get("filter").or(repo.config.get(&format!("remote.{}.partialclonefilter", name))).map(str::to_string);
    let known: Vec<Oid> = repo.refs.list("refs/")?.into_iter().map(|x| x.1).collect();
    let need: Vec<Oid> = wants.iter().filter(|w| depth.is_some() || !repo.odb.has(w)).copied().collect();
    if !need.is_empty() {
        c.fetch(repo, &need, depth, filter.as_deref(), false)?;
    }
    check_connected(repo, &wants, &known)?;
    // Follow tags that point into what we now have.
    if !o.has("n") && !o.has("t") && plan.iter().any(|p| p.2.is_some()) {
        let mut extra = Vec::new();
        for r in refs.iter().filter(|r| r.name.starts_with("refs/tags/")) {
            let Some(id) = r.id else { continue };
            let target = r.peeled.unwrap_or(id);
            if repo.refs.id(&r.name)?.is_none() && repo.odb.has(&target) {
                extra.push(id);
                plan.push((r.name.clone(), id, Some(r.name.clone()), false));
            }
        }
        let miss: Vec<Oid> = extra.into_iter().filter(|x| !repo.odb.has(x)).collect();
        if !miss.is_empty() {
            Client::connect(&url, cmd.as_deref())?.fetch(repo, &miss, None, filter.as_deref(), false)?;
        }
    }
    let who = repo.committer().map(|i| i.format()).unwrap_or_else(|_| format!("cairn <cairn@localhost> {} +0000", crate::date::now()));
    let mut text = String::new();
    let mut rejected = false;
    let h = History::new(repo);
    let mut done = std::collections::HashSet::new();
    for (src, id, dst, force) in &plan {
        let Some(d) = dst else { continue };
        if !done.insert(d.clone()) {
            continue;
        }
        let old = repo.refs.id(d)?;
        let short = crate::rev::short_ref(d);
        if old == Some(*id) {
            continue;
        }
        if !repo.is_bare() && repo.refs.head_branch()?.as_deref() == Some(d) && !given.is_empty() {
            bail!("refusing to fetch into branch '{}' checked out at '{}'", d, repo.wt()?.display());
        }
        let ff = match old {
            None => true,
            Some(x) if d.starts_with("refs/tags/") => x == *id,
            Some(x) => h.is_ancestor(&x, id).unwrap_or(false),
        };
        if !ff && !force && !o.has("f") {
            text.push_str(&format!(" ! [rejected]        {} -> {}  (non-fast-forward)\n", crate::rev::short_ref(src), short));
            rejected = true;
            continue;
        }
        let what = if old.is_none() { "storing head" } else if ff { "fast-forward" } else { "forced-update" };
        repo.refs.transaction(vec![Update::set(d, *id, Some(old), Some((who.clone(), format!("fetch {}: {}", name, what))))])?;
        let tag = match old {
            None if d.starts_with("refs/tags/") => " * [new tag]         ".to_string(),
            None => " * [new branch]      ".to_string(),
            Some(x) => format!("   {}..{}  ", repo.abbrev(&x), repo.abbrev(id)),
        };
        text.push_str(&format!("{}{} -> {}\n", tag, crate::rev::short_ref(src), short));
    }
    if o.has("p") {
        let live: std::collections::HashSet<String> = plan.iter().filter_map(|p| p.2.clone()).collect();
        for (n, id) in repo.refs.list("refs/remotes/")? {
            let covered = conf.iter().any(|k| k.dst.as_ref().is_some_and(|d| Refspec { force: false, src: d.clone(), dst: None }.matches(&n)));
            if covered && !live.contains(&n) && !n.ends_with("/HEAD") {
                repo.refs.transaction(vec![Update::delete(&n, Some(id))])?;
                text.push_str(&format!(" - [deleted]         (none)     -> {}\n", crate::rev::short_ref(&n)));
            }
        }
    }
    // FETCH_HEAD: the upstream branch (or explicit refs) first, others not-for-merge.
    let cur = repo.refs.head_branch()?.unwrap_or_default();
    let bm = repo.config.get(&format!("branch.{}.merge", crate::rev::short_ref(&cur))).map(str::to_string);
    let mut fh = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (src, id, _, _) in plan.iter().filter(|p| !p.0.starts_with("refs/tags/") || !given.is_empty()) {
        if !seen.insert(src.clone()) {
            continue;
        }
        let merge = if given.is_empty() { bm.as_deref() == Some(src) || src == "HEAD" } else { true };
        let kind = if src == "HEAD" {
            String::new()
        } else if src.starts_with("refs/tags/") {
            format!("tag '{}' of ", crate::rev::short_ref(src))
        } else {
            format!("branch '{}' of ", crate::rev::short_ref(src))
        };
        fh.push((!merge, format!("{}\t{}\t{}{}\n", id, if merge { "" } else { "not-for-merge" }, kind, url)));
    }
    fh.sort_by_key(|x| x.0);
    crate::fsx::write_file(&repo.git_dir.join("FETCH_HEAD"), fh.into_iter().map(|x| x.1).collect::<String>().as_bytes())?;
    if rejected {
        eprint!("{}", text);
        return Err(Error::exit(1));
    }
    Ok(if text.is_empty() { text } else { format!("From {}\n{}", url, text) })
}

pub fn pull(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["r|rebase?", "no-rebase", "ff-only", "ff", "no-ff", "q|quiet", "no-edit", "X=", "depth="])?;
    let mut fa = vec!["-q".to_string()];
    fa.extend(o.args.iter().cloned());
    fetch(cx, &fa)?;
    let repo = cx.repo()?;
    let d = crate::fsx::read(&repo.git_dir.join("FETCH_HEAD"))?;
    let Some(id) = String::from_utf8_lossy(&d).lines().find(|l| !l.contains("not-for-merge")).and_then(|l| Oid::parse(&l[..repo.algo.hex_len().min(l.len())])) else {
        return Err(Error::with_code(1, "There is no tracking information for the current branch."));
    };
    let rebase = o.has("r") && o.get("r") != Some("false") || (!o.has("no-rebase") && repo.config.get_bool("pull.rebase") == Some(true));
    let head = repo.refs.head_id()?;
    if let Some(h) = head {
        let hist = History::new(repo);
        let diverged = !hist.is_ancestor(&h, &id)? && !hist.is_ancestor(&id, &h)?;
        let decided = rebase || o.has("no-rebase") || o.has("ff") || o.has("no-ff") || o.has("ff-only") || repo.config.get("pull.rebase").is_some() || repo.config.get("pull.ff").is_some();
        if diverged && !decided {
            bail!("Need to specify how to reconcile divergent branches.");
        }
    }
    if rebase && head.is_some() {
        return super::rebase::rebase(cx, &[id.hex()]);
    }
    let name = String::from_utf8_lossy(&d).lines().find(|l| !l.contains("not-for-merge")).and_then(|l| l.split('\t').nth(2)).unwrap_or("").to_string();
    let mut ma = vec!["-m".to_string(), format!("Merge {}", name)];
    for f in ["ff-only", "no-ff", "q"] {
        if o.has(f) {
            ma.push(if f == "q" { "-q".into() } else { format!("--{}", f) });
        }
    }
    ma.push(id.hex());
    super::merge::merge(cx, &ma)
}

pub fn push(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["f|force", "force-with-lease?", "u|set-upstream", "all|branches", "tags", "d|delete", "n|dry-run", "atomic", "q|quiet", "mirror", "receive-pack=", "v"],
    )?;
    let repo = cx.repo()?;
    let name = match o.args.first() {
        Some(n) => n.clone(),
        None => default_remote(repo)?,
    };
    let url = remote_url(repo, &name)?;
    let head = repo.refs.head_branch()?;
    // (source id, source ref, destination, force)
    let mut want: Vec<(Option<Oid>, Option<String>, String, bool)> = Vec::new();
    let given = &o.args[1.min(o.args.len())..];
    let local = |s: &str| -> Result<(Oid, Option<String>)> {
        match crate::rev::dwim_ref(repo, s)? {
            Some((f, id)) => Ok((id, Some(if f == "HEAD" { head.clone().unwrap_or(f) } else { f }))),
            None => Ok((crate::rev::parse(repo, s)?, None)),
        }
    };
    if o.has("mirror") {
        want.extend(repo.refs.list("refs/")?.into_iter().map(|(n, i)| (Some(i), Some(n.clone()), n, true)));
    }
    if o.has("all") {
        want.extend(repo.refs.list("refs/heads/")?.into_iter().map(|(n, i)| (Some(i), Some(n.clone()), n, false)));
    }
    if o.has("tags") {
        want.extend(repo.refs.list("refs/tags/")?.into_iter().map(|(n, i)| (Some(i), Some(n.clone()), n, false)));
    }
    for g in given {
        if o.has("d") {
            want.push((None, None, g.clone(), false));
            continue;
        }
        let s = Refspec::parse(g)?;
        if s.src.contains('*') {
            for (n, i) in repo.refs.list("refs/")? {
                if let Some(d) = s.map(&n) {
                    want.push((Some(i), Some(n), d, s.force));
                }
            }
            continue;
        }
        if s.src.is_empty() {
            want.push((None, None, s.dst.unwrap_or_default(), s.force));
            continue;
        }
        let (id, full) = local(&s.src).map_err(|_| Error::with_code(1, format!("src refspec {} does not match any", s.src)))?;
        let dst = match (s.dst, &full) {
            (Some(d), _) => d,
            (None, Some(f)) => f.clone(),
            (None, None) => bail!("cannot push '{}' without a destination", g),
        };
        let dst = if dst.starts_with("refs/") {
            dst
        } else if full.as_ref().is_some_and(|f| f.starts_with("refs/tags/")) {
            format!("refs/tags/{}", dst)
        } else {
            format!("refs/heads/{}", dst)
        };
        want.push((Some(id), full, dst, s.force));
    }
    if want.is_empty() {
        let Some(b) = &head else { bail!("You are not currently on a branch.") };
        let Some(id) = repo.refs.id(b)? else {
            return Err(Error::with_code(1, format!("src refspec {} does not match any", crate::rev::short_ref(b))));
        };
        want.push((Some(id), Some(b.clone()), b.clone(), false));
    }
    let force = o.has("f") || o.has("force-with-lease");
    let lease = |dst: &str| -> Result<Option<Option<Oid>>> {
        if !o.has("force-with-lease") {
            return Ok(None);
        }
        let t = dst.strip_prefix("refs/heads/").map(|b| format!("refs/remotes/{}/{}", name, b));
        Ok(match t {
            Some(t) => Some(repo.refs.id(&t)?),
            None => None,
        })
    };
    let plan = |refs: &[(String, Oid)]| -> Result<Vec<Cmd>> {
        let mut v = Vec::new();
        for (id, _, dst, f) in &want {
            let full = if dst.starts_with("refs/") {
                dst.clone()
            } else {
                refs.iter().map(|r| r.0.clone()).find(|n| *n == format!("refs/heads/{}", dst) || *n == format!("refs/tags/{}", dst)).unwrap_or(format!("refs/heads/{}", dst))
            };
            if let Some(exp) = lease(&full)? {
                if refs.iter().find(|r| r.0 == full).map(|r| r.1) != exp {
                    bail!("stale info: remote {} moved since the last fetch", full);
                }
            }
            v.push(Cmd { name: full, new: *id, force: force || *f });
        }
        Ok(v)
    };
    let reports = send(repo, &url, o.get("receive-pack"), o.has("atomic"), &plan)?;
    let mut failed = false;
    let mut text = format!("To {}\n", url);
    let mut changed = false;
    for r in &reports {
        let short = crate::rev::short_ref(&r.cmd.name);
        match (&r.err, r.old, r.cmd.new) {
            (Some(e), ..) => {
                failed = true;
                text.push_str(&format!(" ! [rejected]        {} ({})\n", short, e));
            }
            (None, a, b) if a == b => {}
            (None, _, None) => text.push_str(&format!(" - [deleted]         {}\n", short)),
            (None, None, Some(_)) => text.push_str(&format!(" * [new ref]         {}\n", short)),
            (None, Some(a), Some(b)) => text.push_str(&format!("   {}..{}  {}\n", repo.abbrev(&a), repo.abbrev(&b), short)),
        }
        if r.err.is_none() {
            changed |= r.old != r.cmd.new;
            // Keep the remote-tracking ref in step.
            for s in repo.config.get_all(&format!("remote.{}.fetch", name)) {
                if let Some(t) = Refspec::parse(s)?.map(&r.cmd.name) {
                    let who = repo.committer()?.format();
                    match r.cmd.new {
                        Some(n) => repo.refs.transaction(vec![Update::set(&t, n, None, Some((who, "update by push".into())))])?,
                        None => {
                            if let Some(x) = repo.refs.id(&t)? {
                                repo.refs.transaction(vec![Update::delete(&t, Some(x))])?;
                            }
                        }
                    }
                }
            }
        }
    }
    if o.has("u") {
        for ((_, src, _, _), r) in want.iter().zip(&reports) {
            if let (Some(s), None) = (src.as_ref().and_then(|s| s.strip_prefix("refs/heads/")), &r.err) {
                edit(&repo.config_path(), &format!("branch.{}.remote", s), Edit::Set(&name))?;
                edit(&repo.config_path(), &format!("branch.{}.merge", s), Edit::Set(&r.cmd.name))?;
            }
        }
    }
    if !o.has("q") {
        eprint!("{}", if changed || failed { text } else { "Everything up-to-date\n".to_string() });
    }
    if failed {
        return Err(Error::with_code(1, format!("failed to push some refs to '{}'", url)));
    }
    Ok(0)
}

pub fn remote(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["v|verbose"])?;
    let repo = cx.repo()?;
    let cfg = repo.config_path();
    let a: Vec<&str> = o.args.iter().map(String::as_str).collect();
    let exists = |n: &str| repo.config.get(&format!("remote.{}.url", n)).is_some();
    match &a[..] {
        [] => {
            let mut s = String::new();
            for n in repo.config.subsections("remote") {
                if o.has("v") {
                    let u = repo.config.get(&format!("remote.{}.url", n)).unwrap_or("").to_string();
                    s.push_str(&format!("{n}\t{u} (fetch)\n{n}\t{u} (push)\n"));
                } else {
                    s.push_str(&format!("{}\n", n));
                }
            }
            cx.print(&s)?;
        }
        ["add", n, u] => {
            if exists(n) {
                return Err(Error::with_code(3, format!("remote {} already exists.", n)));
            }
            edit(&cfg, &format!("remote.{}.url", n), Edit::Set(u))?;
            edit(&cfg, &format!("remote.{}.fetch", n), Edit::Set(&format!("+refs/heads/*:refs/remotes/{}/*", n)))?;
        }
        ["remove" | "rm", n] => {
            if !exists(n) {
                return Err(Error::with_code(2, format!("No such remote: '{}'", n)));
            }
            edit_section(&cfg, &format!("remote.{}", n), None)?;
            for b in repo.config.subsections("branch") {
                if repo.config.get(&format!("branch.{}.remote", b)) == Some(n) {
                    edit_section(&cfg, &format!("branch.{}", b), None)?;
                }
            }
            let ups: Vec<Update> = repo.refs.list_raw(&format!("refs/remotes/{}/", n))?.into_iter().map(|(n, _)| Update { name: n, new: None, expect: None, log: None }).collect();
            if !ups.is_empty() {
                repo.refs.transaction(ups)?;
            }
        }
        ["rename", x, y] => {
            edit_section(&cfg, &format!("remote.{}", x), Some(&format!("remote.{}", y)))?;
            edit(&cfg, &format!("remote.{}.fetch", y), Edit::Set(&format!("+refs/heads/*:refs/remotes/{}/*", y)))?;
            for (n, id) in repo.refs.list(&format!("refs/remotes/{}/", x))? {
                if matches!(repo.refs.read(&n)?, Some(crate::refs::RefVal::Sym(_))) {
                    continue;
                }
                let t = format!("refs/remotes/{}/{}", y, n.split('/').skip(3).collect::<Vec<_>>().join("/"));
                repo.refs.transaction(vec![Update::set(&t, id, None, None)])?;
                repo.refs.transaction(vec![Update::delete(&n, Some(id))])?;
            }
        }
        ["set-url", n, u] => edit(&cfg, &format!("remote.{}.url", n), Edit::Set(u))?,
        ["get-url", n] => {
            let Some(u) = repo.config.get(&format!("remote.{}.url", n)).map(str::to_string) else {
                return Err(Error::with_code(2, format!("No such remote '{}'", n)));
            };
            say!(cx, "{}", u);
        }
        _ => bail!("unknown remote subcommand"),
    }
    Ok(0)
}

pub fn upload_pack(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["strict", "no-strict", "timeout=", "stateless-rpc", "http-backend-info-refs|advertise-refs"])?;
    let Some(d) = o.args.first() else { bail!("usage: cairn upload-pack <directory>") };
    let repo = Repo::open(Path::new(d), &cx.over)?;
    if !std::env::var("GIT_PROTOCOL").is_ok_and(|p| p.contains("version=2")) {
        bail!("only protocol version 2 is supported");
    }
    let mut out = std::io::BufWriter::new(std::io::stdout());
    upload::advertise(&repo, &mut out)?;
    upload::serve(&repo, &mut std::io::stdin().lock(), &mut out, false)?;
    Ok(0)
}

pub fn receive_pack(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["quiet|q", "skip-connectivity-check"])?;
    let Some(d) = o.args.first() else { bail!("usage: cairn receive-pack <directory>") };
    let repo = Repo::open(Path::new(d), &cx.over)?;
    let mut out = std::io::BufWriter::new(std::io::stdout());
    receive::advertise(&repo, &mut out)?;
    receive::serve(&repo, &mut std::io::stdin().lock(), &mut out)?;
    Ok(0)
}

pub fn serve(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["port=", "enable-push", "max-requests="])?;
    let root = o.args.first().map_or(".", String::as_str);
    let port = o.get("port").and_then(|p| p.parse().ok()).unwrap_or(8420);
    let s = http::Server::bind(Path::new(root), port, o.has("enable-push"))?;
    say!(cx, "listening on http://127.0.0.1:{}/", s.port()?);
    cx.flush();
    s.run(o.get("max-requests").and_then(|n| n.parse().ok()))?;
    Ok(0)
}
