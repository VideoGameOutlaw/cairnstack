//! Multi-pack index: one sorted table over all packs.

use super::idx::{be32, be64};
use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::repo::Repo;
use std::collections::HashMap;
use std::path::Path;

/// Append a chunk table (with terminator) and the chunk bodies.
pub fn put_chunks(v: &mut Vec<u8>, chunks: Vec<(&[u8; 4], Vec<u8>)>) {
    let mut off = (v.len() + 12 * (chunks.len() + 1)) as u64;
    for (id, b) in &chunks {
        v.extend_from_slice(*id);
        v.extend_from_slice(&off.to_be_bytes());
        off += b.len() as u64;
    }
    v.extend_from_slice(&[0; 4]);
    v.extend_from_slice(&off.to_be_bytes());
    for (_, b) in chunks {
        v.extend_from_slice(&b);
    }
}

pub struct Midx {
    d: Vec<u8>,
    algo: Algo,
    pub packs: Vec<String>,
    n: usize,
    fan: usize,
    ids: usize,
    off: usize,
    large: Option<(usize, usize)>,
}

impl Midx {
    pub fn open(objects: &Path, algo: Algo) -> Result<Option<Midx>> {
        match fsx::read_opt(&objects.join("pack/multi-pack-index"))? {
            Some(d) => Midx::parse(d, algo).map(Some),
            None => Ok(None),
        }
    }

