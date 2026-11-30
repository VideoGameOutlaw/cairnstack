//! Low-level commands.

use super::{quote_path, rel_path, Cx, Opts, Pathspec};
use crate::bail;
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::index::Index;
use crate::object::{canon_mode, Ident, Kind, TreeEntry};
use crate::refs::{RefVal, Update};
use crate::repo::Repo;
use crate::say;
use crate::walk::{History, Order, RevArgs, RevWalk};
use crate::wt::attr::{Attrs, Value};
use crate::wt::ignore::Ignore;
use std::io::{Read, Write};
use std::path::Path;

pub fn hash_object(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["w", "t=", "stdin", "no-filters", "literally", "path="])?;
    let kind = Kind::parse(o.get("t").unwrap_or("blob").as_bytes())?;
    let _ = cx.load();
    let mut ids = Vec::new();
    let mut inputs: Vec<Vec<u8>> = Vec::new();
    if o.has("stdin") {
        let mut v = Vec::new();
        std::io::stdin().read_to_end(&mut v)?;
        inputs.push(v);
    }
    for p in o.paths() {
        inputs.push(fsx::read(Path::new(&p))?);
    }
    let algo = cx.repo().map_or(Algo::Sha1, |r| r.algo);
    for d in inputs {
        if !o.has("literally") {
            if let Some(e) = super::fsck::check_object(algo, kind, &d).first() {
                bail!("refusing to create malformed object: {}", e);
            }
        }
        ids.push(if o.has("w") { cx.repo()?.odb.write(kind, &d)? } else { algo.object_id(kind.name(), &d)? });
    }
    for i in ids {
        say!(cx, "{}", i);
    }
    Ok(0)
}

pub fn cat_file(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["t", "s", "p", "e", "batch?", "batch-check?", "batch-all-objects", "unordered"])?;
    let repo = cx.repo()?;
    if o.has("batch") || o.has("batch-check") {
        let names: Vec<String> = if o.has("batch-all-objects") {
            repo.odb.all_ids().iter().map(Oid::hex).collect()
        } else {
            std::io::read_to_string(std::io::stdin())?.lines().map(str::to_string).collect()
        };
        for n in names {
            let repo = cx.repo()?;
            let got = crate::rev::try_parse(repo, &n).ok().flatten().and_then(|i| repo.odb.read_opt(&i).ok().flatten().map(|x| (i, x)));
            match got {
                None => say!(cx, "{} missing", n),
                Some((i, ob)) => {
                    say!(cx, "{} {} {}", i, ob.kind.name(), ob.data.len());
                    if o.has("batch") {
                        cx.write(&ob.data)?;
                        cx.write(b"\n")?;
                    }
                }
            }
        }
        return Ok(0);
    }
    let (kind, name) = match &o.args[..] {
        [n] => (None, n),
        [k, n] => (Some(Kind::parse(k.as_bytes())?), n),
        _ => bail!("usage: cairn cat-file (-t | -s | -p | -e | <type>) <object>"),
    };
    let id = crate::rev::parse(repo, name).map_err(|_| crate::err!("Not a valid object name {}", name))?;
    if o.has("e") {
        return match repo.odb.read_opt(&id)? {
            Some(_) => Ok(0),
            None => Err(Error::exit(1)),
        };
    }
    if o.has("t") || o.has("s") {
        let (k, n) = repo.odb.header(&id)?;
        say!(cx, "{}", if o.has("t") { k.name().to_string() } else { n.to_string() });
        return Ok(0);
    }
    let ob = match kind {
        Some(k) => {
            let id = crate::rev::peel(repo, &id, Some(k)).map_err(|_| crate::err!("git cat-file {}: bad file", name))?;
            let d = repo.odb.read_kind(&id, k)?;
            cx.write(&d)?;
            return Ok(0);
        }
        None => repo.odb.read(&id)?,
    };
    if ob.kind == Kind::Tree {
        let mut s = String::new();
        for e in repo.odb.tree(&id)? {
            s.push_str(&tree_line(&e, &e.name.clone()));
        }
        cx.print(&s)?;
    } else {
        cx.write(&ob.data)?;
    }
    Ok(0)
}

