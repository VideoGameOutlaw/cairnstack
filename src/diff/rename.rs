//! Rename and copy detection with git's similarity estimate.

use super::tree::{FileDiff, Side};
use crate::error::Result;
use crate::hash::Oid;
use crate::object::MODE_GITLINK;
use std::collections::HashMap;
use std::rc::Rc;

pub const MAX_SCORE: u64 = 60000;
pub const DEFAULT_SCORE: u32 = 30000;
const HASHBASE: u32 = 107_927;

/// Loads the content of a side.
pub type Loader<'a> = &'a dyn Fn(&Side) -> Result<Rc<Vec<u8>>>;

/// Chunk hash to byte count, sorted by hash.
type Spans = Vec<(u32, u32)>;

fn spans(d: &[u8]) -> Spans {
    let text = !super::is_binary(d);
    let mut m: HashMap<u32, u32> = HashMap::new();
    let (mut a1, mut a2, mut n) = (0u32, 0u32, 0u32);
    for (i, &c) in d.iter().enumerate() {
        if text && c == b'\r' && d.get(i + 1) == Some(&b'\n') {
            continue;
        }
        let old = a1;
        a1 = (a1 << 7) ^ (a2 >> 25);
        a2 = (a2 << 7) ^ (old >> 25);
        a1 = a1.wrapping_add(c as u32);
        n += 1;
        if n < 64 && c != b'\n' {
            continue;
        }
        *m.entry(a1.wrapping_add(a2.wrapping_mul(0x61)) % HASHBASE).or_default() += n;
        (a1, a2, n) = (0, 0, 0);
    }
    if n > 0 {
        *m.entry(a1.wrapping_add(a2.wrapping_mul(0x61)) % HASHBASE).or_default() += n;
    }
    let mut v: Spans = m.into_iter().collect();
    v.sort_unstable();
    v
}

fn copied(a: &Spans, b: &Spans) -> u64 {
    let (mut i, mut j, mut n) = (0, 0, 0u64);
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                n += a[i].1.min(b[j].1) as u64;
                i += 1;
                j += 1;
            }
        }
    }
    n
}

struct Cache<'a> {
    load: Loader<'a>,
    data: HashMap<(Oid, Vec<u8>), Rc<(usize, Spans)>>,
}

impl Cache<'_> {
    fn get(&mut self, s: &Side) -> Result<Rc<(usize, Spans)>> {
        let k = (s.oid, s.path.clone());
        if let Some(v) = self.data.get(&k) {
            return Ok(v.clone());
        }
        let d = (self.load)(s)?;
        let v = Rc::new((d.len(), spans(&d)));
        self.data.insert(k, v.clone());
        Ok(v)
    }
    /// Similarity of two regular files.
    fn score(&mut self, a: &Side, b: &Side, min: u32) -> Result<u32> {
        let reg = |s: &Side| s.mode & 0o170000 == 0o100000;
        if !reg(a) || !reg(b) {
            return Ok(0);
        }
        let (x, y) = (self.get(a)?, self.get(b)?);
        let (max, lo) = (x.0.max(y.0) as u64, x.0.min(y.0) as u64);
        if max * (MAX_SCORE - min as u64) < (max - lo) * MAX_SCORE || x.0 == 0 || y.0 == 0 {
            return Ok(0);
        }
        Ok((copied(&x.1, &y.1) * MAX_SCORE / max) as u32)
    }
}

fn base(p: &[u8]) -> &[u8] {
    p.rsplit(|&c| c == b'/').next().unwrap_or(p)
}

/// Content dissimilarity used by `-B`-style reporting and `similarity` lines.
pub fn percent(score: u32) -> u32 {
    (score as u64 * 100 / MAX_SCORE) as u32
}

pub struct RenameOpts {
    pub min: u32,
    /// Detect copies from modified files.
    pub copies: bool,
    /// Also consider unmodified files as copy sources.
    pub extra_sources: Vec<Side>,
    pub limit: usize,
}

impl Default for RenameOpts {
    fn default() -> Self {
        RenameOpts { min: DEFAULT_SCORE, copies: false, extra_sources: vec![], limit: 1000 }
    }
}

