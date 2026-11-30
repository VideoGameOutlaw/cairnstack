//! Comparing trees, and the list of file-level changes that diff commands share.

use crate::error::Result;
use crate::hash::Oid;
use crate::object::{canon_mode, tree_name_cmp, TreeEntry};
use crate::odb::Odb;
use std::cmp::Ordering;

/// One side of a file change.
#[derive(Clone, Debug, PartialEq)]
pub struct Side {
    pub path: Vec<u8>,
    pub mode: u32,
    /// Zero when the content is only in the work tree.
    pub oid: Oid,
}

/// A file-level change. `score` is set for renames and copies (0..=60000).
#[derive(Clone, Debug, PartialEq)]
pub struct FileDiff {
    pub old: Option<Side>,
    pub new: Option<Side>,
    pub score: Option<u32>,
    pub copy: bool,
    pub unmerged: bool,
}

impl FileDiff {
    pub fn new(old: Option<Side>, new: Option<Side>) -> FileDiff {
        FileDiff { old, new, score: None, copy: false, unmerged: false }
    }
    /// The path to sort and display by.
    pub fn path(&self) -> &[u8] {
        match (&self.new, &self.old) {
            (Some(s), _) | (None, Some(s)) => &s.path,
            _ => b"",
        }
    }
    pub fn status(&self) -> char {
        if self.unmerged {
            return 'U';
        }
        match (&self.old, &self.new) {
            (None, _) => 'A',
            (_, None) => 'D',
            (Some(_), Some(_)) if self.score.is_some() => {
                if self.copy {
                    'C'
                } else {
                    'R'
                }
            }
            (Some(a), Some(b)) if a.mode & 0o170000 != b.mode & 0o170000 => 'T',
            _ => 'M',
        }
    }
}

/// Differences between two trees (None is the empty tree), sorted by path.
pub fn diff_trees(odb: &Odb, a: Option<&Oid>, b: Option<&Oid>, filter: &dyn Fn(&[u8], bool) -> bool) -> Result<Vec<FileDiff>> {
    let mut out = Vec::new();
    walk(odb, a, b, &mut Vec::new(), &mut out, filter)?;
    out.sort_by(|x, y| x.path().cmp(y.path()));
    Ok(out)
}

/// Accept everything.
pub fn all(_: &[u8], _: bool) -> bool {
    true
}

fn walk(
    odb: &Odb,
    a: Option<&Oid>,
    b: Option<&Oid>,
    pre: &mut Vec<u8>,
    out: &mut Vec<FileDiff>,
    filter: &dyn Fn(&[u8], bool) -> bool,
) -> Result<()> {
    if a == b {
        return Ok(());
    }
    if pre.len() > crate::objects::MAX_PATH {
        crate::bail!("tree nesting too deep");
    }
    let load = |t: Option<&Oid>| -> Result<Vec<TreeEntry>> {
        match t {
            Some(o) => odb.tree(o),
            None => Ok(vec![]),
        }
    };
    let (ta, tb) = (load(a)?, load(b)?);
    let (mut i, mut j) = (0, 0);
    while i < ta.len() || j < tb.len() {
        let ord = match (ta.get(i), tb.get(j)) {
            (Some(x), Some(y)) => tree_name_cmp(&x.name, x.is_tree(), &y.name, y.is_tree()),
            (Some(_), None) => Ordering::Less,
            _ => Ordering::Greater,
        };
        let x = (ord != Ordering::Greater).then(|| &ta[i]);
        let y = (ord != Ordering::Less).then(|| &tb[j]);
        i += x.is_some() as usize;
        j += y.is_some() as usize;
        if let (Some(x), Some(y)) = (x, y) {
            if x.oid == y.oid && x.mode == y.mode {
                continue;
            }
        }
        let Some(name) = x.or(y).map(|e| &e.name) else { break };
        let n = pre.len();
        pre.extend_from_slice(name);
        let sub = |e: Option<&TreeEntry>| e.filter(|e| e.is_tree()).map(|e| e.oid);
        let file = |e: Option<&TreeEntry>| {
            e.filter(|e| !e.is_tree()).map(|e| Side { path: pre.clone(), mode: canon_mode(e.mode), oid: e.oid })
        };
        let (fa, fb) = (file(x), file(y));
        if (fa.is_some() || fb.is_some()) && filter(pre, false) && fa != fb {
            out.push(FileDiff::new(fa, fb));
        }
        let (sa, sb) = (sub(x), sub(y));
        if sa.is_some() || sb.is_some() {
            pre.push(b'/');
            if filter(pre, true) {
                walk(odb, sa.as_ref(), sb.as_ref(), pre, out, filter)?;
            }
        }
        pre.truncate(n);
    }
    Ok(())
}

/// Whether two trees are the same under a path filter.
pub fn same_tree(odb: &Odb, a: Option<&Oid>, b: Option<&Oid>, filter: &dyn Fn(&[u8], bool) -> bool) -> Result<bool> {
    Ok(diff_trees(odb, a, b, filter)?.is_empty())
}