fn tree_line(e: &TreeEntry, path: &[u8]) -> String {
    let m = canon_mode(e.mode);
    let k = match m {
        0o040000 => "tree",
        0o160000 => "commit",
        _ => "blob",
    };
    format!("{:06o} {} {}\t{}\n", m, k, e.oid, quote_path(path))
}

pub fn ls_tree(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["r", "t", "d", "name-only|name-status", "z", "l|long", "full-tree", "full-name", "object-only"])?;
    let repo = cx.repo()?;
    let Some(t) = o.args.first() else { bail!("usage: cairn ls-tree <tree-ish> [<path>...]") };
    let tree = crate::rev::peel(repo, &crate::rev::parse(repo, t)?, Some(Kind::Tree))?;
    let mut paths: Vec<String> = o.args[1..].to_vec();
    paths.extend(o.rest.clone().unwrap_or_default());
    let spec = Pathspec::parse(repo, &paths)?;
    let mut s = String::new();
    list_tree(repo, &tree, &mut Vec::new(), &o, &spec, &mut s)?;
    cx.print(&s)?;
    Ok(0)
}

fn list_tree(repo: &Repo, t: &Oid, pre: &mut Vec<u8>, o: &Opts, spec: &Pathspec, s: &mut String) -> Result<()> {
    for e in repo.odb.tree(t)? {
        let n = pre.len();
        pre.extend_from_slice(&e.name);
        let mut d = pre.clone();
        d.push(b'/');
        let inside = e.is_tree() && !spec.is_empty() && spec.may_contain(&d) && !spec.matches(pre);
        let descend = e.is_tree() && (inside || (o.has("r") && (spec.matches(pre) || spec.may_contain(&d))));
        if spec.matches(pre) && (!e.is_tree() || !o.has("r") || o.has("t") || o.has("d")) && (!o.has("d") || e.is_tree()) {
            if o.has("name-only") {
                s.push_str(&format!("{}\n", quote_path(pre)));
            } else if o.has("object-only") {
                s.push_str(&format!("{}\n", e.oid));
            } else if o.has("l") {
                let size = if e.is_tree() || e.mode == 0o160000 { "-".into() } else { repo.odb.header(&e.oid)?.1.to_string() };
                let l = tree_line(&e, pre);
                let (a, b) = l.split_once('\t').unwrap_or((&l, ""));
                s.push_str(&format!("{} {:>7}\t{}", a, size, b));
            } else {
                s.push_str(&tree_line(&e, pre));
            }
        }
        if descend {
            pre.push(b'/');
            list_tree(repo, &e.oid, pre, o, spec, s)?;
        }
        pre.truncate(n);
    }
    Ok(())
}

