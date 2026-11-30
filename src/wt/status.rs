//! Comparing HEAD, the index and the work tree.

use super::attr::{Attrs, Eol};
use super::ignore::Ignore;
use crate::diff::tree::{FileDiff, Side};
use crate::error::Result;
use crate::hash::Oid;
use crate::index::{Entry, Index, Stat};
use crate::object::{Kind, MODE_EXEC, MODE_FILE, MODE_GITLINK, MODE_LINK};
use crate::repo::{path_bytes, Repo};
use std::collections::BTreeMap;
use std::fs::Metadata;
use std::path::Path;

/// Mode git would record for a file.
pub fn mode_of(m: &Metadata, repo: &Repo, old: Option<u32>) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    if m.file_type().is_symlink() {
        return MODE_LINK;
    }
    if m.is_dir() {
        return MODE_GITLINK;
    }
    if repo.config.get_bool("core.filemode") == Some(false) {
        return old.filter(|o| *o == MODE_EXEC).unwrap_or(MODE_FILE);
    }
    if m.permissions().mode() & 0o100 != 0 {
        MODE_EXEC
    } else {
        MODE_FILE
    }
}

/// Content as it would be stored, after line-ending conversion.
pub fn clean_content(repo: &Repo, attrs: &Attrs, path: &[u8], full: &Path, m: &Metadata) -> Result<Vec<u8>> {
    if m.file_type().is_symlink() {
        return Ok(path_bytes(&std::fs::read_link(full)?).to_vec());
    }
    let d = std::fs::read(full).map_err(|e| crate::err!("cannot read '{}': {}", full.display(), e))?;
    let eol = Eol::of(attrs, path);
    if eol == Eol::NONE {
        return Ok(d);
    }
    // text=auto keeps CRLF files that are already stored that way.
    let mut staged_crlf = false;
    if eol.text.is_none() && d.contains(&b'\r') {
        let ix = Index::load(&repo.index_path(), repo.algo)?;
        if let Some(e) = ix.get(path, 0) {
            if let Ok(b) = repo.odb.blob(&e.oid) {
                staged_crlf = b.windows(2).any(|w| w == b"\r\n");
            }
        }
    }
    Ok(eol.clean(d, staged_crlf))
}

/// Mode and id of a work tree file, optionally storing the blob.
pub fn hash_file(repo: &Repo, attrs: &Attrs, path: &[u8], full: &Path, m: &Metadata, write: bool) -> Result<(u32, Oid)> {
    let mode = mode_of(m, repo, None);
    if mode == MODE_GITLINK {
        let sub = Repo::open(full, &vec![])?;
        let head = sub.refs.head_id()?.ok_or_else(|| crate::err!("'{}' does not have a commit checked out", full.display()))?;
        return Ok((mode, head));
    }
    let d = clean_content(repo, attrs, path, full, m)?;
    let oid = if write {
        repo.odb.write(Kind::Blob, &d)?
    } else {
        repo.algo.object_id("blob", &d)?
    };
    Ok((mode, oid))
}

/// How a work tree file differs from its index entry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WtState {
    Deleted,
    /// New mode and id.
    Modified(u32, Oid),
}

