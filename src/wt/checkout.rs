//! Writing files to the work tree and switching it between trees.

use super::attr::{Attrs, Eol};
use super::ignore::Ignore;
use super::sparse::Sparse;
use super::status::wt_changed;
use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::Oid;
use crate::index::{flatten, Entry, Index, Stat};
use crate::object::{MODE_EXEC, MODE_GITLINK, MODE_LINK};
use crate::repo::{bytes_path, Repo};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Refuse paths that could escape the work tree or touch the repository.
pub fn safe_path(p: &[u8]) -> bool {
    !p.is_empty()
        && p.split(|&c| c == b'/').all(|c| {
            !c.is_empty() && c != b"." && c != b".." && !c.eq_ignore_ascii_case(b".git") && !c.contains(&0)
        })
        && !is_hfs_dotgit(p)
}

/// `.git` spelled with code points HFS+ ignores.
fn is_hfs_dotgit(p: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(p) else { return false };
    s.split('/').any(|c| {
        let t: String = c
            .chars()
            .filter(|&ch| !matches!(ch as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff))
            .collect();
        t.len() != c.len() && t.eq_ignore_ascii_case(".git")
    })
}

/// Whether some parent of a path is a symlink or a file.
fn blocked_parent(root: &Path, p: &[u8]) -> bool {
    p.iter().enumerate().filter(|x| *x.1 == b'/').any(|(i, _)| {
        std::fs::symlink_metadata(root.join(bytes_path(&p[..i]))).is_ok_and(|m| !m.is_dir())
    })
}

/// Write one file; returns its stat data.
pub fn write_entry(repo: &Repo, attrs: &Attrs, path: &[u8], mode: u32, oid: &Oid) -> Result<Stat> {
    if !safe_path(path) {
        bail!("invalid path '{}'", String::from_utf8_lossy(path));
    }
    let root = repo.wt()?;
    let full = root.join(bytes_path(path));
    // Parents that are files or symlinks must give way to directories.
    for (i, &c) in path.iter().enumerate() {
        if c == b'/' {
            let d = root.join(bytes_path(&path[..i]));
            if std::fs::symlink_metadata(&d).is_ok_and(|m| !m.is_dir()) {
                fsx::remove(&d)?;
            }
        }
    }
    match std::fs::symlink_metadata(&full) {
        Ok(m) if m.is_dir() && mode != MODE_GITLINK => {
            remove_empty_dirs(&full);
        }
        Ok(m) if !m.is_dir() => fsx::remove(&full)?,
        _ => {}
    }
    match mode {
        MODE_GITLINK => fsx::mkdir_all(&full)?,
        MODE_LINK => fsx::symlink(&repo.odb.blob(oid)?, &full)?,
        _ => {
            let d = Eol::of(attrs, path).smudge(&repo.odb.blob(oid)?);
            fsx::write_file(&full, &d)?;
            if mode == MODE_EXEC {
                fsx::set_mode(&full, 0o755)?;
            }
        }
    }
    Ok(Stat::of(&std::fs::symlink_metadata(&full)?))
}

/// Remove a directory tree that contains only empty directories.
fn remove_empty_dirs(p: &Path) {
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                remove_empty_dirs(&e.path());
            }
        }
    }
    fsx::rmdir(p);
}

/// Delete a tracked file and any directories left empty.
pub fn remove_path(repo: &Repo, path: &[u8]) -> Result<()> {
    let root = repo.wt()?;
    if blocked_parent(root, path) {
        return Ok(());
    }
    let full = root.join(bytes_path(path));
    if std::fs::symlink_metadata(&full).is_ok_and(|m| !m.is_dir()) {
        fsx::remove(&full)?;
    }
    let mut d = path;
    while let Some(i) = d.iter().rposition(|&c| c == b'/') {
        d = &d[..i];
        if !fsx::rmdir(&root.join(bytes_path(d))) {
            break;
        }
    }
    Ok(())
}

fn list(title: &str, v: &BTreeSet<Vec<u8>>, hint: &str, op: &str) -> crate::error::Error {
    let mut s = format!("{} {}:\n", title, op);
    for p in v {
        s.push_str(&format!("\t{}\n", String::from_utf8_lossy(p)));
    }
    s.push_str(hint);
    s.push_str("\nAborting");
    crate::error::Error::with_code(1, s)
}

type Flat = BTreeMap<Vec<u8>, (u32, Oid)>;

