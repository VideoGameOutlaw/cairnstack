//! Pack reachability bitmaps (EWAH compressed, git's version 1 format).

use super::idx::{be32, be64};
use super::pack::Pack;
use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::Oid;
use crate::object::Kind;
use crate::repo::Repo;
use crate::walk::History;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

/// Uncompressed bit set.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Bits(pub Vec<u64>);

impl Bits {
    pub fn set(&mut self, i: usize) {
        if i / 64 >= self.0.len() {
            self.0.resize(i / 64 + 1, 0);
        }
        self.0[i / 64] |= 1 << (i % 64);
    }
    pub fn get(&self, i: usize) -> bool {
        self.0.get(i / 64).is_some_and(|w| w >> (i % 64) & 1 == 1)
    }
    pub fn or(&mut self, o: &Bits) {
        if self.0.len() < o.0.len() {
            self.0.resize(o.0.len(), 0);
        }
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            *a |= b;
        }
    }
    fn xor(&mut self, o: &Bits) {
        if self.0.len() < o.0.len() {
            self.0.resize(o.0.len(), 0);
        }
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            *a ^= b;
        }
    }
    pub fn and_not(&mut self, o: &Bits) {
        for (a, b) in self.0.iter_mut().zip(&o.0) {
            *a &= !b;
        }
    }
    pub fn ones(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(i, &w)| (0..64).filter(move |b| w >> b & 1 == 1).map(move |b| i * 64 + b))
    }
}

/// Serialize as EWAH: bit size, word count, words, position of the last marker.
fn put_ewah(v: &mut Vec<u8>, b: &Bits, nbits: usize) {
    let mut words: Vec<u64> = b.0.clone();
    words.resize(nbits.div_ceil(64), 0);
    let mut out: Vec<u64> = Vec::new();
    let mut i = 0;
    let mut last;
    loop {
        let bit = i < words.len() && words[i] == u64::MAX;
        let fill = if bit { u64::MAX } else { 0 };
        let mut run = 0u64;
        while i < words.len() && words[i] == fill && run < 0xffff_ffff {
            run += 1;
            i += 1;
        }
        let s = i;
        while i < words.len() && words[i] != 0 && words[i] != u64::MAX && (i - s) < 0x7fff_ffff {
            i += 1;
        }
        last = out.len();
        out.push(bit as u64 | run << 1 | ((i - s) as u64) << 33);
        out.extend_from_slice(&words[s..i]);
        if i >= words.len() {
            break;
        }
    }
    v.extend_from_slice(&(nbits as u32).to_be_bytes());
    v.extend_from_slice(&(out.len() as u32).to_be_bytes());
    for w in out {
        v.extend_from_slice(&w.to_be_bytes());
    }
    v.extend_from_slice(&(last as u32).to_be_bytes());
}

fn get_ewah(d: &[u8], p: &mut usize, max_bits: usize) -> Result<Bits> {
    if *p + 8 > d.len() {
        bail!("bitmap: truncated");
    }
    let n = be32(d, *p + 4) as usize;
    *p += 8;
    if n > (d.len() - *p) / 8 || *p + n * 8 + 4 > d.len() {
        bail!("bitmap: truncated words");
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let m = be64(d, *p + i * 8);
        i += 1;
        let (run, lit) = (m >> 1 & 0xffff_ffff, (m >> 33) as usize);
        if out.len() as u64 + run > max_bits as u64 / 64 + 2 || i + lit > n {
            bail!("bitmap: bad run length");
        }
        out.extend(std::iter::repeat_n(if m & 1 == 1 { u64::MAX } else { 0 }, run as usize));
        for k in 0..lit {
            out.push(be64(d, *p + (i + k) * 8));
        }
        i += lit;
    }
    *p += n * 8 + 4;
    Ok(Bits(out))
}

/// Object positions by pack offset.
struct PackOrder {
    /// Index position at each pack position.
    by_pack: Vec<usize>,
    /// Pack position of each index position.
    of_idx: Vec<usize>,
}

