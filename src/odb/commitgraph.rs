//! Commit-graph files: reading and writing, with corrected commit dates
//! (generation v2), topological levels and changed-path Bloom filters.

use super::idx::{be32, be64};
use crate::bail;
use crate::diff::tree::diff_trees;
use crate::error::Result;
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::repo::Repo;
use crate::walk::{History, Info};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

const NO_PARENT: u32 = 0x7000_0000;
const EXTRA: u32 = 0x8000_0000;
const HASHES: u32 = 7;
const BITS_PER_ENTRY: usize = 10;
const MAX_CHANGED: usize = 512;

pub struct CommitGraph {
    d: Vec<u8>,
    algo: Algo,
    n: usize,
    fan: usize,
    ids: usize,
    data: usize,
    edges: Option<(usize, usize)>,
    gen: Option<usize>,
    bloom: Option<(usize, usize, usize)>,
}

impl CommitGraph {
    /// Open `info/commit-graph` if present.
    pub fn open(objects: &Path, algo: Algo) -> Result<Option<CommitGraph>> {
        match fsx::read_opt(&objects.join("info/commit-graph"))? {
            Some(d) => CommitGraph::parse(d, algo).map(Some),
            None => Ok(None),
        }
    }

    pub fn parse(d: Vec<u8>, algo: Algo) -> Result<CommitGraph> {
        let hl = algo.len();
        if d.len() < 8 + hl + 1024 || &d[..4] != b"CGPH" || d[4] != 1 || d[5] != algo.version_byte() {
            bail!("commit-graph: bad header");
        }
        let chunks = d[6] as usize;
        let end = d.len() - hl;
        let mut map: HashMap<[u8; 4], (usize, usize)> = HashMap::new();
        if 8 + (chunks + 1) * 12 > end {
            bail!("commit-graph: truncated chunk table");
        }
        for i in 0..chunks {
            let p = 8 + i * 12;
            let (s, e) = (be64(&d, p + 4) as usize, be64(&d, p + 16) as usize);
            if s > e || e > end {
                bail!("commit-graph: bad chunk offsets");
            }
            map.insert([d[p], d[p + 1], d[p + 2], d[p + 3]], (s, e - s));
        }
        let need = |k: &[u8; 4]| map.get(k).copied().ok_or_else(|| crate::err!("commit-graph: missing chunk"));
        let (fan, fl) = need(b"OIDF")?;
        let (ids, il) = need(b"OIDL")?;
        let (data, dl) = need(b"CDAT")?;
        if fl < 1024 {
            bail!("commit-graph: short fanout");
        }
        let n = be32(&d, fan + 1020) as usize;
        if il != n * hl || dl != n * (hl + 16) || (0..255).any(|i| be32(&d, fan + 4 * i) > be32(&d, fan + 4 * i + 4)) {
            bail!("commit-graph: inconsistent sizes");
        }
        if map.contains_key(b"BASE") {
            bail!("commit-graph chains are not supported");
        }
        let gen = map.get(b"GDA2").filter(|g| g.1 == n * 4).map(|g| g.0);
        let bloom = match (map.get(b"BIDX"), map.get(b"BDAT")) {
            (Some(i), Some(b)) if i.1 == n * 4 && b.1 >= 12 && be32(&d, b.0) == 1 => Some((i.0, b.0, b.1)),
            _ => None,
        };
        let edges = map.get(b"EDGE").copied();
        Ok(CommitGraph { algo, n, fan, ids, data, edges, gen, bloom, d })
    }

    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    pub fn id(&self, i: usize) -> Oid {
        let hl = self.algo.len();
        Oid::from_bytes(&self.d[self.ids + i * hl..self.ids + (i + 1) * hl])
    }

    pub fn find(&self, o: &Oid) -> Option<usize> {
        let b = o.as_bytes()[0] as usize;
        let mut lo = if b == 0 { 0 } else { be32(&self.d, self.fan + 4 * (b - 1)) as usize };
        let mut hi = be32(&self.d, self.fan + 4 * b) as usize;
        while lo < hi {
            let m = (lo + hi) / 2;
            match self.id(m).cmp(o) {
                std::cmp::Ordering::Equal => return Some(m),
                std::cmp::Ordering::Less => lo = m + 1,
                std::cmp::Ordering::Greater => hi = m,
            }
        }
        None
    }

    pub fn info(&self, i: usize) -> Info {
        let hl = self.algo.len();
        let p = self.data + i * (hl + 16);
        let tree = Oid::from_bytes(&self.d[p..p + hl]);
        let mut parents = Vec::new();
        let (p1, p2) = (be32(&self.d, p + hl), be32(&self.d, p + hl + 4));
        let mut add = |x: u32| {
            if (x as usize) < self.n {
                parents.push(self.id(x as usize));
            }
        };
        if p1 != NO_PARENT {
            add(p1);
        }
        if p2 & EXTRA != 0 && p2 != NO_PARENT {
            if let Some((e, len)) = self.edges {
                let mut k = (p2 & !EXTRA) as usize;
                while (k + 1) * 4 <= len {
                    let v = be32(&self.d, e + 4 * k);
                    add(v & !EXTRA);
                    if v & EXTRA != 0 {
                        break;
                    }
                    k += 1;
                }
            }
        } else if p2 != NO_PARENT {
            add(p2);
        }
        let gt = be64(&self.d, p + hl + 8);
        let level = gt >> 34;
        Info {
            tree,
            parents,
            time: (gt & 0x3_ffff_ffff) as i64,
            generation: Some(level),
        }
    }

