//! Pack index v2 (and v1 reading).

use crate::bail;
use crate::error::Result;
use crate::hash::{Algo, Oid};

pub struct Idx {
    d: Vec<u8>,
    n: usize,
    hl: usize,
    v1: bool,
}

pub fn be32(d: &[u8], p: usize) -> u32 {
    d.get(p..p + 4).map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}
pub fn be64(d: &[u8], p: usize) -> u64 {
    (be32(d, p) as u64) << 32 | be32(d, p + 4) as u64
}

impl Idx {
    pub fn parse(d: Vec<u8>, algo: Algo) -> Result<Idx> {
        let hl = algo.len();
        let v1 = !d.starts_with(&[0xff, b't', b'O', b'c']);
        let head = if v1 { 0 } else { 8 };
        if d.len() < head + 1024 + 2 * hl {
            bail!("pack index is too small");
        }
        if !v1 && be32(&d, 4) != 2 {
            bail!("unsupported pack index version {}", be32(&d, 4));
        }
        let mut prev = 0;
        for i in 0..256 {
            let v = be32(&d, head + i * 4);
            if v < prev {
                bail!("non-monotonic pack index");
            }
            prev = v;
        }
        let n = prev as usize;
        let body = if v1 { n * (hl + 4) } else { n * (hl + 8) };
        let rest = d.len() - head - 1024 - 2 * hl;
        if rest < body || (!v1 && !(rest - body).is_multiple_of(8)) || (v1 && rest != body) {
            bail!("wrong pack index size");
        }
        Ok(Idx { d, n, hl, v1 })
    }
    pub fn len(&self) -> usize {
        self.n
    }
    pub fn is_empty(&self) -> bool {
        self.n == 0
    }
    fn fan(&self, i: usize) -> usize {
        be32(&self.d, if self.v1 { 0 } else { 8 } + i * 4) as usize
    }
    fn id_bytes(&self, i: usize) -> &[u8] {
        let p = if self.v1 { 1024 + i * (self.hl + 4) + 4 } else { 1032 + i * self.hl };
        &self.d[p..p + self.hl]
    }
    pub fn id(&self, i: usize) -> Oid {
        Oid::from_bytes(self.id_bytes(i))
    }
    pub fn ids(&self) -> impl Iterator<Item = Oid> + '_ {
        (0..self.n).map(|i| self.id(i))
    }
    pub fn crc(&self, i: usize) -> Option<u32> {
        (!self.v1).then(|| be32(&self.d, 1032 + self.n * self.hl + i * 4))
    }
    /// Pack offset of entry `i`; u64::MAX when the table is damaged.
    pub fn offset(&self, i: usize) -> u64 {
        if self.v1 {
            return be32(&self.d, 1024 + i * (self.hl + 4)) as u64;
        }
        let base = 1032 + self.n * (self.hl + 4);
        let o = be32(&self.d, base + i * 4);
        if o & 0x8000_0000 == 0 {
            return o as u64;
        }
        let p = base + self.n * 4 + (o & 0x7fff_ffff) as usize * 8;
        if p + 8 > self.d.len() - 2 * self.hl {
            return u64::MAX;
        }
        be64(&self.d, p)
    }
    fn lower_bound(&self, key: &[u8]) -> usize {
        let b = key.first().copied().unwrap_or(0) as usize;
        let (mut lo, mut hi) = (if b == 0 { 0 } else { self.fan(b - 1) }, self.fan(b).min(self.n));
        while lo < hi {
            let m = (lo + hi) / 2;
            if self.id_bytes(m) < key {
                lo = m + 1;
            } else {
                hi = m;
            }
        }
        lo
    }
    /// Position of an id in the sorted table.
    pub fn position(&self, oid: &Oid) -> Option<usize> {
        let i = self.lower_bound(oid.as_bytes());
        (i < self.n && self.id_bytes(i) == oid.as_bytes()).then_some(i)
    }
    pub fn find(&self, oid: &Oid) -> Option<u64> {
        self.position(oid).map(|i| self.offset(i))
    }
    pub fn by_prefix(&self, hex: &str) -> Vec<Oid> {
        let mut pad = hex.to_string();
        if pad.len() % 2 == 1 {
            pad.push('0');
        }
        let Some(key) = crate::hash::from_hex(pad.as_bytes()) else { return vec![] };
        let mut i = self.lower_bound(&key);
        let mut v = Vec::new();
        while i < self.n && self.id(i).hex().starts_with(hex) {
            v.push(self.id(i));
            i += 1;
        }
        v
    }
    pub fn pack_checksum(&self) -> &[u8] {
        &self.d[self.d.len() - 2 * self.hl..self.d.len() - self.hl]
    }
    /// Verify the trailing checksum.
    pub fn verify(&self, algo: Algo) -> bool {
        let at = self.d.len() - self.hl;
        algo.digest(&self.d[..at]).as_bytes() == &self.d[at..]
    }
}

/// One object for index writing.
#[derive(Clone, Copy, Debug)]
pub struct IdxEntry {
    pub oid: Oid,
    pub offset: u64,
    pub crc: u32,
}

/// Serialize a v2 index; sorts the entries.
pub fn write(entries: &mut [IdxEntry], pack_sum: &Oid, algo: Algo) -> Vec<u8> {
    entries.sort_by(|a, b| a.oid.cmp(&b.oid));
    let mut v = vec![0xff, b't', b'O', b'c', 0, 0, 0, 2];
    let mut k = 0;
    for b in 0..256usize {
        while k < entries.len() && entries[k].oid.as_bytes()[0] as usize <= b {
            k += 1;
        }
        v.extend_from_slice(&(k as u32).to_be_bytes());
    }
    for e in entries.iter() {
        v.extend_from_slice(e.oid.as_bytes());
    }
    for e in entries.iter() {
        v.extend_from_slice(&e.crc.to_be_bytes());
    }
    let mut big = Vec::new();
    for e in entries.iter() {
        if e.offset >= 0x8000_0000 {
            v.extend_from_slice(&(0x8000_0000u32 | big.len() as u32).to_be_bytes());
            big.push(e.offset);
        } else {
            v.extend_from_slice(&(e.offset as u32).to_be_bytes());
        }
    }
    for o in big {
        v.extend_from_slice(&o.to_be_bytes());
    }
    v.extend_from_slice(pack_sum.as_bytes());
    let sum = algo.digest(&v);
    v.extend_from_slice(sum.as_bytes());
    v
}