fn order(p: &Pack) -> PackOrder {
    let mut by_pack: Vec<usize> = (0..p.idx.len()).collect();
    by_pack.sort_by_key(|&i| p.idx.offset(i));
    let mut of_idx = vec![0; by_pack.len()];
    for (k, &i) in by_pack.iter().enumerate() {
        of_idx[i] = k;
    }
    PackOrder { by_pack, of_idx }
}

/// Write a `.bitmap` beside a pack that is closed under reachability.
pub fn write(repo: &Repo, pack: &Rc<Pack>) -> Result<usize> {
    let ord = order(pack);
    let n = pack.idx.len();
    let mut types: [Bits; 4] = Default::default();
    for i in 0..n {
        let (k, _) = repo.odb.header(&pack.idx.id(i))?;
        types[k.code() as usize - 1].set(ord.of_idx[i]);
    }
    let h = History::new(repo);
    let mut tips = Vec::new();
    for (_, o) in repo.refs.list("refs/")? {
        if let Ok(c) = crate::rev::peel(repo, &o, Some(Kind::Commit)) {
            if pack.idx.position(&c).is_some() {
                tips.push(c);
            }
        }
    }
    let mut w = crate::walk::RevWalk::new(repo);
    for t in &tips {
        w.push(*t);
    }
    // Tips plus a sample of older commits; oldest first so bitmaps build on each other.
    let walk = w.run()?;
    let mut sel: Vec<Oid> = walk.iter().enumerate().filter(|(i, o)| i % 100 == 99 || tips.contains(o)).map(|x| *x.1).collect();
    sel.reverse();
    let mut v = b"BITM\0\x01\0\x01".to_vec();
    v.extend_from_slice(&(sel.len() as u32).to_be_bytes());
    v.extend_from_slice(pack.idx.pack_checksum());
    for t in [&types[0], &types[1], &types[2], &types[3]] {
        put_ewah(&mut v, t, n);
    }
    let mut done: HashMap<Oid, Bits> = HashMap::new();
    for c in &sel {
        let b = reach(repo, &h, pack, &ord, &[*c], &done)?;
        let Some(pos) = pack.idx.position(c) else { bail!("bitmap: commit not in pack") };
        v.extend_from_slice(&(pos as u32).to_be_bytes());
        v.extend_from_slice(&[0, 0]);
        put_ewah(&mut v, &b, n);
        done.insert(*c, b);
    }
    let sum = repo.algo.digest(&v);
    v.extend_from_slice(sum.as_bytes());
    let path = pack.path.with_extension("bitmap");
    let tmp = path.with_extension(format!("tmp{}", fsx::unique()));
    fsx::write_new(&tmp, &v)?;
    fsx::rename(&tmp, &path)?;
    Ok(sel.len())
}

/// Bits reachable from tips, stopping at commits with known bitmaps. Fails when
/// something reachable is outside the pack.
fn reach(repo: &Repo, h: &History, pack: &Pack, ord: &PackOrder, tips: &[Oid], done: &HashMap<Oid, Bits>) -> Result<Bits> {
    let mut b = Bits::default();
    let mut st: Vec<Oid> = tips.to_vec();
    let pos = |o: &Oid| pack.idx.position(o).map(|i| ord.of_idx[i]).ok_or_else(|| crate::err!("object {} is outside the bitmapped pack", o));
    let mut commits = Vec::new();
    while let Some(c) = st.pop() {
        if let Some(k) = done.get(&c) {
            b.or(k);
            continue;
        }
        let p = pos(&c)?;
        if b.get(p) {
            continue;
        }
        b.set(p);
        let i = h.info(&c)?;
        commits.push(i.tree);
        st.extend(i.parents.iter().copied());
    }
    let mut trees = commits;
    while let Some(t) = trees.pop() {
        let p = pos(&t)?;
        if b.get(p) {
            continue;
        }
        b.set(p);
        for e in repo.odb.tree(&t)? {
            if e.is_tree() {
                trees.push(e.oid);
            } else if e.mode != crate::object::MODE_GITLINK {
                b.set(pos(&e.oid)?);
            }
        }
    }
    Ok(b)
}

