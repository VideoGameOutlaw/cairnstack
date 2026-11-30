//! Reftable: a sorted, block-based binary ref and reflog store.
//!
//! A stack is an ordered list of immutable tables named in `tables.list`; newer
//! tables shadow older ones. A transaction writes one new table and replaces the
//! list under its lock. The stack is compacted when tables stop shrinking
//! geometrically.

use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::crc::crc32;
use crate::hash::{Algo, Oid};
use crate::object::Ident;
use crate::odb::idx::{be32, be64};
use crate::refs::{LogEntry, RefVal};
use crate::zlib;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Decoded ref record; None is a tombstone.
type RefMap = BTreeMap<String, Option<RefVal>>;
/// (name, update index) to entry; None is a tombstone.
type LogMap = BTreeMap<(String, std::cmp::Reverse<u64>), Option<LogEntry>>;
type RefChange = (String, Option<RefVal>);
type LogChange = (String, LogEntry);

pub struct Stack {
    dir: PathBuf,
    algo: Algo,
}

struct Table {
    refs: RefMap,
    logs: LogMap,
    max: u64,
}

fn put_varint(v: &mut Vec<u8>, mut x: u64) {
    let mut tmp = vec![(x & 127) as u8];
    while x >> 7 != 0 {
        x = (x >> 7) - 1;
        tmp.push(128 | (x & 127) as u8);
    }
    tmp.reverse();
    v.extend_from_slice(&tmp);
}

fn get_varint(d: &[u8], p: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    let mut first = true;
    loop {
        let Some(&b) = d.get(*p) else { bail!("reftable: truncated varint") };
        *p += 1;
        if !first {
            v += 1;
        }
        first = false;
        if v >> 56 != 0 {
            bail!("reftable: varint overflow");
        }
        v = v << 7 | (b & 127) as u64;
        if b & 128 == 0 {
            return Ok(v);
        }
    }
}

fn take<'a>(d: &'a [u8], p: &mut usize, n: usize) -> Result<&'a [u8]> {
    match d.get(*p..p.saturating_add(n)) {
        Some(s) => {
            *p += n;
            Ok(s)
        }
        None => bail!("reftable: truncated record"),
    }
}

fn be24(d: &[u8], p: usize) -> usize {
    d.get(p..p + 3).map_or(0, |s| (s[0] as usize) << 16 | (s[1] as usize) << 8 | s[2] as usize)
}

/// Decode a record key, updating the previous key. Returns the value type bits.
fn key(d: &[u8], p: &mut usize, prev: &mut Vec<u8>) -> Result<u8> {
    let pre = get_varint(d, p)? as usize;
    let sv = get_varint(d, p)?;
    let suf = take(d, p, (sv >> 3) as usize)?;
    if pre > prev.len() {
        bail!("reftable: bad prefix length");
    }
    prev.truncate(pre);
    prev.extend_from_slice(suf);
    Ok((sv & 7) as u8)
}