fn flat(repo: &Repo, t: Option<&Oid>) -> Result<Flat> {
    match t {
        Some(t) => Ok(flatten(&repo.odb, t)?.into_iter().map(|(p, m, o)| (p, (m, o))).collect()),
        None => Ok(Flat::new()),
    }
}

/// Two-way switch of index and work tree from `old` to `new`, keeping local
/// changes to files the switch does not touch. `verb` names the operation.
pub fn switch(repo: &Repo, ix: &mut Index, old: Option<&Oid>, new: &Oid, verb: &str) -> Result<()> {
    let (fo, fne) = (flat(repo, old)?, flat(repo, Some(new))?);
    let attrs = Attrs::new(repo)?;
    let ignore = Ignore::new(repo)?;
    let mut dirty = BTreeSet::new();
    let mut untracked = BTreeSet::new();
    let mut writes: Vec<Vec<u8>> = Vec::new();
    let mut removes: Vec<Vec<u8>> = Vec::new();
    if let Some(p) = ix.unmerged().first() {
        bail!("you need to resolve your current index first\n{}: needs merge", String::from_utf8_lossy(p));
    }
    let paths: BTreeSet<&Vec<u8>> = fo.keys().chain(fne.keys()).collect();
    for p in paths {
        let (o, n) = (fo.get(p), fne.get(p));
        if o == n {
            continue;
        }
        let cur = ix.get(p, 0);
        let cv = cur.map(|e| (e.mode, e.oid));
        if cv.as_ref() == n {
            // Already as wanted in the index; leave the work tree alone.
            continue;
        }
        if cv.as_ref() != o {
            dirty.insert(p.clone());
            continue;
        }
        match cur {
            Some(e) => {
                let on_disk = std::fs::symlink_metadata(repo.wt_path(p)?).is_ok();
                if !e.skip_worktree && on_disk && wt_changed(repo, &attrs, ix, e)?.is_some() {
                    dirty.insert(p.clone());
                    continue;
                }
            }
            None => {
                if untracked_in_way(repo, ix, &ignore, &fo, p, n)? {
                    untracked.insert(p.clone());
                    continue;
                }
            }
        }
        if n.is_some() {
            writes.push(p.clone());
        } else {
            removes.push(p.clone());
        }
    }
    if !dirty.is_empty() {
        return Err(list(
            "Your local changes to the following files would be overwritten by",
            &dirty,
            &format!("Please commit your changes or stash them before you {}.", if verb == "merge" { "merge" } else { "switch branches" }),
            verb,
        ));
    }
    if !untracked.is_empty() {
        return Err(list(
            "The following untracked working tree files would be overwritten by",
            &untracked,
            &format!("Please move or remove them before you {}.", if verb == "merge" { "merge" } else { "switch branches" }),
            verb,
        ));
    }
    apply(repo, ix, &fne, &writes, &removes)
}

/// Whether creating `p` would destroy an untracked file.
fn untracked_in_way(repo: &Repo, ix: &Index, ignore: &Ignore, fo: &Flat, p: &[u8], n: Option<&(u32, Oid)>) -> Result<bool> {
    let Some(n) = n else { return Ok(false) };
    let full = repo.wt_path(p)?;
    // A parent that is an untracked file blocks too.
    for (i, &c) in p.iter().enumerate() {
        if c == b'/' {
            let d = &p[..i];
            if std::fs::symlink_metadata(repo.wt_path(d)?).is_ok_and(|m| !m.is_dir())
                && ix.get(d, 0).is_none()
                && !fo.contains_key(d)
            {
                return Ok(!ignore.is_ignored(d, false));
            }
            if ix.get(d, 0).is_some() {
                return Ok(false);
            }
        }
    }
    let Ok(m) = std::fs::symlink_metadata(&full) else { return Ok(false) };
    if m.is_dir() {
        if n.0 == MODE_GITLINK {
            return Ok(false);
        }
        // Fine if everything below is tracked and going away.
        let mut pre = p.to_vec();
        pre.push(b'/');
        return has_untracked(repo, ix, ignore, &pre);
    }
    if ignore.is_ignored(p, false) {
        return Ok(false);
    }
    // Identical content is not a loss.
    let attrs = Attrs::new(repo)?;
    let (mode, oid) = super::status::hash_file(repo, &attrs, p, &full, &m, false)?;
    Ok((mode, oid) != *n)
}

