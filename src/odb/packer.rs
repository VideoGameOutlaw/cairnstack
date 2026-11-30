//! Writing packs: delta search over a sliding window, chain limits, thin packs.

use super::idx::IdxEntry;
use super::Odb;
use crate::error::Result;
use crate::hash::crc::crc32;
use crate::hash::Oid;
use crate::object::Kind;
use crate::zlib;
use std::collections::HashMap;
use std::rc::Rc;

const BLOCK: usize = 16;
const MAX_BUCKET: usize = 64;
const BASE: u32 = 0x0100_0193;

/// Rolling hash over `BLOCK` bytes.
fn hash_block(d: &[u8]) -> u32 {
    d[..BLOCK].iter().fold(0u32, |h, &c| h.wrapping_mul(BASE).wrapping_add(c as u32 + 1))
}

const fn pow_out() -> u32 {
    let mut p = 1u32;
    let mut i = 0;
    while i < BLOCK - 1 {
        p = p.wrapping_mul(BASE);
        i += 1;
    }
    p
}
const OUT: u32 = pow_out();

/// Hash index of a delta base.
pub struct DeltaIndex {
    data: Rc<Vec<u8>>,
    head: Vec<u32>,
    next: Vec<u32>,
    shift: u32,
}

impl DeltaIndex {
    pub fn new(data: Rc<Vec<u8>>) -> DeltaIndex {
        let blocks = data.len() / BLOCK;
        let bits = (usize::BITS - (blocks / 2).leading_zeros()).clamp(4, 20);
        let shift = 32 - bits;
        let mut ix = DeltaIndex { head: vec![u32::MAX; 1 << bits], next: vec![u32::MAX; blocks], shift, data };
        let mut count = vec![0u8; 1 << bits];
        let mut prev_hash = 0;
        // Insert backwards so chains list early offsets first.
        for b in (0..blocks).rev() {
            let h = hash_block(&ix.data[b * BLOCK..]);
            let k = (h.wrapping_mul(0x9E37_79B1) >> shift) as usize;
            // Runs of identical blocks keep only the earliest.
            if h == prev_hash && ix.head[k] == b as u32 + 1 {
                ix.next[b] = ix.next[b + 1];
                ix.head[k] = b as u32;
                continue;
            }
            prev_hash = h;
            if count[k] as usize >= MAX_BUCKET {
                continue;
            }
            count[k] += 1;
            ix.next[b] = ix.head[k];
            ix.head[k] = b as u32;
        }
        ix
    }

    /// Delta turning the base into `t`, or None when it would exceed `max` bytes.
    pub fn delta(&self, t: &[u8], max: usize) -> Option<Vec<u8>> {
        let src = &self.data[..];
        let mut out = Vec::with_capacity(max.min(t.len() / 4 + 32));
        put_size(&mut out, src.len());
        put_size(&mut out, t.len());
        let mut lit = 0usize;
        let mut i = 0usize;
        let mut h = if t.len() >= BLOCK { hash_block(t) } else { 0 };
        let flush = |out: &mut Vec<u8>, t: &[u8], from: usize, to: usize| {
            for c in t[from..to].chunks(127) {
                out.push(c.len() as u8);
                out.extend_from_slice(c);
            }
        };
        while i + BLOCK <= t.len() {
            let mut best = (0usize, 0usize);
            let mut b = self.head[(h.wrapping_mul(0x9E37_79B1) >> self.shift) as usize];
            while b != u32::MAX {
                let s = b as usize * BLOCK;
                let lim = (src.len() - s).min(t.len() - i);
                if lim > best.0 && src[s..s + BLOCK] == t[i..i + BLOCK] {
                    let mut n = BLOCK;
                    while n < lim && src[s + n] == t[i + n] {
                        n += 1;
                    }
                    if n > best.0 {
                        best = (n, s);
                        if n >= 4096 {
                            break;
                        }
                    }
                }
                b = self.next[b as usize];
            }
            if best.0 == 0 {
                i += 1;
                if i + BLOCK <= t.len() {
                    h = h
                        .wrapping_sub((t[i - 1] as u32 + 1).wrapping_mul(OUT))
                        .wrapping_mul(BASE)
                        .wrapping_add(t[i + BLOCK - 1] as u32 + 1);
                }
                continue;
            }
            // Extend backwards into pending literals.
            let (mut n, mut s) = best;
            while i > lit && s > 0 && src[s - 1] == t[i - 1] {
                i -= 1;
                s -= 1;
                n += 1;
            }
            flush(&mut out, t, lit, i);
            let mut done = 0;
            while done < n {
                let k = (n - done).min(0x10000);
                put_copy(&mut out, s + done, k);
                done += k;
            }
            i += n;
            lit = i;
            if out.len() >= max {
                return None;
            }
            if i + BLOCK <= t.len() {
                h = hash_block(&t[i..]);
            }
        }
        flush(&mut out, t, lit, t.len());
        (out.len() < max).then_some(out)
    }
}