fn parse_table(d: &[u8], algo: Algo) -> Result<Table> {
    if d.len() < 24 || &d[..4] != b"REFT" {
        bail!("reftable: bad magic");
    }
    let (hsize, fsize) = match d[4] {
        1 => (24, 68),
        2 => (28, 72),
        v => bail!("reftable: unsupported version {}", v),
    };
    if d.len() < hsize + fsize || d[..hsize] != d[d.len() - fsize..d.len() - fsize + hsize] {
        bail!("reftable: damaged footer");
    }
    let foot = &d[d.len() - fsize..];
    if crc32(&foot[..fsize - 4]) != be32(foot, fsize - 4) {
        bail!("reftable: footer checksum mismatch");
    }
    if hsize == 28 && &d[24..28] != (if algo == Algo::Sha1 { b"sha1" } else { b"s256" }) {
        bail!("reftable: hash mismatch");
    }
    let hl = algo.len();
    let block = be24(d, 5);
    let (min, max) = (be64(d, 8), be64(d, 16));
    let end = d.len() - fsize;
    let mut t = Table { refs: RefMap::new(), logs: LogMap::new(), max };
    let log_pos = be64(foot, hsize + 24) as usize;
    let mut pos = 0;
    while pos < end {
        let off = if pos == 0 { hsize } else { 0 };
        if pos + off >= end {
            break;
        }
        let ty = d[pos + off];
        let len = be24(d, pos + off + 1);
        match ty {
            b'r' | b'i' | b'o' => {
                if len < off + 6 || pos + len > end {
                    bail!("reftable: bad block length");
                }
                if ty == b'r' {
                    let b = &d[pos..pos + len];
                    parse_refs(b, off + 4, hl, min, &mut t.refs)?;
                }
                pos += if block > 0 { len.max(block) } else { len };
                // Sections are block aligned except where the log starts.
                if log_pos > 0 && pos > log_pos && pos - block.max(1) < log_pos {
                    pos = log_pos;
                }
            }
            b'g' => {
                if len < off + 6 || len > 1 << 24 {
                    bail!("reftable: bad log block length");
                }
                let (body, used) = zlib::inflate_zlib(&d[pos + off + 4..end], len - 4 - off)?;
                if body.len() != len - 4 - off {
                    bail!("reftable: log block size mismatch");
                }
                parse_logs(&body, hl, &mut t.logs)?;
                pos += off + 4 + used;
            }
            0 => pos += 1,
            _ => bail!("reftable: unknown block type {}", ty),
        }
    }
    Ok(t)
}

fn record_end(b: &[u8]) -> Result<usize> {
    let n = (b[b.len() - 2] as usize) << 8 | b[b.len() - 1] as usize;
    match b.len().checked_sub(2 + 3 * n) {
        Some(e) => Ok(e),
        None => bail!("reftable: bad restart count"),
    }
}

fn parse_refs(b: &[u8], start: usize, hl: usize, min: u64, out: &mut RefMap) -> Result<()> {
    let end = record_end(b)?;
    let mut p = start;
    let mut k = Vec::new();
    while p < end {
        let ty = key(&b[..end], &mut p, &mut k)?;
        let _index = min + get_varint(b, &mut p)?;
        let name = String::from_utf8_lossy(&k).into_owned();
        let v = match ty {
            0 => None,
            1 => Some(RefVal::Id(Oid::from_bytes(take(b, &mut p, hl)?))),
            2 => {
                let o = Oid::from_bytes(take(b, &mut p, hl)?);
                take(b, &mut p, hl)?;
                Some(RefVal::Id(o))
            }
            3 => {
                let n = get_varint(b, &mut p)? as usize;
                Some(RefVal::Sym(String::from_utf8_lossy(take(b, &mut p, n)?).into_owned()))
            }
            _ => bail!("reftable: unknown value type {}", ty),
        };
        out.insert(name, v);
    }
    Ok(())
}

fn parse_logs(b: &[u8], hl: usize, out: &mut LogMap) -> Result<()> {
    if b.len() < 2 {
        bail!("reftable: short log block");
    }
    let end = record_end(b)?;
    let mut p = 0;
    let mut k = Vec::new();
    while p < end {
        let ty = key(&b[..end], &mut p, &mut k)?;
        if k.len() < 9 {
            bail!("reftable: short log key");
        }
        let cut = k.len() - 9;
        let name = String::from_utf8_lossy(&k[..cut]).into_owned();
        let idx = u64::MAX - be64(&k, cut + 1);
        let v = match ty {
            0 => None,
            1 => {
                let old = Oid::from_bytes(take(b, &mut p, hl)?);
                let new = Oid::from_bytes(take(b, &mut p, hl)?);
                let s = |p: &mut usize| -> Result<String> {
                    let n = get_varint(b, p)? as usize;
                    Ok(String::from_utf8_lossy(take(b, p, n)?).into_owned())
                };
                let (nm, mail) = (s(&mut p)?, s(&mut p)?);
                let time = get_varint(b, &mut p)?;
                let tz = take(b, &mut p, 2)?;
                let tz = i16::from_be_bytes([tz[0], tz[1]]);
                let n = get_varint(b, &mut p)? as usize;
                let msg = String::from_utf8_lossy(take(b, &mut p, n)?).trim_end().to_string();
                let who = format!("{} <{}> {} {}{:04}", nm, mail, time, if tz < 0 { '-' } else { '+' }, tz.abs());
                Some(LogEntry { old, new, who, msg })
            }
            _ => bail!("reftable: unknown log type {}", ty),
        };
        out.insert((name, std::cmp::Reverse(idx)), v);
    }
    Ok(())
}