fn has_untracked(repo: &Repo, ix: &Index, ignore: &Ignore, dir: &[u8]) -> Result<bool> {
    let Ok(rd) = std::fs::read_dir(repo.wt_path(dir)?) else { return Ok(false) };
    for e in rd.flatten() {
        use std::os::unix::ffi::OsStrExt;
        let mut p = dir.to_vec();
        p.extend_from_slice(e.file_name().as_bytes());
        if e.file_type()?.is_dir() {
            p.push(b'/');
            if has_untracked(repo, ix, ignore, &p)? {
                return Ok(true);
            }
        } else if ix.get(&p, 0).is_none() && !ignore.is_ignored(&p, false) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn apply(repo: &Repo, ix: &mut Index, new: &Flat, writes: &[Vec<u8>], removes: &[Vec<u8>]) -> Result<()> {
    let sparse = Sparse::load(repo)?;
    let mut all = Vec::new();
    for p in writes {
        if let Some(f) = new.get(p) {
            all.push((p, *f));
        }
    }
    repo.odb.fetch_missing(&all.iter().filter(|x| x.1 .0 != MODE_GITLINK).map(|x| x.1 .1).collect::<Vec<_>>())?;
    for p in removes {
        if !ix.get(p, 0).is_some_and(|e| e.skip_worktree) {
            remove_path(repo, p)?;
        }
        ix.remove(p);
    }
    // Attribute files first: they govern how the rest is written.
    all.sort_by_key(|(p, _)| !p.ends_with(b".gitattributes"));
    let mut attrs = Attrs::new(repo)?;
    let mut stale = false;
    for (p, (mode, oid)) in all {
        let is_attr = p.ends_with(b".gitattributes");
        if stale && !is_attr {
            attrs = Attrs::new(repo)?;
            stale = false;
        }
        let mut e = Entry::new(p, mode, oid, 0);
        if sparse.as_ref().is_some_and(|s| !s.included(p)) {
            e.skip_worktree = true;
        } else {
            e.stat = write_entry(repo, &attrs, p, mode, &oid)?;
        }
        stale |= is_attr;
        ix.add(e);
    }
    Ok(())
}

/// Make index and work tree match a tree, discarding tracked changes.
pub fn reset_hard(repo: &Repo, ix: &mut Index, tree: Option<&Oid>) -> Result<()> {
    let new = flat(repo, tree)?;
    let sparse = Sparse::load(repo)?;
    let attrs = Attrs::new(repo)?;
    let olds: BTreeSet<Vec<u8>> = ix.entries.iter().map(|e| e.path.clone()).collect();
    let mut removes = Vec::new();
    let mut writes = Vec::new();
    for p in olds.iter().chain(new.keys()).collect::<BTreeSet<_>>() {
        match new.get(p) {
            None => removes.push(p.clone()),
            Some(n) => {
                let keep = match ix.get(p, 0) {
                    Some(e) if (e.mode, e.oid) == *n => {
                        let want = sparse.as_ref().is_none_or(|s| s.included(p));
                        if want == e.skip_worktree {
                            false
                        } else {
                            e.skip_worktree || wt_changed(repo, &attrs, ix, e)?.is_none()
                        }
                    }
                    _ => false,
                };
                if !keep {
                    writes.push(p.clone());
                }
            }
        }
    }
    // Paths only present as conflict stages disappear from the work tree too.
    apply(repo, ix, &new, &writes, &removes)
}

/// Update skip-worktree bits and files after sparse patterns changed.
pub fn apply_sparse(repo: &Repo, ix: &mut Index) -> Result<Vec<Vec<u8>>> {
    let sparse = Sparse::load(repo)?;
    let attrs = Attrs::new(repo)?;
    let mut kept = Vec::new();
    let mut es = std::mem::take(&mut ix.entries);
    for e in es.iter_mut().filter(|e| e.stage == 0) {
        let want = sparse.as_ref().is_none_or(|s| s.included(&e.path));
        if want && e.skip_worktree {
            e.skip_worktree = false;
            if std::fs::symlink_metadata(repo.wt_path(&e.path)?).is_err() {
                e.stat = write_entry(repo, &attrs, &e.path, e.mode, &e.oid)?;
            }
        } else if !want && !e.skip_worktree {
            let exists = std::fs::symlink_metadata(repo.wt_path(&e.path)?).is_ok();
            if exists && wt_changed(repo, &attrs, ix, e)?.is_some() {
                kept.push(e.path.clone());
                continue;
            }
            if exists {
                remove_path(repo, &e.path)?;
            }
            e.skip_worktree = true;
            e.stat = Stat::default();
        }
    }
    ix.entries = es;
    Ok(kept)
}
