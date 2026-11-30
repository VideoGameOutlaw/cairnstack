//! gc, repack, prune and the pack plumbing.

use super::{Cx, Opts};
use crate::bail;
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::Oid;
use crate::objects::{collect, Request};
use crate::odb::packer::{self, Item, PackOpts};
use crate::odb::{bitmap, commitgraph, idx, indexpack, midx};
use crate::repo::Repo;
use crate::say;
use crate::walk::shallow_set;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Ids kept alive by refs, reflogs, index entries and operations in progress.
pub fn roots(repo: &Repo) -> Result<Vec<Oid>> {
    let mut v: Vec<Oid> = repo.refs.list("refs/")?.into_iter().map(|x| x.1).collect();
    v.extend(repo.refs.head_id()?);
    for n in repo.refs.log_names()? {
        for e in repo.refs.log(&n)? {
            v.extend([e.old, e.new]);
        }
    }
    let mut dirs = vec![repo.common.clone()];
    if let Ok(rd) = std::fs::read_dir(repo.common.join("worktrees")) {
        dirs.extend(rd.flatten().map(|e| e.path()));
    }
    for d in dirs {
        for f in ["HEAD", "ORIG_HEAD", "MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "REBASE_HEAD", "FETCH_HEAD"] {
            if let Some(t) = fsx::read_opt(&d.join(f))? {
                v.extend(t.split(|&c| c == b'\n').filter_map(|l| Oid::parse(l.split(|&c| c == b'\t').next().unwrap_or(l))));
            }
        }
        for l in ["logs/HEAD", "rebase-merge/orig-head", "rebase-merge/onto"] {
            if let Some(t) = fsx::read_opt(&d.join(l))? {
                v.extend(t.split(|c| c.is_ascii_whitespace()).filter_map(Oid::parse));
            }
        }
        let ix = crate::index::Index::load(&d.join("index"), repo.algo)?;
        v.extend(ix.entries.iter().filter(|e| e.mode != crate::object::MODE_GITLINK).map(|e| e.oid));
    }
    v.sort();
    v.dedup();
    v.retain(|o| !o.is_zero() && o.algo() == repo.algo && repo.odb.has(o));
    Ok(v)
}

/// Every object reachable from the roots, in pack order.
pub fn reachable(repo: &Repo) -> Result<Vec<Item>> {
    let r = Request { wants: roots(repo)?, shallow: shallow_set(repo), ..Default::default() };
    Ok(collect(repo, &r)?.0)
}

fn pack_opts(repo: &Repo, o: &Opts) -> PackOpts {
    let n = |k: &str, c: &str, d: usize| {
        o.get(k).and_then(|v| v.parse().ok()).or(repo.config.get_int(c).map(|v| v as usize)).unwrap_or(d)
    };
    PackOpts { window: n("window", "pack.window", 10), depth: n("depth", "pack.depth", 50).min(4095), ..Default::default() }
}

pub fn repack(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["a", "A", "d", "q|quiet", "f", "F", "l", "window=", "depth=", "b|write-bitmap-index", "m|write-midx", "n"])?;
    let repo = cx.repo()?;
    do_repack(repo, &o, o.has("a") || o.has("A"), o.has("d"), o.has("b"))?;
    if o.has("m") {
        midx::write(repo)?;
    }
    Ok(0)
}

fn do_repack(repo: &Repo, o: &Opts, all: bool, delete: bool, bitmaps: bool) -> Result<()> {
    if repo.config.get("extensions.partialclone").is_some() && all {
        // Promisor packs must keep their marker; fold only loose objects.
        return do_repack_loose(repo, o, delete);
    }
    if !all {
        return do_repack_loose(repo, o, delete);
    }
    let dir = repo.odb.dir().join("pack");
    let old: Vec<PathBuf> = repo.odb.packs().iter().filter(|p| p.path.starts_with(&dir)).map(|p| p.path.clone()).collect();
    let mut items = reachable(repo)?;
    // Unreachable packed objects survive a plain repack; prune removes loose ones.
    let have: HashSet<Oid> = items.iter().map(|i| i.oid).collect();
    let kept: Vec<PathBuf> = old.iter().filter(|p| p.with_extension("keep").exists()).cloned().collect();
    let in_kept: HashSet<Oid> = repo.odb.packs().iter().filter(|p| kept.contains(&p.path)).flat_map(|p| p.idx.ids().collect::<Vec<_>>()).collect();
    items.retain(|i| !in_kept.contains(&i.oid));
    if items.is_empty() {
        return Ok(());
    }
    if delete {
        // Loosen what only the old packs hold and nothing reaches.
        for p in repo.odb.packs().iter().filter(|p| old.contains(&p.path) && !kept.contains(&p.path)) {
            for id in p.idx.ids().filter(|i| !have.contains(i) && !repo.odb.has_loose(i)) {
                loosen(repo, &id)?;
            }
        }
    }
    let b = packer::build(&repo.odb, items, &pack_opts(repo, o))?;
    let mut e = b.entries;
    let new = indexpack::store(&repo.odb, &b.data, &b.sum, &mut e, None)?;
    if delete {
        fsx::remove_if(&dir.join("multi-pack-index"))?;
        repo.odb.refresh();
        for p in old.iter().filter(|p| **p != new && !kept.contains(p)) {
            remove_pack(p)?;
        }
        prune_packed(repo)?;
    }
    repo.odb.refresh();
    if bitmaps {
        if let Some(p) = repo.odb.packs().into_iter().find(|p| p.path == new) {
            bitmap::write(repo, &p)?;
        }
    }
    Ok(())
}