pub fn ls_files(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["s|stage", "u|unmerged", "o|others", "m|modified", "d|deleted", "i|ignored", "c|cached", "exclude-standard", "z", "t", "v", "full-name", "error-unmatch", "debug", "directory"],
    )?;
    let repo = cx.repo()?;
    let ix = Index::load(&repo.index_path(), repo.algo)?;
    let args = o.paths();
    let mut spec = Pathspec::parse(repo, &args)?;
    if args.is_empty() && !repo.prefix.is_empty() {
        spec = Pathspec::parse(repo, &[".".into()])?;
    }
    let end = if o.has("z") { "\0" } else { "\n" };
    let name = |p: &[u8]| {
        if o.has("z") {
            String::from_utf8_lossy(p).into_owned()
        } else if o.has("full-name") {
            quote_path(p)
        } else {
            rel_path(repo, p)
        }
    };
    let mut s = String::new();
    if o.has("o") {
        use crate::wt::status::Untracked;
        // Ignore rules only apply on request; -i inverts them.
        let mode = if o.has("exclude-standard") && !o.has("i") { Untracked::All } else { Untracked::Raw };
        let (mut un, _) = crate::wt::status::untracked(repo, &ix, mode, false)?;
        if o.has("i") {
            let ig = Ignore::new(repo)?;
            un.retain(|p| ig.is_ignored(p, false));
        }
        for p in un.iter().filter(|p| spec.matches(p.strip_suffix(b"/").unwrap_or(p))) {
            s.push_str(&format!("{}{}", name(p), end));
        }
    } else if o.has("m") || o.has("d") {
        for d in crate::wt::status::diff_files(repo, &ix, &spec.filter())? {
            if o.has("m") || d.new.is_none() {
                s.push_str(&format!("{}{}", name(d.path()), end));
            }
        }
    } else {
        for e in &ix.entries {
            if !spec.matches(&e.path) || (o.has("u") && e.stage == 0) {
                continue;
            }
            if o.has("t") {
                s.push_str(if e.skip_worktree { "S " } else if e.stage > 0 { "M " } else { "H " });
            }
            if o.has("s") || o.has("u") {
                s.push_str(&format!("{:06o} {} {}\t", e.mode, e.oid, e.stage));
            }
            s.push_str(&format!("{}{}", name(&e.path), end));
        }
    }
    if o.has("error-unmatch") {
        let all: Vec<Vec<u8>> = ix.entries.iter().map(|e| e.path.clone()).collect();
        if let Some(a) = spec.unmatched(&args, &all) {
            return Err(Error::with_code(1, format!("pathspec '{}' did not match any file(s) known to git", a)));
        }
    }
    cx.print(&s)?;
    Ok(0)
}

pub fn rev_parse(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["verify", "q|quiet", "short?", "abbrev-ref?", "symbolic-full-name", "git-dir", "absolute-git-dir", "git-common-dir", "show-toplevel", "is-bare-repository", "is-inside-work-tree", "show-prefix", "show-object-format", "show-ref-format", "git-path=", "all"],
    )?;
    let repo = cx.repo()?;
    let mut out = Vec::new();
    for (k, v) in [
        ("git-dir", repo.git_dir.display().to_string()),
        ("absolute-git-dir", repo.git_dir.display().to_string()),
        ("git-common-dir", repo.common.display().to_string()),
        ("is-bare-repository", repo.is_bare().to_string()),
        ("is-inside-work-tree", (!repo.is_bare()).to_string()),
        ("show-prefix", String::from_utf8_lossy(&repo.prefix).into_owned()),
        ("show-object-format", repo.algo.name().to_string()),
        ("show-ref-format", format!("{:?}", repo.refs.backend).to_lowercase()),
    ] {
        if o.has(k) {
            out.push(v);
        }
    }
    if o.has("show-toplevel") {
        out.push(repo.wt()?.display().to_string());
    }
    if let Some(p) = o.get("git-path") {
        out.push(repo.git_dir.join(p).display().to_string());
    }
    for a in &o.args {
        if o.has("abbrev-ref") || o.has("symbolic-full-name") {
            let full = if a == "HEAD" || a == "@" {
                repo.refs.head_branch()?.unwrap_or("HEAD".into())
            } else if a.ends_with("@{u}") || a.ends_with("@{upstream}") {
                let b = a[..a.find("@{").unwrap_or(0)].to_string();
                let b = if b.is_empty() { repo.refs.head_branch()?.unwrap_or_default() } else { format!("refs/heads/{}", b) };
                crate::rev::upstream(repo, &b).ok_or_else(|| crate::err!("no upstream configured for branch '{}'", crate::rev::short_ref(&b)))?
            } else {
                crate::rev::dwim_ref(repo, a)?.map(|x| x.0).ok_or_else(|| crate::err!("ambiguous argument '{}'", a))?
            };
            out.push(if o.has("abbrev-ref") { crate::rev::short_ref(&full).to_string() } else { full });
            continue;
        }
        let mut ra = RevArgs::default();
        if a.contains("..") && ra.add(repo, a)? {
            out.extend(ra.tips.iter().rev().map(Oid::hex));
            out.extend(ra.hidden.iter().map(|h| format!("^{}", h)));
            continue;
        }
        match crate::rev::try_parse(repo, a) {
            Ok(Some(id)) => out.push(match o.get("short") {
                Some(n) => repo.odb.abbrev(&id, n.parse().unwrap_or(repo.abbrev_len())),
                None => id.hex(),
            }),
            _ if o.has("q") => return Err(Error::exit(1)),
            Err(e) => return Err(e),
            Ok(None) if o.has("verify") => bail!("Needed a single revision"),
            Ok(None) => bail!("ambiguous argument '{}': unknown revision or path not in the working tree.", a),
        }
    }
    for l in out {
        say!(cx, "{}", l);
    }
    Ok(0)
}