/// Pair deletions with additions in place.
pub fn detect(diffs: Vec<FileDiff>, o: &RenameOpts, load: Loader) -> Result<Vec<FileDiff>> {
    let usable = |s: &Side| s.mode != MODE_GITLINK;
    let mut dst: Vec<usize> = Vec::new();
    // Source side, whether it disappears, and use count.
    let mut src: Vec<(Side, bool, usize)> = Vec::new();
    for (i, d) in diffs.iter().enumerate() {
        match (&d.old, &d.new) {
            (None, Some(n)) if usable(n) && d.score.is_none() => dst.push(i),
            (Some(s), None) if usable(s) => src.push((s.clone(), true, 0)),
            (Some(s), Some(_)) if o.copies && usable(s) => src.push((s.clone(), false, 1)),
            _ => {}
        }
    }
    for s in &o.extra_sources {
        if o.copies && usable(s) && !src.iter().any(|x| x.0.path == s.path) {
            src.push((s.clone(), false, 1));
        }
    }
    if dst.is_empty() || src.is_empty() {
        return Ok(diffs);
    }
    let mut pick: HashMap<usize, (usize, u32)> = HashMap::new();
    let dside = |i: usize| -> &Side {
        diffs[i].new.as_ref().unwrap_or(&src[0].0)
    };
    let mut used: Vec<usize> = src.iter().map(|s| s.2).collect();
    // Exact renames.
    let mut by_oid: HashMap<Oid, Vec<usize>> = HashMap::new();
    for (k, s) in src.iter().enumerate() {
        by_oid.entry(s.0.oid).or_default().push(k);
    }
    for &d in &dst {
        let n = dside(d);
        let mut best: Option<(i32, usize)> = None;
        for &k in by_oid.get(&n.oid).map_or(&[][..], |v| v) {
            let s = &src[k].0;
            if n.oid.is_zero() || (s.mode & 0o170000) != (n.mode & 0o170000) {
                continue;
            }
            if used[k] > 0 && !o.copies {
                continue;
            }
            let sc = (used[k] == 0) as i32 + (base(&s.path) == base(&n.path)) as i32;
            if best.is_none_or(|b| sc > b.0) {
                best = Some((sc, k));
            }
        }
        if let Some((_, k)) = best {
            used[k] += 1;
            pick.insert(d, (k, MAX_SCORE as u32));
        }
    }
    let mut cache = Cache { load, data: HashMap::new() };
    // Files whose basename is unique on both sides pair up first.
    if !o.copies {
        let mut s_base: HashMap<&[u8], Vec<usize>> = HashMap::new();
        let mut d_base: HashMap<&[u8], Vec<usize>> = HashMap::new();
        for (k, s) in src.iter().enumerate().filter(|(k, _)| used[*k] == 0) {
            s_base.entry(base(&s.0.path)).or_default().push(k);
        }
        for &d in dst.iter().filter(|d| !pick.contains_key(d)) {
            d_base.entry(base(&dside(d).path)).or_default().push(d);
        }
        let need = o.min + (MAX_SCORE as u32 - o.min) / 2;
        for (k, s) in src.iter().enumerate() {
            let b = base(&s.0.path);
            if let (Some([_]), Some([d])) = (s_base.get(b).map(|v| &v[..]), d_base.get(b).map(|v| &v[..])) {
                if used[k] == 0 {
                    let sc = cache.score(&s.0, dside(*d), need)?;
                    if sc >= need {
                        used[k] += 1;
                        pick.insert(*d, (k, sc));
                    }
                }
            }
        }
    }
    // Full similarity matrix over what is left.
    let left: Vec<usize> = dst.iter().copied().filter(|d| !pick.contains_key(d)).collect();
    let cands: Vec<usize> = (0..src.len()).filter(|&k| o.copies || used[k] == 0).collect();
    if left.len() * cands.len() <= o.limit * o.limit {
        let mut m: Vec<(u32, bool, usize, usize)> = Vec::new();
        for &d in &left {
            let mut mine: Vec<(u32, bool, usize, usize)> = Vec::new();
            for &k in &cands {
                let sc = cache.score(&src[k].0, dside(d), o.min)?;
                if sc >= o.min {
                    mine.push((sc, base(&src[k].0.path) == base(&dside(d).path), d, k));
                }
            }
            mine.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
            mine.truncate(4);
            m.extend(mine);
        }
        m.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        for round in 0..if o.copies { 2 } else { 1 } {
            for &(sc, _, d, k) in &m {
                if pick.contains_key(&d) || (round == 0 && used[k] > 0) {
                    continue;
                }
                used[k] += 1;
                pick.insert(d, (k, sc));
            }
        }
    }
    // A vanished source is a rename for its last destination and a copy for others.
    let mut remaining: Vec<usize> = vec![0; src.len()];
    for (k, _) in pick.values() {
        remaining[*k] += 1;
    }
    let gone: HashMap<Vec<u8>, usize> =
        src.iter().enumerate().filter(|(_, s)| s.1).map(|(k, s)| (s.0.path.clone(), k)).collect();
    let mut out = Vec::new();
    let consumed = remaining.clone();
    for (i, d) in diffs.into_iter().enumerate() {
        if let Some(&(k, sc)) = pick.get(&i) {
            remaining[k] -= 1;
            let copy = !src[k].1 || remaining[k] > 0;
            out.push(FileDiff { old: Some(src[k].0.clone()), new: d.new, score: Some(sc), copy, unmerged: false });
            continue;
        }
        if d.new.is_none() {
            if let Some(&k) = d.old.as_ref().and_then(|s| gone.get(&s.path)) {
                if consumed[k] > 0 {
                    continue;
                }
            }
        }
        out.push(d);
    }
    Ok(out)
}