fn do_repack_loose(repo: &Repo, o: &Opts, delete: bool) -> Result<()> {
    let packed: HashSet<Oid> = repo.odb.packs().iter().flat_map(|p| p.idx.ids().collect::<Vec<_>>()).collect();
    let mut items: Vec<Item> = reachable(repo)?.into_iter().filter(|i| !packed.contains(&i.oid) && repo.odb.has_loose(&i.oid)).collect();
    items.retain(|i| repo.odb.has(&i.oid));
    if !items.is_empty() {
        let b = packer::build(&repo.odb, items, &pack_opts(repo, o))?;
        let mut e = b.entries;
        indexpack::store(&repo.odb, &b.data, &b.sum, &mut e, None)?;
    }
    if delete {
        prune_packed(repo)?;
    }
    Ok(())
}

/// Write a loose copy of a packed object.
fn loosen(repo: &Repo, id: &Oid) -> Result<()> {
    let ob = repo.odb.read(id)?;
    let mut raw = format!("{} {}\0", ob.kind.name(), ob.data.len()).into_bytes();
    raw.extend_from_slice(&ob.data);
    let p = repo.odb.loose_path(repo.odb.dir(), id);
    let tmp = p.with_extension(format!("tmp{}", fsx::unique()));
    fsx::write_new(&tmp, &crate::zlib::compress(&raw, 1))?;
    fsx::rename(&tmp, &p)
}

/// Remove a pack: index first, so readers never see an index without data.
fn remove_pack(p: &Path) -> Result<()> {
    for x in ["idx", "bitmap", "rev", "promisor", "mtimes", "pack"] {
        fsx::remove_if(&p.with_extension(x))?;
    }
    Ok(())
}

fn prune_packed(repo: &Repo) -> Result<()> {
    repo.odb.refresh();
    let packed: HashSet<Oid> = repo.odb.packs().iter().flat_map(|p| p.idx.ids().collect::<Vec<_>>()).collect();
    for id in repo.odb.loose_ids() {
        if packed.contains(&id) {
            let p = repo.odb.loose_path(repo.odb.dir(), &id);
            fsx::remove_if(&p)?;
            if let Some(d) = p.parent() {
                fsx::rmdir(d);
            }
        }
    }
    Ok(())
}

fn prune_loose(repo: &Repo, before: i64, dry: bool) -> Result<Vec<Oid>> {
    let live: HashSet<Oid> = reachable(repo)?.into_iter().map(|i| i.oid).collect();
    let mut gone = Vec::new();
    for id in repo.odb.loose_ids() {
        let p = repo.odb.loose_path(repo.odb.dir(), &id);
        let old = std::fs::metadata(&p).ok().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).is_some_and(|d| d.as_secs() as i64 <= before);
        if !live.contains(&id) && old {
            gone.push(id);
            if !dry {
                fsx::remove_if(&p)?;
                if let Some(d) = p.parent() {
                    fsx::rmdir(d);
                }
            }
        }
    }
    Ok(gone)
}

/// Cutoff time for --prune/--expire values.
fn expiry(v: Option<&str>) -> Result<i64> {
    Ok(match v {
        Some("now" | "all" | "") => i64::MAX,
        Some(s) if s.ends_with(".ago") || s.contains("weeks") => crate::date::now() - 14 * 86400,
        Some(s) => crate::date::parse(s).ok_or_else(|| crate::err!("malformed expiration date '{}'", s))?.0,
        None => crate::date::now() - 14 * 86400,
    })
}

pub fn prune(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["expire=", "n|dry-run", "v|verbose"])?;
    let repo = cx.repo()?;
    let gone = prune_loose(repo, expiry(o.get("expire").or(Some("now")))?, o.has("n"))?;
    if o.has("n") || o.has("v") {
        for g in gone {
            say!(cx, "{}", g);
        }
    }
    Ok(0)
}

pub fn gc(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["aggressive", "auto", "prune?", "no-prune", "q|quiet", "window=", "depth="])?;
    let repo = cx.repo()?;
    if o.has("auto") && repo.odb.loose_ids().len() < 6700 && repo.odb.packs().len() < 50 {
        return Ok(0);
    }
    repo.refs.pack(&|o| crate::rev::peel(repo, o, None).ok().filter(|p| p != o))?;
    do_repack(repo, &o, true, true, repo.is_bare())?;
    if !o.has("no-prune") {
        prune_loose(repo, expiry(o.get("prune"))?, false)?;
    }
    commitgraph::write(repo, true)?;
    Ok(0)
}