fn put_size(v: &mut Vec<u8>, mut n: usize) {
    while n >= 128 {
        v.push(n as u8 | 128);
        n >>= 7;
    }
    v.push(n as u8);
}

fn put_copy(v: &mut Vec<u8>, off: usize, len: usize) {
    let at = v.len();
    let mut op = 128u8;
    v.push(0);
    for i in 0..4 {
        let b = (off >> (8 * i)) as u8;
        if b != 0 {
            op |= 1 << i;
            v.push(b);
        }
    }
    let l = if len == 0x10000 { 0 } else { len };
    for i in 0..2 {
        let b = (l >> (8 * i)) as u8;
        if b != 0 {
            op |= 16 << i;
            v.push(b);
        }
    }
    v[at] = op;
}

/// An object to pack; `name` groups similar objects for delta search.
#[derive(Clone, Debug)]
pub struct Item {
    pub oid: Oid,
    pub kind: Kind,
    pub name: Vec<u8>,
}

#[derive(Clone)]
pub struct PackOpts {
    pub window: usize,
    pub depth: usize,
    /// Use offset deltas (the receiver must support them).
    pub ofs: bool,
    /// Objects the receiver has, usable as bases without being sent.
    pub bases: Vec<Item>,
    pub level: u32,
}

impl Default for PackOpts {
    fn default() -> Self {
        PackOpts { window: 10, depth: 50, ofs: true, bases: vec![], level: 6 }
    }
}

pub struct Built {
    pub data: Vec<u8>,
    pub sum: Oid,
    pub entries: Vec<IdxEntry>,
    pub deltas: usize,
}

/// Git's name hash: similar endings sort together.
fn name_hash(n: &[u8]) -> u32 {
    n.iter().filter(|c| !matches!(c, b' ' | 9..=13)).fold(0u32, |h, &c| (h >> 2).wrapping_add((c as u32) << 24))
}

struct Cand {
    item: usize,
    data: Rc<Vec<u8>>,
    index: Option<DeltaIndex>,
    depth: usize,
}

/// Choose deltas: item index to (base index, delta bytes).
fn find_deltas(odb: &Odb, all: &[Item], own: usize, o: &PackOpts) -> Result<HashMap<usize, (usize, Vec<u8>)>> {
    let mut order: Vec<(u8, u32, usize, usize)> = Vec::new();
    for (i, it) in all.iter().enumerate() {
        if matches!(it.kind, Kind::Tag) {
            continue;
        }
        let (_, size) = odb.header(&it.oid)?;
        if (50..=64 << 20).contains(&size) {
            order.push((it.kind.code(), name_hash(&it.name), size, i));
        }
    }
    // Same kind and similar names together, largest first; known bases lead.
    order.sort_by(|a, b| {
        (a.0, a.1).cmp(&(b.0, b.1)).then(b.2.cmp(&a.2)).then((b.3 >= own).cmp(&(a.3 >= own))).then(a.3.cmp(&b.3))
    });
    let mut out: HashMap<usize, (usize, Vec<u8>)> = HashMap::new();
    let mut win: std::collections::VecDeque<Cand> = Default::default();
    for (kind, _, size, i) in order {
        if win.front().is_some_and(|c| all[c.item].kind.code() != kind) {
            win.clear();
        }
        let data = odb.read(&all[i].oid)?.data;
        let mut best: Option<(usize, Vec<u8>, usize)> = None;
        if i < own {
            for c in win.iter_mut().rev() {
                if c.depth >= o.depth || c.data.len() / 32 > size || size / 32 > c.data.len() {
                    continue;
                }
                let (cap, ref_depth) = match &best {
                    Some(b) => (b.1.len(), b.2),
                    None => (size / 2 - 20, 1),
                };
                let max = cap * (o.depth - c.depth) / (o.depth + 1 - ref_depth).max(1);
                if max == 0 || size.saturating_sub(c.data.len()) >= max {
                    continue;
                }
                let data_rc = c.data.clone();
                let ix = c.index.get_or_insert_with(|| DeltaIndex::new(data_rc));
                if let Some(d) = ix.delta(&data, max.min(cap)) {
                    best = Some((c.item, d, c.depth + 1));
                }
            }
        }
        let depth = best.as_ref().map_or(0, |b| b.2);
        if let Some((b, d, _)) = best {
            out.insert(i, (b, d));
        }
        win.push_back(Cand { item: i, data, index: None, depth });
        if win.len() > o.window {
            win.pop_front();
        }
    }
    Ok(out)
}