/// Compare an index entry with the work tree; None when unchanged.
pub fn wt_changed(repo: &Repo, attrs: &Attrs, ix: &Index, e: &Entry) -> Result<Option<WtState>> {
    if e.assume_valid || e.skip_worktree {
        return Ok(None);
    }
    let full = repo.wt_path(&e.path)?;
    let m = match std::fs::symlink_metadata(&full) {
        Ok(m) => m,
        Err(_) => return Ok(Some(WtState::Deleted)),
    };
    if e.mode == MODE_GITLINK {
        if !m.is_dir() {
            return Ok(Some(WtState::Deleted));
        }
        return Ok(match Repo::open(&full, &vec![]).ok().and_then(|r| r.refs.head_id().ok().flatten()) {
            Some(h) if h != e.oid => Some(WtState::Modified(MODE_GITLINK, h)),
            _ => None,
        });
    }
    if m.is_dir() {
        return Ok(Some(WtState::Deleted));
    }
    // A symlinked parent means the tracked file itself is gone.
    let root = repo.wt()?;
    for (i, &c) in e.path.iter().enumerate() {
        if c == b'/' && std::fs::symlink_metadata(root.join(crate::repo::bytes_path(&e.path[..i]))).is_ok_and(|m| !m.is_dir()) {
            return Ok(Some(WtState::Deleted));
        }
    }
    let mode = mode_of(&m, repo, Some(e.mode));
    let st = Stat::of(&m);
    let racy = ix.mtime != (0, 0) && st.mtime >= ix.mtime;
    let fresh = st.mtime == e.stat.mtime && st.size == e.stat.size && st.ino == e.stat.ino && st.ctime == e.stat.ctime;
    if fresh && !racy && mode == e.mode && !e.intent_to_add {
        return Ok(None);
    }
    let (_, oid) = hash_file(repo, attrs, &e.path, &full, &m, false)?;
    if oid == e.oid && mode == e.mode && !e.intent_to_add {
        return Ok(None);
    }
    Ok(Some(WtState::Modified(mode, oid)))
}

/// Refresh stat data of unchanged entries. Returns whether anything changed.
pub fn refresh(repo: &Repo, ix: &mut Index) -> Result<bool> {
    let attrs = Attrs::new(repo)?;
    let mut ups = Vec::new();
    for (i, e) in ix.entries.iter().enumerate() {
        if e.stage > 0 || e.skip_worktree || e.mode == MODE_GITLINK {
            continue;
        }
        let Ok(m) = std::fs::symlink_metadata(repo.wt_path(&e.path)?) else { continue };
        let st = Stat::of(&m);
        if st != e.stat && wt_changed(repo, &attrs, ix, e)?.is_none() {
            ups.push((i, st));
        }
    }
    let any = !ups.is_empty();
    for (i, st) in ups {
        ix.entries[i].stat = st;
    }
    Ok(any)
}

/// Index against work tree.
pub fn diff_files(repo: &Repo, ix: &Index, filter: &dyn Fn(&[u8], bool) -> bool) -> Result<Vec<FileDiff>> {
    let attrs = Attrs::new(repo)?;
    let mut out = Vec::new();
    let zero = repo.algo.zero();
    let mut last: &[u8] = b"";
    for e in &ix.entries {
        if !filter(&e.path, false) {
            continue;
        }
        if e.stage > 0 {
            if last != e.path.as_slice() {
                let side = Some(Side { path: e.path.clone(), mode: 0, oid: zero });
                out.push(FileDiff { unmerged: true, ..FileDiff::new(side.clone(), side) });
            }
            last = &e.path;
            // Besides being unmerged, the file is compared with our side.
            if e.stage == 2 {
                let full = repo.wt_path(&e.path)?;
                if let Ok(m) = std::fs::symlink_metadata(&full) {
                    if !m.is_dir() {
                        let (mode, oid) = hash_file(repo, &attrs, &e.path, &full, &m, false)?;
                        if (mode, oid) != (e.mode, e.oid) {
                            let old = Side { path: e.path.clone(), mode: e.mode, oid: e.oid };
                            out.push(FileDiff::new(Some(old), Some(Side { path: e.path.clone(), mode, oid })));
                        }
                    }
                }
            }
            continue;
        }
        let old = Side { path: e.path.clone(), mode: e.mode, oid: e.oid };
        match wt_changed(repo, &attrs, ix, e)? {
            None => {}
            Some(WtState::Deleted) if e.intent_to_add => {}
            Some(WtState::Deleted) => out.push(FileDiff::new(Some(old), None)),
            Some(WtState::Modified(mode, oid)) => {
                let new = Side { path: e.path.clone(), mode, oid };
                out.push(FileDiff::new((!e.intent_to_add).then_some(old), Some(new)));
            }
        }
    }
    Ok(out)
}

