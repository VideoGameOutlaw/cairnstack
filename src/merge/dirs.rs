//! Directory rename detection: a file added under a directory that the other
//! side renamed away follows the directory.

use super::ort::Files;
use std::collections::{BTreeMap, HashMap, HashSet};

fn parent(p: &[u8]) -> Option<&[u8]> {
    p.iter().rposition(|&c| c == b'/').map(|i| &p[..i])
}

/// Directories of `base` that no longer exist on the renaming side, mapped to
/// where most of their files went. `renames` maps new path to old path.
pub fn renamed_dirs(base: &Files, side: &Files, renames: &BTreeMap<Vec<u8>, Vec<u8>>) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let mut counts: HashMap<Vec<u8>, HashMap<Vec<u8>, usize>> = HashMap::new();
    for (new, old) in renames {
        // Walk up while trailing components agree: a/b/c -> x/b/c also counts a -> x.
        let (mut o, mut n) = (old.as_slice(), new.as_slice());
        while let Some(po) = parent(o) {
            let pn = parent(n).unwrap_or(b"");
            if po == pn {
                break;
            }
            *counts.entry(po.to_vec()).or_default().entry(pn.to_vec()).or_default() += 1;
            let last = |p: &[u8]| p.rsplit(|&c| c == b'/').next().map(<[u8]>::to_vec);
            if pn.is_empty() || last(po) != last(pn) {
                break;
            }
            (o, n) = (po, pn);
        }
    }
    let mut live: HashSet<&[u8]> = HashSet::new();
    for p in side.keys() {
        let mut q = p.as_slice();
        while let Some(d) = parent(q) {
            if !live.insert(d) {
                break;
            }
            q = d;
        }
    }
    let mut out = BTreeMap::new();
    for (old, tgt) in counts {
        if live.contains(old.as_slice()) || !base.keys().any(|p| p.starts_with(&old)) {
            continue;
        }
        let max = tgt.values().copied().max().unwrap_or(0);
        let best: Vec<_> = tgt.iter().filter(|x| *x.1 == max).collect();
        // A tie means the split is ambiguous and no directory rename applies.
        if let [(d, _)] = best[..] {
            out.insert(old, d.clone());
        }
    }
    out
}

/// New location for a path under a renamed directory, deepest match first.
pub fn relocate(path: &[u8], dirs: &BTreeMap<Vec<u8>, Vec<u8>>) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let mut q = path;
    while let Some(d) = parent(q) {
        if let Some(t) = dirs.get(d) {
            let rest = &path[d.len() + 1..];
            let mut n = t.clone();
            if !n.is_empty() {
                n.push(b'/');
            }
            n.extend_from_slice(rest);
            return Some((n, d.to_vec(), t.clone()));
        }
        q = d;
    }
    None
}