    pub fn parse(d: Vec<u8>, algo: Algo) -> Result<Midx> {
        let hl = algo.len();
        if d.len() < 12 + hl + 1024 || &d[..4] != b"MIDX" || d[4] != 1 || d[5] != algo.version_byte() {
            bail!("multi-pack-index: bad header");
        }
        let (chunks, npacks) = (d[6] as usize, be32(&d, 8) as usize);
        let end = d.len() - hl;
        if 12 + (chunks + 1) * 12 > end {
            bail!("multi-pack-index: truncated chunk table");
        }
        let mut map: HashMap<[u8; 4], (usize, usize)> = HashMap::new();
        for i in 0..chunks {
            let p = 12 + i * 12;
            let (s, e) = (be64(&d, p + 4) as usize, be64(&d, p + 16) as usize);
            if s > e || e > end {
                bail!("multi-pack-index: bad chunk offsets");
            }
            map.insert([d[p], d[p + 1], d[p + 2], d[p + 3]], (s, e - s));
        }
        let need = |k: &[u8; 4]| map.get(k).copied().ok_or_else(|| crate::err!("multi-pack-index: missing chunk"));
        let (pn, pl) = need(b"PNAM")?;
        let (fan, fl) = need(b"OIDF")?;
        let (ids, il) = need(b"OIDL")?;
        let (off, ol) = need(b"OOFF")?;
        if fl < 1024 {
            bail!("multi-pack-index: short fanout");
        }
        let n = be32(&d, fan + 1020) as usize;
        if il != n * hl || ol != n * 8 || (0..255).any(|i| be32(&d, fan + 4 * i) > be32(&d, fan + 4 * i + 4)) {
            bail!("multi-pack-index: inconsistent sizes");
        }
        let packs: Vec<String> = d[pn..pn + pl]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if packs.len() != npacks {
            bail!("multi-pack-index: pack count mismatch");
        }
        let large = map.get(b"LOFF").copied();
        Ok(Midx { algo, packs, n, fan, ids, off, large, d })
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

    /// (pack number, offset) of an object.
    pub fn find(&self, o: &Oid) -> Option<(usize, u64)> {
        let b = o.as_bytes()[0] as usize;
        let mut lo = if b == 0 { 0 } else { be32(&self.d, self.fan + 4 * (b - 1)) as usize };
        let mut hi = be32(&self.d, self.fan + 4 * b) as usize;
        while lo < hi {
            let m = (lo + hi) / 2;
            match self.id(m).cmp(o) {
                std::cmp::Ordering::Equal => return self.location(m),
                std::cmp::Ordering::Less => lo = m + 1,
                std::cmp::Ordering::Greater => hi = m,
            }
        }
        None
    }

    fn location(&self, i: usize) -> Option<(usize, u64)> {
        let p = self.off + i * 8;
        let pack = be32(&self.d, p) as usize;
        let o = be32(&self.d, p + 4);
        if pack >= self.packs.len() {
            return None;
        }
        match self.large {
            Some((l, len)) if o & 0x8000_0000 != 0 => {
                let k = (o & 0x7fff_ffff) as usize * 8;
                (k + 8 <= len).then(|| (pack, be64(&self.d, l + k)))
            }
            _ => Some((pack, o as u64)),
        }
    }

    /// Check the checksum and that every entry agrees with its pack index.
    pub fn verify(&self, repo: &Repo) -> Result<()> {
        let end = self.d.len() - self.algo.len();
        if self.algo.digest(&self.d[..end]).as_bytes() != &self.d[end..] {
            bail!("incorrect checksum in multi-pack-index");
        }
        let packs = repo.odb.packs();
        for i in 0..self.n {
            let o = self.id(i);
            let Some((p, off)) = self.location(i) else { bail!("multi-pack-index: bad entry for {}", o) };
            let pack = packs.iter().find(|k| k.path.with_extension("idx").file_name().is_some_and(|f| f == self.packs[p].as_str()));
            if pack.and_then(|k| k.idx.find(&o)) != Some(off) {
                bail!("multi-pack-index: incorrect object offset for {}", o);
            }
        }
        Ok(())
    }
}

/// Write a multi-pack index over every local pack.
pub fn write(repo: &Repo) -> Result<usize> {
    repo.odb.refresh();
    let dir = repo.odb.dir().join("pack");
    let mut packs: Vec<_> = repo.odb.packs().into_iter().filter(|p| p.path.starts_with(&dir)).collect();
    packs.sort_by(|a, b| a.path.cmp(&b.path));
    // Newer packs win for duplicated objects.
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let times: Vec<_> = packs.iter().map(|p| mtime(&p.path)).collect();
    let mut best: HashMap<Oid, (usize, u64)> = HashMap::new();
    for (n, p) in packs.iter().enumerate() {
        for i in 0..p.idx.len() {
            let e = best.entry(p.idx.id(i)).or_insert((n, p.idx.offset(i)));
            if times[n] > times[e.0] {
                *e = (n, p.idx.offset(i));
            }
        }
    }
    let mut all: Vec<(Oid, usize, u64)> = best.into_iter().map(|(o, (p, f))| (o, p, f)).collect();
    all.sort();
    let mut names = Vec::new();
    for p in &packs {
        if let Some(f) = p.path.with_extension("idx").file_name() {
            names.extend_from_slice(f.to_string_lossy().as_bytes());
            names.push(0);
        }
    }
    while names.len() % 4 != 0 {
        names.push(0);
    }
    let (mut fan, mut ids, mut off, mut large) = (vec![], vec![], vec![], Vec::<u8>::new());
    let mut k = 0;
    for b in 0..256usize {
        while k < all.len() && all[k].0.as_bytes()[0] as usize <= b {
            k += 1;
        }
        fan.extend_from_slice(&(k as u32).to_be_bytes());
    }
    let need_large = all.iter().any(|e| e.2 > 0xffff_ffff);
    for (o, p, f) in &all {
        ids.extend_from_slice(o.as_bytes());
        off.extend_from_slice(&(*p as u32).to_be_bytes());
        if need_large && *f >= 0x8000_0000 {
            off.extend_from_slice(&(0x8000_0000 | (large.len() / 8) as u32).to_be_bytes());
            large.extend_from_slice(&f.to_be_bytes());
        } else {
            off.extend_from_slice(&(*f as u32).to_be_bytes());
        }
    }
    let mut chunks: Vec<(&[u8; 4], Vec<u8>)> = vec![(b"PNAM", names), (b"OIDF", fan), (b"OIDL", ids), (b"OOFF", off)];
    if !large.is_empty() {
        chunks.push((b"LOFF", large));
    }
    let mut v = b"MIDX".to_vec();
    v.extend_from_slice(&[1, repo.algo.version_byte(), chunks.len() as u8, 0]);
    v.extend_from_slice(&(packs.len() as u32).to_be_bytes());
    put_chunks(&mut v, chunks);
    let sum = repo.algo.digest(&v);
    v.extend_from_slice(sum.as_bytes());
    fsx::Lock::acquire(&dir.join("multi-pack-index"))?.commit(&v)?;
    Ok(all.len())
}