/// A loaded bitmap index.
pub struct BitmapIndex {
    pub pack: Rc<Pack>,
    ord: PackOrder,
    types: [Bits; 4],
    commits: HashMap<Oid, Bits>,
}

impl BitmapIndex {
    /// The first readable bitmap among the packs.
    pub fn open(repo: &Repo) -> Option<BitmapIndex> {
        repo.odb.packs().into_iter().find_map(|p| {
            let d = fsx::read_opt(&p.path.with_extension("bitmap")).ok().flatten()?;
            BitmapIndex::parse(&d, p).ok()
        })
    }

    pub fn parse(d: &[u8], pack: Rc<Pack>) -> Result<BitmapIndex> {
        let hl = pack.algo.len();
        if d.len() < 12 + 2 * hl || &d[..6] != b"BITM\0\x01" {
            bail!("bitmap: bad header");
        }
        if &d[12..12 + hl] != pack.idx.pack_checksum() {
            bail!("bitmap: belongs to another pack");
        }
        let body = &d[..d.len() - hl];
        let count = be32(d, 8) as usize;
        let mut p = 12 + hl;
        let n = pack.idx.len();
        let mut types: [Bits; 4] = Default::default();
        for t in types.iter_mut() {
            *t = get_ewah(body, &mut p, n)?;
        }
        let mut commits = HashMap::new();
        let mut recent: Vec<Bits> = Vec::new();
        for _ in 0..count {
            if p + 6 > body.len() {
                bail!("bitmap: truncated entry");
            }
            let (i, x) = (be32(body, p) as usize, body[p + 4] as usize);
            p += 6;
            let mut b = get_ewah(body, &mut p, n)?;
            if x > 0 {
                match recent.len().checked_sub(x) {
                    Some(k) => b.xor(&recent[k].clone()),
                    None => bail!("bitmap: bad xor offset"),
                }
            }
            if i >= n {
                bail!("bitmap: bad object position");
            }
            commits.insert(pack.idx.id(i), b.clone());
            recent.push(b);
        }
        Ok(BitmapIndex { ord: order(&pack), pack, types, commits })
    }

    /// Objects reachable from `wants` but not `haves`; None when some reachable
    /// object is not covered.
    pub fn objects(&self, repo: &Repo, wants: &[Oid], haves: &[Oid]) -> Option<Vec<(Oid, Kind)>> {
        let h = History::new(repo);
        let mut b = reach(repo, &h, &self.pack, &self.ord, wants, &self.commits).ok()?;
        if !haves.is_empty() {
            b.and_not(&reach(repo, &h, &self.pack, &self.ord, haves, &self.commits).ok()?);
        }
        let kind = |i: usize| (0..4).find(|&k| self.types[k].get(i)).and_then(|k| Kind::from_code(k as u8 + 1));
        b.ones().map(|i| Some((self.pack.idx.id(*self.ord.by_pack.get(i)?), kind(i)?))).collect()
    }

    /// Commits that carry a bitmap.
    pub fn commits(&self) -> HashSet<Oid> {
        self.commits.keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ewah_round_trip() {
        for n in [1usize, 63, 64, 65, 1000, 5000] {
            for m in [1usize, 2, 3, 64, 700] {
                let mut b = Bits::default();
                (0..n).filter(|i| i % m == 0 || (200..900).contains(i)).for_each(|i| b.set(i));
                let mut v = Vec::new();
                put_ewah(&mut v, &b, n);
                let mut p = 0;
                let r = get_ewah(&v, &mut p, n).unwrap();
                assert_eq!(p, v.len());
                assert_eq!(r.ones().collect::<Vec<_>>(), b.ones().collect::<Vec<_>>());
            }
        }
    }
}