    /// Corrected commit date, when the file carries generation v2.
    pub fn corrected_date(&self, i: usize) -> Option<u64> {
        let off = be32(&self.d, self.gen? + 4 * i);
        (off & 0x8000_0000 == 0).then(|| self.info(i).time as u64 + off as u64)
    }

    /// Whether commit `i` may have changed `path` against its first parent.
    /// None when no filter was stored.
    pub fn maybe_changed(&self, i: usize, path: &[u8]) -> Option<bool> {
        let (bi, bd, blen) = self.bloom?;
        let start = if i == 0 { 0 } else { be32(&self.d, bi + 4 * (i - 1)) as usize };
        let end = be32(&self.d, bi + 4 * i) as usize;
        if start >= end || 12 + end > blen {
            return None;
        }
        let f = &self.d[bd + 12 + start..bd + 12 + end];
        let bits = f.len() as u64 * 8;
        Some(bloom_hashes(path).all(|h| {
            let b = h as u64 % bits;
            f[(b / 8) as usize] >> (b % 8) & 1 == 1
        }))
    }

    /// Verify checksum and the stored facts against the objects.
    pub fn verify(&self, repo: &Repo) -> Result<()> {
        let end = self.d.len() - self.algo.len();
        if self.algo.digest(&self.d[..end]).as_bytes() != &self.d[end..] {
            bail!("the commit-graph file has incorrect checksum and is likely corrupt");
        }
        for i in 0..self.n {
            let o = self.id(i);
            let c = repo.odb.commit(&o)?;
            let g = self.info(i);
            if g.tree != c.tree || g.parents != c.parents || g.time != c.commit_time() {
                bail!("commit-graph disagrees with object {}", o);
            }
            for p in &c.parents {
                let ok = self.find(p).is_some_and(|k| self.info(k).generation < g.generation);
                if !ok {
                    bail!("commit-graph generation of {} is too low", o);
                }
            }
        }
        Ok(())
    }
}

/// Murmur3 (32 bit) with git's version 1 quirk: bytes are sign-extended.
fn murmur3(seed: u32, d: &[u8]) -> u32 {
    let (c1, c2) = (0xcc9e_2d51u32, 0x1b87_3593u32);
    let x = |b: u8| b as i8 as i32 as u32;
    let mut h = seed;
    let mut it = d.chunks_exact(4);
    for w in &mut it {
        let mut k = x(w[0]) | x(w[1]) << 8 | x(w[2]) << 16 | x(w[3]) << 24;
        k = k.wrapping_mul(c1).rotate_left(15).wrapping_mul(c2);
        h = (h ^ k).rotate_left(13).wrapping_mul(5).wrapping_add(0xe654_6b64);
    }
    let r = it.remainder();
    let mut k = 0u32;
    for (i, &b) in r.iter().enumerate() {
        k ^= x(b) << (8 * i);
    }
    if !r.is_empty() {
        h ^= k.wrapping_mul(c1).rotate_left(15).wrapping_mul(c2);
    }
    h ^= d.len() as u32;
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^ h >> 16
}

fn bloom_hashes(path: &[u8]) -> impl Iterator<Item = u32> {
    let (a, b) = (murmur3(0x293a_e76f, path), murmur3(0x7e64_6e2c, path));
    (0..HASHES).map(move |i| a.wrapping_add(i.wrapping_mul(b)))
}

/// Filter for one commit against its first parent.
fn bloom_filter(repo: &Repo, h: &History, c: &Oid) -> Result<Vec<u8>> {
    let i = h.info(c)?;
    let parent = match i.parents.first() {
        Some(p) => Some(h.info(p)?.tree),
        None => None,
    };
    let diffs = diff_trees(&repo.odb, parent.as_ref(), Some(&i.tree), &crate::diff::tree::all)?;
    let mut paths: BTreeSet<Vec<u8>> = BTreeSet::new();
    for d in &diffs {
        let mut p = d.path().to_vec();
        loop {
            let up = p.iter().rposition(|&x| x == b'/');
            paths.insert(p.clone());
            match up {
                Some(k) => p.truncate(k),
                None => break,
            }
        }
    }
    if diffs.len() > MAX_CHANGED || paths.len() > MAX_CHANGED {
        return Ok(vec![0xff]);
    }
    let len = (paths.len() * BITS_PER_ENTRY).div_ceil(8).max(1);
    let mut f = vec![0u8; len];
    for p in paths {
        for x in bloom_hashes(&p) {
            let b = x as u64 % (len as u64 * 8);
            f[(b / 8) as usize] |= 1 << (b % 8);
        }
    }
    Ok(f)
}