pub fn rev_list(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["<n>=", "n|max-count=", "all", "count", "objects", "reverse", "topo-order", "date-order", "parents", "first-parent", "merges", "no-merges", "left-right", "branches", "tags", "use-bitmap-index", "skip="],
    )?;
    let repo = cx.repo()?;
    let (revs, paths) = super::revs_and_paths(repo, &o)?;
    let mut ra = RevArgs::default();
    for r in &revs {
        if r.contains("..") || r.starts_with('^') || !o.has("objects") {
            ra.add(repo, r)?;
        } else {
            ra.tips.push(crate::rev::parse(repo, r)?);
        }
    }
    if o.has("all") {
        let objs = o.has("objects");
        if objs {
            ra.tips.extend(repo.refs.list("refs/")?.into_iter().map(|x| x.1));
        } else {
            ra.add_refs(repo, "refs/")?;
        }
        ra.tips.extend(repo.refs.head_id()?);
    }
    for (k, p) in [("branches", "refs/heads/"), ("tags", "refs/tags/")] {
        if o.has(k) {
            ra.add_refs(repo, p)?;
        }
    }
    if ra.tips.is_empty() && !o.has("all") {
        bail!("usage: cairn rev-list <commit>...");
    }
    let mut lines: Vec<String> = Vec::new();
    if o.has("objects") {
        let fast = if o.has("use-bitmap-index") {
            crate::odb::bitmap::BitmapIndex::open(repo).and_then(|b| b.objects(repo, &ra.tips, &ra.hidden))
        } else {
            None
        };
        match fast {
            Some(v) => lines.extend(v.iter().map(|x| x.0.hex())),
            None => {
                let r = crate::objects::Request { wants: ra.tips, haves: ra.hidden, shallow: crate::walk::shallow_set(repo), ..Default::default() };
                for i in crate::objects::collect(repo, &r)?.0 {
                    let n = String::from_utf8_lossy(i.name.strip_suffix(b"/").unwrap_or(&i.name)).into_owned();
                    lines.push(if matches!(i.kind, Kind::Commit) { i.oid.hex() } else { format!("{} {}", i.oid, n) });
                }
            }
        }
    } else {
        let mut w = RevWalk::new(repo);
        ra.tips.iter().for_each(|t| w.push(*t));
        ra.hidden.iter().for_each(|t| w.hide(*t));
        w.first_parent = o.has("first-parent");
        w.order = if o.has("topo-order") {
            Order::Topo
        } else if o.has("date-order") {
            Order::TopoDate
        } else {
            Order::Date
        };
        let spec = Pathspec::parse(repo, &paths)?;
        for c in w.run()? {
            let i = w.hist.info(&c)?;
            if (o.has("merges") && i.parents.len() < 2) || (o.has("no-merges") && i.parents.len() > 1) {
                continue;
            }
            if !spec.is_empty() {
                let ci = repo.odb.commit(&c)?;
                if i.parents.len() > 1 || super::log::commit_diff(repo, &ci, 0, &spec.filter())?.is_empty() {
                    continue;
                }
            }
            let mut l = c.hex();
            if o.has("parents") {
                i.parents.iter().for_each(|p| l.push_str(&format!(" {}", p)));
            }
            lines.push(l);
        }
    }
    let max: usize = o.get("<n>").or(o.get("n")).and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    let skip: usize = o.get("skip").and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut lines: Vec<String> = lines.into_iter().skip(skip).take(max).collect();
    if o.has("reverse") {
        lines.reverse();
    }
    if o.has("count") {
        say!(cx, "{}", lines.len());
        return Ok(0);
    }
    for l in lines {
        say!(cx, "{}", l);
    }
    Ok(0)
}