pub fn pack_refs(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    Opts::parse(argv, &["all", "prune", "no-prune"])?;
    let repo = cx.repo()?;
    repo.refs.pack(&|o| crate::rev::peel(repo, o, None).ok().filter(|p| p != o))?;
    Ok(0)
}

pub fn commit_graph(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["reachable", "changed-paths", "no-changed-paths", "no-progress"])?;
    let repo = cx.repo()?;
    match o.args.first().map(String::as_str) {
        Some("write") => {
            commitgraph::write(repo, o.has("changed-paths"))?;
        }
        Some("verify") => match commitgraph::CommitGraph::open(repo.odb.dir(), repo.algo)? {
            Some(g) => g.verify(repo).map_err(|e| Error { code: 1, ..e })?,
            None => return Ok(0),
        },
        _ => bail!("usage: cairn commit-graph (write [--changed-paths] | verify)"),
    }
    Ok(0)
}

pub fn multi_pack_index(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["no-progress"])?;
    let repo = cx.repo()?;
    match o.args.first().map(String::as_str) {
        Some("write") => {
            midx::write(repo)?;
        }
        Some("verify") => match midx::Midx::open(repo.odb.dir(), repo.algo)? {
            Some(m) => m.verify(repo).map_err(|e| Error { code: 1, ..e })?,
            None => return Ok(0),
        },
        _ => bail!("usage: cairn multi-pack-index (write | verify)"),
    }
    Ok(0)
}

pub fn pack_objects(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["stdout", "window=", "depth=", "all", "revs", "q", "no-ofs"])?;
    let repo = cx.repo()?;
    let items = if o.has("all") {
        reachable(repo)?
    } else {
        let mut v = Vec::new();
        for l in std::io::read_to_string(std::io::stdin())?.lines() {
            let (h, n) = l.split_once(' ').unwrap_or((l, ""));
            let oid = Oid::parse_or_err(h)?;
            v.push(Item { kind: repo.odb.header(&oid)?.0, oid, name: n.as_bytes().to_vec() });
        }
        v
    };
    let opts = PackOpts { ofs: !o.has("no-ofs"), ..pack_opts(repo, &o) };
    let b = packer::build(&repo.odb, items, &opts)?;
    if o.has("stdout") {
        cx.write(&b.data)?;
        return Ok(0);
    }
    let Some(base) = o.args.first() else { bail!("base name required") };
    let mut e = b.entries;
    fsx::write_new(Path::new(&format!("{}-{}.pack", base, b.sum)), &b.data)?;
    fsx::write_new(Path::new(&format!("{}-{}.idx", base, b.sum)), &idx::write(&mut e, &b.sum, repo.algo))?;
    say!(cx, "{}", b.sum);
    Ok(0)
}

pub fn index_pack(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["stdin", "fix-thin", "o=", "v", "strict"])?;
    let repo = cx.repo()?;
    if o.has("stdin") {
        let mut d = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut d)?;
        let mut x = indexpack::index(&repo.odb, d, o.has("fix-thin"))?;
        indexpack::store(&repo.odb, &x.data, &x.sum, &mut x.entries, None)?;
        say!(cx, "pack\t{}", x.sum);
        return Ok(0);
    }
    let Some(p) = o.args.first() else { bail!("usage: cairn index-pack <pack>") };
    let mut x = indexpack::index(&repo.odb, fsx::read(Path::new(p))?, false)?;
    let out = o.get("o").map(PathBuf::from).unwrap_or_else(|| Path::new(p).with_extension("idx"));
    fsx::write_file(&out, &idx::write(&mut x.entries, &x.sum, repo.algo))?;
    say!(cx, "{}", x.sum);
    Ok(0)
}

pub fn verify_pack(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["v|verbose", "s"])?;
    let repo = cx.repo()?;
    let mut lines = Vec::new();
    for a in &o.args {
        let p = Path::new(a).with_extension("idx");
        verify_one(repo, &p).map_err(|e| Error::with_code(1, format!("{}: {}", a, e)))?;
        if o.has("v") {
            lines.push(format!("{}: ok\n", p.with_extension("pack").display()));
        }
    }
    cx.print(&lines.concat())?;
    Ok(0)
}

/// Full check of a pack against its index.
pub fn verify_one(repo: &Repo, p: &Path) -> Result<()> {
    let ix = idx::Idx::parse(fsx::read(p)?, repo.algo)?;
    if !ix.verify(repo.algo) {
        bail!("index checksum mismatch");
    }
    let empty = crate::odb::Odb::open(Path::new("/nonexistent"), repo.algo);
    let x = indexpack::index(&empty, fsx::read(&p.with_extension("pack"))?, false)?;
    if x.sum.as_bytes() != ix.pack_checksum() || x.entries.len() != ix.len() {
        bail!("pack does not match its index");
    }
    for e in &x.entries {
        let Some(i) = ix.position(&e.oid) else { bail!("object {} is not in the index", e.oid) };
        if ix.offset(i) != e.offset || ix.crc(i).is_some_and(|c| c != e.crc) {
            bail!("index entry for {} is wrong", e.oid);
        }
    }
    Ok(())
}