/// Accumulates records with prefix compression and restart points.
struct BlockWriter {
    buf: Vec<u8>,
    restarts: Vec<usize>,
    last: Vec<u8>,
    n: usize,
    base: usize,
}

impl BlockWriter {
    fn new(prefix: Vec<u8>, ty: u8) -> BlockWriter {
        let base = prefix.len();
        let mut buf = prefix;
        buf.extend_from_slice(&[ty, 0, 0, 0]);
        BlockWriter { buf, restarts: vec![], last: vec![], n: 0, base }
    }
    /// Append unless the block would exceed `limit`.
    fn add(&mut self, key: &[u8], ty: u8, val: &[u8], limit: usize) -> bool {
        let restart = self.n.is_multiple_of(16);
        let pre = if restart { 0 } else { key.iter().zip(&self.last).take_while(|(a, b)| a == b).count() };
        let mut rec = Vec::new();
        put_varint(&mut rec, pre as u64);
        put_varint(&mut rec, ((key.len() - pre) as u64) << 3 | ty as u64);
        rec.extend_from_slice(&key[pre..]);
        rec.extend_from_slice(val);
        let tail = 3 * (self.restarts.len() + restart as usize) + 2;
        if self.n > 0 && self.buf.len() + rec.len() + tail > limit {
            return false;
        }
        if restart {
            self.restarts.push(self.buf.len());
        }
        self.buf.extend_from_slice(&rec);
        self.last = key.to_vec();
        self.n += 1;
        true
    }
    fn finish(mut self) -> Vec<u8> {
        for r in &self.restarts {
            self.buf.extend_from_slice(&(*r as u32).to_be_bytes()[1..]);
        }
        self.buf.extend_from_slice(&(self.restarts.len() as u16).to_be_bytes());
        let len = (self.buf.len() as u32).to_be_bytes();
        self.buf[self.base + 1..self.base + 4].copy_from_slice(&len[1..]);
        self.buf
    }
}