/// Tree against index.
pub fn diff_index(repo: &Repo, tree: Option<&Oid>, ix: &Index, filter: &dyn Fn(&[u8], bool) -> bool) -> Result<Vec<FileDiff>> {
    let mut m: BTreeMap<Vec<u8>, (Option<Side>, Option<Side>, bool)> = BTreeMap::new();
    if let Some(t) = tree {
        for (path, mode, oid) in crate::index::flatten(&repo.odb, t)? {
            let key = path.clone();
            m.entry(key).or_default().0 = Some(Side { path, mode, oid });
        }
    }
    for e in &ix.entries {
        let s = m.entry(e.path.clone()).or_default();
        if e.stage > 0 {
            s.2 = true;
        } else if !e.intent_to_add {
            s.1 = Some(Side { path: e.path.clone(), mode: e.mode, oid: e.oid });
        }
    }
    let mut out = Vec::new();
    for (p, (a, b, unmerged)) in m {
        if !filter(&p, false) {
            continue;
        }
        if unmerged {
            let side = Some(Side { path: p, mode: 0, oid: repo.algo.zero() });
            out.push(FileDiff { unmerged: true, ..FileDiff::new(side.clone(), side) });
        } else if a != b {
            out.push(FileDiff::new(a, b));
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Untracked {
    No,
    /// Collapse directories with no tracked content.
    Normal,
    All,
    /// Every file, with ignore rules switched off.
    Raw,
}

/// Untracked paths (directories end in '/') and, separately, ignored ones.
pub fn untracked(repo: &Repo, ix: &Index, mode: Untracked, want_ignored: bool) -> Result<(Vec<Vec<u8>>, Vec<Vec<u8>>)> {
    let mut res = (Vec::new(), Vec::new());
    if mode != Untracked::No || want_ignored {
        let ig = Ignore::new(repo)?;
        let mut pre = Vec::new();
        scan(repo, ix, &ig, &mut pre, mode, want_ignored, &mut res)?;
        res.0.sort();
        res.1.sort();
    }
    Ok(res)
}

fn scan(
    repo: &Repo,
    ix: &Index,
    ig: &Ignore,
    dir: &mut Vec<u8>,
    mode: Untracked,
    want_ignored: bool,
    out: &mut (Vec<Vec<u8>>, Vec<Vec<u8>>),
) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let Ok(rd) = std::fs::read_dir(repo.wt_path(dir)?) else { return Ok(()) };
    for e in rd.flatten() {
        let name = e.file_name();
        if name.as_bytes() == b".git" {
            continue;
        }
        let n = dir.len();
        dir.extend_from_slice(name.as_bytes());
        let is_dir = e.file_type()?.is_dir();
        if is_dir {
            let raw = mode == Untracked::Raw;
            let tracked_link = ix.get(dir, 0).is_some_and(|x| x.mode == MODE_GITLINK);
            let mut d = dir.clone();
            d.push(b'/');
            if tracked_link {
                // Submodules are never scanned.
            } else if !ix.under(&d).is_empty() {
                *dir = d;
                scan(repo, ix, ig, dir, mode, want_ignored, out)?;
            } else if !raw && ig.is_ignored(dir, true) {
                if want_ignored && has_file(&e.path()) {
                    out.1.push(d);
                }
            } else if e.path().join(".git").exists() {
                out.0.push(d);
            } else if raw || mode == Untracked::All {
                *dir = d;
                scan(repo, ix, ig, dir, mode, want_ignored, out)?;
            } else {
                let mut sub = (Vec::new(), Vec::new());
                *dir = d.clone();
                scan(repo, ix, ig, dir, Untracked::Normal, want_ignored, &mut sub)?;
                if !sub.0.is_empty() {
                    if mode != Untracked::No {
                        out.0.push(d);
                    }
                    out.1.extend(sub.1);
                } else if !sub.1.is_empty() {
                    out.1.push(d);
                }
            }
        } else if !ix.contains(dir) {
            if mode != Untracked::Raw && ig.is_ignored(dir, false) {
                if want_ignored {
                    out.1.push(dir.clone());
                }
            } else if mode != Untracked::No {
                out.0.push(dir.clone());
            }
        }
        dir.truncate(n);
    }
    Ok(())
}

fn has_file(p: &Path) -> bool {
    std::fs::read_dir(p).is_ok_and(|rd| {
        rd.flatten().any(|e| if e.file_type().is_ok_and(|t| t.is_dir()) { has_file(&e.path()) } else { true })
    })
}