/// Write `info/commit-graph` covering everything reachable from refs.
pub fn write(repo: &Repo, bloom: bool) -> Result<usize> {
    let h = History::new(repo);
    let mut tips = Vec::new();
    for (_, o) in repo.refs.list("refs/")? {
        if let Ok(c) = crate::rev::peel(repo, &o, Some(crate::object::Kind::Commit)) {
            tips.push(c);
        }
    }
    tips.extend(repo.refs.head_id()?);
    let mut ids: Vec<Oid> = h.ancestors(&tips)?.into_iter().collect();
    ids.sort();
    if ids.is_empty() || !h.shallow().is_empty() {
        return Ok(0);
    }
    let pos: HashMap<Oid, u32> = ids.iter().enumerate().map(|(i, o)| (*o, i as u32)).collect();
    // Levels and corrected dates, parents first, without recursion.
    let mut level: HashMap<Oid, (u64, u64)> = HashMap::new();
    for o in &ids {
        let mut st = vec![*o];
        while let Some(c) = st.last().copied() {
            if level.contains_key(&c) {
                st.pop();
                continue;
            }
            let i = h.info(&c)?;
            let todo: Vec<Oid> = i.parents.iter().filter(|p| !level.contains_key(p)).copied().collect();
            if !todo.is_empty() {
                st.extend(todo);
                continue;
            }
            let lv = i.parents.iter().map(|p| level[p].0).max().unwrap_or(0) + 1;
            let cd = i.parents.iter().map(|p| level[p].1 + 1).max().unwrap_or(0).max(i.time.max(0) as u64);
            level.insert(c, (lv.min(0x3fff_ffff), cd));
            st.pop();
        }
    }
    let mut fan = Vec::new();
    let mut k = 0u32;
    for b in 0..256u32 {
        while (k as usize) < ids.len() && ids[k as usize].as_bytes()[0] as u32 <= b {
            k += 1;
        }
        fan.extend_from_slice(&k.to_be_bytes());
    }
    let (mut oidl, mut cdat, mut gda, mut gdo, mut edge) = (vec![], vec![], vec![], vec![], Vec::<u8>::new());
    let (mut bidx, mut bdat) = (Vec::new(), Vec::new());
    for x in [1u32, HASHES, BITS_PER_ENTRY as u32] {
        bdat.extend_from_slice(&x.to_be_bytes());
    }
    for o in &ids {
        let i = h.info(o)?;
        oidl.extend_from_slice(o.as_bytes());
        cdat.extend_from_slice(i.tree.as_bytes());
        let p = |n: usize| i.parents.get(n).map_or(NO_PARENT, |p| pos[p]);
        cdat.extend_from_slice(&p(0).to_be_bytes());
        if i.parents.len() > 2 {
            cdat.extend_from_slice(&(EXTRA | (edge.len() / 4) as u32).to_be_bytes());
            for (n, x) in i.parents.iter().enumerate().skip(1) {
                let last = if n + 1 == i.parents.len() { EXTRA } else { 0 };
                edge.extend_from_slice(&(pos[x] | last).to_be_bytes());
            }
        } else {
            cdat.extend_from_slice(&p(1).to_be_bytes());
        }
        let (lv, cd) = level[o];
        let t = i.time.max(0) as u64;
        cdat.extend_from_slice(&(lv << 34 | (t & 0x3_ffff_ffff)).to_be_bytes());
        let off = cd - t;
        if off > 0x7fff_ffff {
            gda.extend_from_slice(&(0x8000_0000u32 | (gdo.len() / 8) as u32).to_be_bytes());
            gdo.extend_from_slice(&off.to_be_bytes());
        } else {
            gda.extend_from_slice(&(off as u32).to_be_bytes());
        }
        if bloom {
            bdat.extend_from_slice(&bloom_filter(repo, &h, o)?);
            bidx.extend_from_slice(&((bdat.len() - 12) as u32).to_be_bytes());
        }
    }
    let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"OIDF", fan), (b"OIDL", oidl), (b"CDAT", cdat), (b"GDA2", gda)];
    if !gdo.is_empty() {
        chunks.push((b"GDO2", gdo));
    }
    if !edge.is_empty() {
        chunks.push((b"EDGE", edge));
    }
    if bloom {
        chunks.push((b"BIDX", bidx));
        chunks.push((b"BDAT", bdat));
    }
    let mut v = b"CGPH".to_vec();
    v.extend_from_slice(&[1, repo.algo.version_byte(), chunks.len() as u8, 0]);
    super::midx::put_chunks(&mut v, chunks);
    let sum = repo.algo.digest(&v);
    v.extend_from_slice(sum.as_bytes());
    let p = repo.odb.dir().join("info/commit-graph");
    // A read-only file from git would block the rename target, never the rename.
    fsx::Lock::acquire(&p)?.commit(&v)?;
    Ok(ids.len())
}