pub fn merge_base(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["a|all", "is-ancestor", "octopus", "independent"])?;
    let repo = cx.repo()?;
    let ids: Vec<Oid> = o.args.iter().map(|a| crate::rev::parse_commit(repo, a)).collect::<Result<_>>()?;
    let h = History::new(repo);
    if o.has("is-ancestor") {
        let [a, b] = ids[..] else { bail!("--is-ancestor takes exactly two commits") };
        return if h.is_ancestor(&a, &b)? { Ok(0) } else { Err(Error::exit(1)) };
    }
    if ids.len() < 2 {
        bail!("usage: cairn merge-base <commit> <commit>...");
    }
    let b = h.merge_bases(&ids[0], &ids[1..])?;
    if b.is_empty() {
        return Err(Error::exit(1));
    }
    for x in b.iter().take(if o.has("a") { usize::MAX } else { 1 }) {
        say!(cx, "{}", x);
    }
    Ok(0)
}

pub fn write_tree(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    Opts::parse(argv, &["missing-ok"])?;
    let repo = cx.repo()?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let t = ix.write_tree(&repo.odb)?;
    say!(cx, "{}", t);
    Ok(0)
}

pub fn read_tree(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["m", "u", "reset", "empty"])?;
    let repo = cx.repo()?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let t = match o.args.first() {
        Some(a) => Some(crate::rev::peel(repo, &crate::rev::parse(repo, a)?, Some(Kind::Tree))?),
        None if o.has("empty") => None,
        None => bail!("usage: cairn read-tree <tree-ish>"),
    };
    if o.has("u") {
        crate::wt::checkout::reset_hard(repo, &mut ix, t.as_ref())?;
    } else {
        ix.read_tree(&repo.odb, t.as_ref())?;
    }
    ix.save(&repo.index_path())?;
    Ok(0)
}

pub fn update_ref(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["d", "m=", "no-deref", "stdin", "create-reflog"])?;
    let repo = cx.repo()?;
    let log = match o.get("m") {
        Some(m) => Some((repo.committer()?.format(), m.to_string())),
        None => repo.committer().ok().map(|i| (i.format(), String::new())),
    };
    if o.has("stdin") {
        let mut ups = Vec::new();
        for l in std::io::read_to_string(std::io::stdin())?.lines() {
            let p: Vec<&str> = l.split(' ').collect();
            let id = |s: &str| crate::rev::parse(repo, s);
            ups.push(match &p[..] {
                ["create", r, n] => Update::set(r, id(n)?, Some(None), log.clone()),
                ["update", r, n] => Update::set(r, id(n)?, None, log.clone()),
                ["update", r, n, old] => Update::set(r, id(n)?, Some(Some(id(old)?).filter(|o| !o.is_zero())), log.clone()),
                ["delete", r] => Update::delete(r, None),
                ["delete", r, old] => Update::delete(r, Some(id(old)?)),
                ["start"] | ["prepare"] | ["commit"] => continue,
                _ => bail!("unknown command: {}", l),
            });
        }
        repo.refs.transaction(ups)?;
        return Ok(0);
    }
    match (&o.args[..], o.has("d")) {
        ([r], true) => repo.refs.transaction(vec![Update { log, ..Update::delete(r, None) }])?,
        ([r, old], true) => repo.refs.transaction(vec![Update::delete(r, Some(crate::rev::parse(repo, old)?))])?,
        ([r, n, rest @ ..], false) => {
            let id = crate::rev::parse(repo, n).map_err(|_| crate::err!("{}: not a valid SHA1", n))?;
            if !repo.odb.has(&id) {
                bail!("cannot update ref '{}': trying to write ref '{}' with nonexistent object {}", r, r, id);
            }
            let exp = match rest.first() {
                Some(x) if x.is_empty() || x.bytes().all(|c| c == b'0') => Some(None),
                Some(x) => Some(Some(crate::rev::parse(repo, x)?)),
                None => None,
            };
            let u = Update::set(r, id, exp, log);
            if o.has("no-deref") {
                repo.refs.transaction(vec![u])?;
            } else {
                repo.refs.update(u)?;
            }
        }
        _ => bail!("usage: cairn update-ref [-d] <ref> [<new> [<old>]]"),
    }
    Ok(0)
}