fn write_table(refs: &RefMap, logs: &LogMap, min: u64, max: u64, algo: Algo) -> Vec<u8> {
    let long = refs.keys().map(|k| k.len()).max().unwrap_or(0);
    let block: usize = if long > 1000 { 65536 } else { 4096 };
    let mut head = b"REFT".to_vec();
    head.push(if algo == Algo::Sha1 { 1 } else { 2 });
    head.extend_from_slice(&(block as u32).to_be_bytes()[1..]);
    head.extend_from_slice(&min.to_be_bytes());
    head.extend_from_slice(&max.to_be_bytes());
    if algo == Algo::Sha256 {
        head.extend_from_slice(b"s256");
    }
    let mut out: Vec<u8> = Vec::new();
    let prefix = |out: &Vec<u8>| if out.is_empty() { head.clone() } else { vec![] };
    if !refs.is_empty() {
        let mut blocks: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut w = BlockWriter::new(head.clone(), b'r');
        for (n, v) in refs {
            let mut val = Vec::new();
            put_varint(&mut val, max - min);
            let ty = match v {
                None => 0,
                Some(RefVal::Id(o)) => {
                    val.extend_from_slice(o.as_bytes());
                    1
                }
                Some(RefVal::Sym(t)) => {
                    put_varint(&mut val, t.len() as u64);
                    val.extend_from_slice(t.as_bytes());
                    3
                }
            };
            if !w.add(n.as_bytes(), ty, &val, block) {
                let last = w.last.clone();
                blocks.push((last, w.finish()));
                w = BlockWriter::new(vec![], b'r');
                w.add(n.as_bytes(), ty, &val, block);
            }
        }
        blocks.push((w.last.clone(), w.finish()));
        let k = blocks.len();
        for (i, (_, b)) in blocks.into_iter().enumerate() {
            out.extend_from_slice(&b);
            if i + 1 < k || !logs.is_empty() {
                out.resize(out.len().div_ceil(block) * block, 0);
            }
        }
    }
    let mut log_pos = 0u64;
    if !logs.is_empty() {
        log_pos = out.len() as u64;
        let mut w = BlockWriter::new(prefix(&out), b'g');
        let flush = |w: BlockWriter, out: &mut Vec<u8>| {
            let base = w.base + 4;
            let b = w.finish();
            out.extend_from_slice(&b[..base]);
            out.extend_from_slice(&zlib::compress(&b[base..], 9));
        };
        for ((n, idx), v) in logs {
            let mut k = n.as_bytes().to_vec();
            k.push(0);
            k.extend_from_slice(&(u64::MAX - idx.0).to_be_bytes());
            let mut val = Vec::new();
            if let Some(e) = v {
                let id = Ident::parse(e.who.as_bytes());
                val.extend_from_slice(e.old.as_bytes());
                val.extend_from_slice(e.new.as_bytes());
                for s in [&id.name, &id.mail] {
                    put_varint(&mut val, s.len() as u64);
                    val.extend_from_slice(s.as_bytes());
                }
                put_varint(&mut val, id.time.max(0) as u64);
                let tz = (id.tz / 60 * 100 + id.tz % 60) as i16;
                val.extend_from_slice(&tz.to_be_bytes());
                let m = format!("{}\n", e.msg);
                put_varint(&mut val, m.len() as u64);
                val.extend_from_slice(m.as_bytes());
            }
            if !w.add(&k, v.is_some() as u8, &val, block * 2) {
                flush(w, &mut out);
                w = BlockWriter::new(vec![], b'g');
                w.add(&k, v.is_some() as u8, &val, block * 2);
            }
        }
        flush(w, &mut out);
    }
    if out.is_empty() {
        out.extend_from_slice(&head);
    }
    let mut foot = head.clone();
    for v in [0u64, 0, 0, log_pos, 0] {
        foot.extend_from_slice(&v.to_be_bytes());
    }
    let c = crc32(&foot);
    foot.extend_from_slice(&c.to_be_bytes());
    out.extend_from_slice(&foot);
    out
}

impl Stack {
    pub fn new(dir: PathBuf, algo: Algo) -> Stack {
        Stack { dir, algo }
    }

    fn names(&self) -> Result<Vec<String>> {
        let d = fsx::read_opt(&self.dir.join("tables.list"))?.unwrap_or_default();
        Ok(String::from_utf8_lossy(&d).lines().filter(|l| !l.is_empty()).map(str::to_string).collect())
    }

    fn tables(&self) -> Result<Vec<Table>> {
        // A concurrent compaction may remove a listed table; reread the list then.
        for attempt in 0..4 {
            let mut v = Vec::new();
            let mut gone = false;
            for n in self.names()? {
                match fsx::read_opt(&self.dir.join(&n))? {
                    Some(d) => v.push(parse_table(&d, self.algo)?),
                    None => gone = true,
                }
            }
            if !gone {
                return Ok(v);
            }
            if attempt == 3 {
                bail!("reftable: table listed but missing");
            }
        }
        Ok(vec![])
    }

    fn merged(&self) -> Result<Table> {
        let mut m = Table { refs: RefMap::new(), logs: LogMap::new(), max: 0 };
        for t in self.tables()? {
            m.refs.extend(t.refs);
            m.logs.extend(t.logs);
            m.max = m.max.max(t.max);
        }
        Ok(m)
    }

    pub fn read(&self, name: &str) -> Result<Option<RefVal>> {
        for t in self.tables()?.iter().rev() {
            if let Some(v) = t.refs.get(name) {
                return Ok(v.clone());
            }
        }
        Ok(None)
    }

    pub fn all(&self) -> Result<Vec<(String, RefVal)>> {
        Ok(self.merged()?.refs.into_iter().filter_map(|(n, v)| v.map(|v| (n, v))).collect())
    }

    /// Log entries oldest first.
    pub fn log(&self, name: &str) -> Result<Vec<LogEntry>> {
        let m = self.merged()?;
        let mut v: Vec<LogEntry> = m.logs.into_iter().filter(|(k, _)| k.0 == name).filter_map(|(_, e)| e).collect();
        v.reverse();
        Ok(v)
    }