fn put_header(v: &mut Vec<u8>, ty: u8, mut size: usize) {
    let mut b = ty << 4 | (size & 15) as u8;
    size >>= 4;
    while size > 0 {
        v.push(b | 128);
        b = (size & 127) as u8;
        size >>= 7;
    }
    v.push(b);
}

/// Append one undeltified entry.
pub fn append_whole(v: &mut Vec<u8>, kind: Kind, data: &[u8]) {
    put_header(v, kind.code(), data.len());
    v.extend_from_slice(&zlib::compress(data, 6));
}

/// Build a pack in memory.
pub fn build(odb: &Odb, items: Vec<Item>, o: &PackOpts) -> Result<Built> {
    let own = items.len();
    let mut all = items;
    all.extend(o.bases.iter().cloned());
    let mut deltas = if o.window > 0 && o.depth > 0 { find_deltas(odb, &all, own, o)? } else { HashMap::new() };
    let mut v = b"PACK\0\0\0\x02".to_vec();
    v.extend_from_slice(&(own as u32).to_be_bytes());
    let mut at: Vec<Option<u64>> = vec![None; own];
    let mut entries = Vec::with_capacity(own);
    let n_deltas = deltas.len();
    for start in 0..own {
        // Bases go first so offset deltas always point backwards.
        let mut chain = vec![start];
        while let Some((b, _)) = chain.last().and_then(|l| deltas.get(l)) {
            if *b >= own || at[*b].is_some() {
                break;
            }
            chain.push(*b);
        }
        for i in chain.into_iter().rev() {
            if at[i].is_some() {
                continue;
            }
            let off = v.len() as u64;
            match deltas.remove(&i) {
                Some((b, d)) => {
                    match at.get(b).copied().flatten().filter(|_| o.ofs) {
                        Some(bo) => {
                            put_header(&mut v, 6, d.len());
                            let mut x = off - bo;
                            let mut tmp = vec![(x & 127) as u8];
                            while x >> 7 != 0 {
                                x = (x >> 7) - 1;
                                tmp.push(128 | (x & 127) as u8);
                            }
                            tmp.reverse();
                            v.extend_from_slice(&tmp);
                        }
                        None => {
                            put_header(&mut v, 7, d.len());
                            v.extend_from_slice(all[b].oid.as_bytes());
                        }
                    }
                    v.extend_from_slice(&zlib::compress(&d, o.level));
                }
                None => {
                    let ob = odb.read(&all[i].oid)?;
                    put_header(&mut v, ob.kind.code(), ob.data.len());
                    v.extend_from_slice(&zlib::compress(&ob.data, o.level));
                }
            }
            at[i] = Some(off);
            entries.push(IdxEntry { oid: all[i].oid, offset: off, crc: crc32(&v[off as usize..]) });
        }
    }
    let sum = odb.algo.digest(&v);
    v.extend_from_slice(sum.as_bytes());
    Ok(Built { data: v, sum, entries, deltas: n_deltas })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::odb::delta::apply;
    #[test]
    fn deltas_reproduce_their_target() {
        let mut x = 3u32;
        let mut r = || {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            x >> 8
        };
        for _ in 0..300 {
            let n = r() as usize % 5000;
            let a: Vec<u8> = (0..n).map(|_| (r() % 7) as u8 + b'a').collect();
            let mut b = a.clone();
            for _ in 0..r() % 6 {
                let p = r() as usize % (b.len() + 1);
                let e = (p + r() as usize % 60).min(b.len());
                b.splice(p..e, (0..r() % 90).map(|i| i as u8));
            }
            let ix = DeltaIndex::new(Rc::new(a.clone()));
            let d = ix.delta(&b, usize::MAX).unwrap();
            assert_eq!(apply(&a, &d).unwrap(), b);
            for k in 0..d.len().min(40) {
                let mut m = d.clone();
                m[k] ^= 1 << (r() % 8);
                let _ = apply(&a, &m);
                let _ = apply(&a, &d[..k]);
            }
        }
    }
}