pub fn symbolic_ref(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["short", "q|quiet", "d|delete", "m="])?;
    let repo = cx.repo()?;
    match &o.args[..] {
        [r] if o.has("d") => repo.refs.transaction(vec![Update::delete(r, None)])?,
        [r] => match repo.refs.read(r)? {
            Some(RefVal::Sym(t)) => {
                let t = if o.has("short") { crate::rev::short_ref(&t).to_string() } else { t };
                say!(cx, "{}", t);
            }
            _ if o.has("q") => return Err(Error::exit(1)),
            _ => bail!("ref {} is not a symbolic ref", r),
        },
        [r, t] => {
            if !t.starts_with("refs/") {
                bail!("Refusing to point {} outside of refs/", r);
            }
            repo.refs.set_symref(r, t, None)?;
        }
        _ => bail!("usage: cairn symbolic-ref <name> [<ref>]"),
    }
    Ok(0)
}

/// Expand a for-each-ref style format.
pub fn ref_format(repo: &Repo, f: &str, name: &str, id: &Oid) -> Result<String> {
    let mut s = String::new();
    let mut rest = f;
    while let Some(i) = rest.find("%(") {
        s.push_str(&rest[..i]);
        let Some(e) = rest[i..].find(')') else { bail!("malformed format string {}", f) };
        let atom = &rest[i + 2..i + e];
        rest = &rest[i + e + 1..];
        let ob = || repo.odb.read(id);
        let commit = || -> Result<crate::object::Commit> { repo.odb.commit(&crate::rev::peel(repo, id, Some(Kind::Commit))?) };
        s.push_str(&match atom {
            "refname" => name.to_string(),
            "refname:short" => crate::rev::short_ref(name).to_string(),
            "objectname" => id.hex(),
            "objectname:short" => repo.abbrev(id),
            "objecttype" => ob()?.kind.name().into(),
            "objectsize" => ob()?.data.len().to_string(),
            "HEAD" => if repo.refs.head_branch()?.as_deref() == Some(name) { "*" } else { " " }.into(),
            "upstream" => crate::rev::upstream(repo, name).unwrap_or_default(),
            "upstream:short" => crate::rev::upstream(repo, name).map_or(String::new(), |u| crate::rev::short_ref(&u).into()),
            "symref" => match repo.refs.read(name)? {
                Some(RefVal::Sym(t)) => t,
                _ => String::new(),
            },
            "*objectname" => match ob()?.kind {
                Kind::Tag => crate::rev::peel(repo, id, None)?.hex(),
                _ => String::new(),
            },
            "subject" | "contents:subject" => match ob()?.kind {
                Kind::Tag => crate::object::subject_of(&repo.odb.tag(id)?.message),
                _ => commit()?.subject(),
            },
            "authorname" => Ident::parse(&commit()?.author).name,
            "authoremail" => format!("<{}>", Ident::parse(&commit()?.author).mail),
            "committerdate" | "authordate" => {
                let c = commit()?;
                let i = Ident::parse(if atom == "authordate" { &c.author } else { &c.committer });
                crate::date::format(i.time, i.tz, "default")
            }
            a => bail!("unknown field name: {}", a),
        });
    }
    s.push_str(rest);
    Ok(s)
}