    pub fn lock(&self) -> Result<fsx::Lock> {
        fsx::Lock::acquire(&self.dir.join("tables.list"))
    }

    pub fn apply(&self, refs: &[RefChange], logs: &[LogChange]) -> Result<()> {
        self.apply_locked(self.lock()?, refs, logs, &[])
    }

    /// Write one table and publish it. `dead` names refs whose logs are dropped.
    pub fn apply_locked(&self, lock: fsx::Lock, refs: &[RefChange], logs: &[LogChange], dead: &[String]) -> Result<()> {
        let cur = self.merged()?;
        let idx = cur.max + 1;
        let mut lm = LogMap::new();
        for d in dead {
            for (k, v) in cur.logs.range((d.clone(), std::cmp::Reverse(u64::MAX))..).take_while(|(k, _)| k.0 == *d) {
                if v.is_some() {
                    lm.insert(k.clone(), None);
                }
            }
        }
        for (n, e) in logs {
            lm.insert((n.clone(), std::cmp::Reverse(idx)), Some(e.clone()));
        }
        let rm: RefMap = refs.iter().cloned().collect();
        self.publish(lock, vec![(rm, lm, idx, idx)], false)
    }

    /// Replace one ref's log.
    pub fn rewrite_log(&self, name: &str, es: &[LogEntry]) -> Result<()> {
        let lock = self.lock()?;
        let mut m = self.merged()?;
        m.logs.retain(|k, _| k.0 != name);
        // Newest entry gets the current maximum; older ones count down from it.
        for (i, e) in es.iter().rev().enumerate() {
            m.logs.insert((name.into(), std::cmp::Reverse(m.max.saturating_sub(i as u64))), Some(e.clone()));
        }
        self.publish_all(lock, m)
    }

    pub fn compact(&self) -> Result<()> {
        let lock = self.lock()?;
        let m = self.merged()?;
        self.publish_all(lock, m)
    }

    fn publish_all(&self, lock: fsx::Lock, mut m: Table) -> Result<()> {
        m.refs.retain(|_, v| v.is_some());
        m.logs.retain(|_, v| v.is_some());
        let max = m.max.max(1);
        self.publish(lock, vec![(m.refs, m.logs, 1, max)], true)
    }

    fn publish(&self, lock: fsx::Lock, new: Vec<(RefMap, LogMap, u64, u64)>, replace: bool) -> Result<()> {
        let old = self.names()?;
        let mut names = if replace { vec![] } else { old.clone() };
        for (r, l, min, max) in &new {
            let h = crc32(fsx::unique().as_bytes());
            let name = format!("0x{:012x}-0x{:012x}-{:08x}.ref", min, max, h);
            fsx::write_new(&self.dir.join(&name), &write_table(r, l, *min, *max, self.algo))?;
            names.push(name);
        }
        let mut s = names.join("\n");
        s.push('\n');
        lock.commit(s.as_bytes())?;
        if replace {
            for n in old {
                fsx::remove_if(&self.dir.join(n))?;
            }
        } else if names.len() > 8 {
            self.compact()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn damaged_tables_are_errors() {
        let mut refs = RefMap::new();
        for i in 0..300 {
            refs.insert(format!("refs/heads/b{:04}", i), Some(RefVal::Id(Algo::Sha1.digest(&[i as u8]))));
        }
        let mut logs = LogMap::new();
        let z = Algo::Sha1.zero();
        let e = LogEntry { old: z, new: z, who: "A <a@b> 5 -0130".into(), msg: "m".into() };
        logs.insert(("HEAD".into(), std::cmp::Reverse(3)), Some(e.clone()));
        let d = write_table(&refs, &logs, 1, 3, Algo::Sha1);
        let t = parse_table(&d, Algo::Sha1).unwrap();
        assert_eq!(t.refs, refs);
        assert_eq!(t.logs.values().next().unwrap().as_ref(), Some(&e));
        let mut x = 9u32;
        for _ in 0..4000 {
            let mut m = d.clone();
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            let i = (x >> 8) as usize % m.len();
            m[i] ^= 1 << (x >> 29);
            let _ = parse_table(&m, Algo::Sha1);
        }
    }
}