pub fn for_each_ref(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["format=", "count=", "heads|branches", "tags", "d|dereference", "head", "verify", "sort=", "points-at=", "s|hash", "q"])?;
    let repo = cx.repo()?;
    // show-ref prints "<id> <name>"; for-each-ref adds the type.
    let each = o.has("format") || !(o.has("heads") || o.has("tags") || o.has("d") || o.has("head") || o.has("verify"));
    let mut s = String::new();
    if o.has("head") {
        if let Some(h) = repo.refs.head_id()? {
            s.push_str(&format!("{} HEAD\n", h));
        }
    }
    for (n, id) in repo.refs.list("refs/")? {
        let kind_ok = !(o.has("heads") || o.has("tags")) || (o.has("heads") && n.starts_with("refs/heads/")) || (o.has("tags") && n.starts_with("refs/tags/"));
        let m = o.args.is_empty()
            || o.args.iter().any(|p| n == *p || n.starts_with(&format!("{}/", p.trim_end_matches('/'))) || crate::wt::wildmatch::wildmatch(p.as_bytes(), n.as_bytes(), crate::wt::wildmatch::PATHNAME));
        if !kind_ok || !m {
            continue;
        }
        if let Some(f) = o.get("format") {
            s.push_str(&ref_format(repo, f, &n, &id)?);
            s.push('\n');
        } else if each {
            s.push_str(&format!("{} {}\t{}\n", id, repo.odb.header(&id)?.0.name(), n));
        } else {
            s.push_str(&format!("{} {}\n", id, n));
            let p = crate::rev::peel(repo, &id, None)?;
            if o.has("d") && p != id {
                s.push_str(&format!("{} {}^{{}}\n", p, n));
            }
        }
    }
    cx.print(&s)?;
    Ok(0)
}

pub fn check_ignore(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["q|quiet", "v", "stdin", "no-index"])?;
    let repo = cx.repo()?;
    let ig = Ignore::new(repo)?;
    let ix = Index::load(&repo.index_path(), repo.algo)?;
    let mut args = o.paths();
    if o.has("stdin") {
        args.extend(std::io::read_to_string(std::io::stdin())?.lines().map(str::to_string));
    }
    let mut hits = Vec::new();
    for a in args {
        let p = super::path_arg(repo, &a);
        let dir = a.ends_with('/') || repo.wt_path(&p)?.is_dir();
        if (o.has("no-index") || !ix.contains(&p)) && ig.is_ignored(&p, dir) {
            hits.push(a);
        }
    }
    if hits.is_empty() {
        return Err(Error::exit(1));
    }
    if !o.has("q") {
        for h in hits {
            say!(cx, "{}", h);
        }
    }
    Ok(0)
}

pub fn check_attr(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["a|all"])?;
    let repo = cx.repo()?;
    let at = Attrs::new(repo)?;
    let (names, files): (Vec<String>, Vec<String>) = match (&o.rest, o.has("a")) {
        (Some(r), _) => (o.args.clone(), r.clone()),
        (None, true) => (vec![], o.args.clone()),
        (None, false) => (o.args[..1.min(o.args.len())].to_vec(), o.args[1.min(o.args.len())..].to_vec()),
    };
    let mut s = String::new();
    for f in files {
        let m = at.all(&super::path_arg(repo, &f));
        let show = |v: Option<&Value>| match v {
            Some(Value::Set) => "set".to_string(),
            Some(Value::Unset) => "unset".into(),
            Some(Value::Str(x)) => x.clone(),
            _ => "unspecified".into(),
        };
        let mut keys: Vec<String> = if names.is_empty() { m.keys().cloned().collect() } else { names.clone() };
        if names.is_empty() {
            keys.sort();
        }
        for k in keys {
            s.push_str(&format!("{}: {}: {}\n", f, k, show(m.get(&k))));
        }
    }
    cx.out.write_all(s.as_bytes())?;
    Ok(0)
}
