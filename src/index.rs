//! The index (staging area): versions 2, 3 and 4, with the TREE, REUC and
//! sparse-directory extensions.

use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::object::{self, TreeEntry, MODE_TREE};
use crate::odb::idx::be32;
use crate::odb::Odb;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Cached file metadata used to skip rehashing unchanged files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    pub ctime: (u32, u32),
    pub mtime: (u32, u32),
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
}

impl Stat {
    pub fn of(m: &std::fs::Metadata) -> Stat {
        use std::os::unix::fs::MetadataExt;
        Stat {
            ctime: (m.ctime() as u32, m.ctime_nsec() as u32),
            mtime: (m.mtime() as u32, m.mtime_nsec() as u32),
            dev: m.dev() as u32,
            ino: m.ino() as u32,
            uid: m.uid(),
            gid: m.gid(),
            size: m.len() as u32,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub path: Vec<u8>,
    pub stage: u8,
    pub mode: u32,
    pub oid: Oid,
    pub stat: Stat,
    pub assume_valid: bool,
    pub skip_worktree: bool,
    pub intent_to_add: bool,
}

impl Entry {
    pub fn new(path: &[u8], mode: u32, oid: Oid, stage: u8) -> Entry {
        Entry {
            path: path.to_vec(),
            stage,
            mode,
            oid,
            stat: Stat::default(),
            assume_valid: false,
            skip_worktree: false,
            intent_to_add: false,
        }
    }
}

/// A node of the cached-tree extension.
#[derive(Clone, Debug, Default)]
struct CacheTree {
    /// Entry count, or negative when invalid.
    count: i64,
    oid: Option<Oid>,
    kids: BTreeMap<Vec<u8>, CacheTree>,
}

#[derive(Clone, Debug)]
pub struct Index {
    /// Sorted by (path, stage).
    pub entries: Vec<Entry>,
    pub version: u32,
    pub algo: Algo,
    tree: Option<CacheTree>,
    /// Modification time of the file it was read from, for racy detection.
    pub mtime: (u32, u32),
    sparse: bool,
}

impl Index {
    pub fn new(algo: Algo) -> Index {
        Index { entries: vec![], version: 2, algo, tree: None, mtime: (0, 0), sparse: false }
    }

    /// Read from disk; a missing file is an empty index.
    pub fn load(path: &Path, algo: Algo) -> Result<Index> {
        let Some(d) = fsx::read_opt(path)? else { return Ok(Index::new(algo)) };
        if d.is_empty() {
            return Ok(Index::new(algo));
        }
        let mut ix = Index::parse(&d, algo)?;
        if let Ok(m) = std::fs::metadata(path) {
            ix.mtime = Stat::of(&m).mtime;
        }
        Ok(ix)
    }

    pub fn parse(d: &[u8], algo: Algo) -> Result<Index> {
        let hl = algo.len();
        if d.len() < 12 + hl || &d[..4] != b"DIRC" {
            bail!("index file corrupt: bad signature");
        }
        let version = be32(d, 4);
        if !(2..=4).contains(&version) {
            bail!("bad index version {}", version);
        }
        let end = d.len() - hl;
        if d[end..].iter().any(|&b| b != 0) && algo.digest(&d[..end]).as_bytes() != &d[end..] {
            bail!("index file corrupt: bad checksum");
        }
        let n = be32(d, 8) as usize;
        let mut ix = Index { version, ..Index::new(algo) };
        let mut p = 12;
        let mut prev: Vec<u8> = Vec::new();
        for _ in 0..n {
            let start = p;
            if p + 40 + hl + 2 > end {
                bail!("index file corrupt: truncated entry");
            }
            let f = |k: usize| be32(d, start + 4 * k);
            let stat = Stat {
                ctime: (f(0), f(1)),
                mtime: (f(2), f(3)),
                dev: f(4),
                ino: f(5),
                uid: f(7),
                gid: f(8),
                size: f(9),
            };
            let mode = f(6);
            p += 40;
            let oid = Oid::from_bytes(&d[p..p + hl]);
            p += hl;
            let flags = (d[p] as u16) << 8 | d[p + 1] as u16;
            p += 2;
            let mut ext = 0u16;
            if flags & 0x4000 != 0 {
                if version < 3 || p + 2 > end {
                    bail!("index file corrupt: extended flags in version {}", version);
                }
                ext = (d[p] as u16) << 8 | d[p + 1] as u16;
                p += 2;
            }
            if version == 4 {
                let mut strip = 0usize;
                let mut first = true;
                loop {
                    let Some(&b) = d.get(p) else { bail!("index file corrupt: path varint") };
                    p += 1;
                    if !first {
                        strip += 1;
                    }
                    first = false;
                    if strip >> 40 != 0 {
                        bail!("index file corrupt: path varint");
                    }
                    strip = strip << 7 | (b & 127) as usize;
                    if b & 128 == 0 {
                        break;
                    }
                }
                let Some(z) = d[p.min(end)..end].iter().position(|&c| c == 0) else { bail!("index file corrupt: path") };
                if strip > prev.len() {
                    bail!("index file corrupt: malformed name field");
                }
                prev.truncate(prev.len() - strip);
                prev.extend_from_slice(&d[p..p + z]);
                p += z + 1;
            } else {
                let Some(z) = d[p..end].iter().position(|&c| c == 0) else { bail!("index file corrupt: path") };
                prev = d[p..p + z].to_vec();
                p = start + ((p + z - start) + 8) / 8 * 8;
                if p > end {
                    bail!("index file corrupt: padding");
                }
            }
            if prev.is_empty() {
                bail!("index file corrupt: empty path");
            }
            ix.entries.push(Entry {
                path: prev.clone(),
                stage: (flags >> 12 & 3) as u8,
                mode,
                oid,
                stat,
                assume_valid: flags & 0x8000 != 0,
                skip_worktree: ext & 0x4000 != 0,
                intent_to_add: ext & 0x2000 != 0,
            });
        }
        if ix.entries.windows(2).any(|w| (&w[0].path, w[0].stage) >= (&w[1].path, w[1].stage)) {
            bail!("index file corrupt: unordered entries");
        }
        while p + 8 <= end {
            let sig = &d[p..p + 4];
            let len = be32(d, p + 4) as usize;
            p += 8;
            if len > end - p {
                bail!("index file corrupt: extension overruns file");
            }
            let body = &d[p..p + len];
            match sig {
                b"TREE" => {
                    let mut q = 0;
                    ix.tree = parse_cache_tree(body, &mut q, hl, 0);
                }
                b"sdir" => ix.sparse = true,
                // Split and other mandatory extensions change the meaning of the file.
                s if s[0].is_ascii_lowercase() => {
                    bail!("index uses {} extension, which we do not understand", String::from_utf8_lossy(s))
                }
                _ => {}
            }
            p += len;
        }
        Ok(ix)
    }

    /// Serialize. Entries whose file could have changed within the same clock tick
    /// are smudged by the caller through `mtime` comparison on read.
    pub fn serialize(&self) -> Vec<u8> {
        let hl = self.algo.len();
        let ext = self.entries.iter().any(|e| e.skip_worktree || e.intent_to_add);
        let version = match self.version {
            4 => 4,
            _ if ext => 3,
            _ => 2,
        };
        let mut v = b"DIRC".to_vec();
        v.extend_from_slice(&(version as u32).to_be_bytes());
        v.extend_from_slice(&(self.entries.len() as u32).to_be_bytes());
        let mut prev: &[u8] = b"";
        for e in &self.entries {
            let start = v.len();
            let s = &e.stat;
            for x in [s.ctime.0, s.ctime.1, s.mtime.0, s.mtime.1, s.dev, s.ino, e.mode, s.uid, s.gid, s.size] {
                v.extend_from_slice(&x.to_be_bytes());
            }
            v.extend_from_slice(e.oid.as_bytes());
            let x = (e.skip_worktree as u16) << 14 | (e.intent_to_add as u16) << 13;
            let mut flags = (e.assume_valid as u16) << 15 | (e.stage as u16) << 12 | e.path.len().min(0xfff) as u16;
            if x != 0 {
                flags |= 0x4000;
            }
            v.extend_from_slice(&flags.to_be_bytes());
            if x != 0 {
                v.extend_from_slice(&x.to_be_bytes());
            }
            if version == 4 {
                let common = prev.iter().zip(&e.path).take_while(|(a, b)| a == b).count();
                let mut strip = prev.len() - common;
                let mut tmp = vec![(strip & 127) as u8];
                while strip >> 7 != 0 {
                    strip = (strip >> 7) - 1;
                    tmp.push(128 | (strip & 127) as u8);
                }
                tmp.reverse();
                v.extend_from_slice(&tmp);
                v.extend_from_slice(&e.path[common..]);
                v.push(0);
                prev = &e.path;
            } else {
                v.extend_from_slice(&e.path);
                let len = v.len() - start;
                v.resize(start + (len + 8) / 8 * 8, 0);
            }
        }
        if let Some(t) = &self.tree {
            let mut b = Vec::new();
            put_cache_tree(t, b"", hl, &mut b);
            v.extend_from_slice(b"TREE");
            v.extend_from_slice(&(b.len() as u32).to_be_bytes());
            v.extend_from_slice(&b);
        }
        if self.sparse {
            v.extend_from_slice(b"sdir\0\0\0\0");
        }
        let sum = self.algo.digest(&v);
        v.extend_from_slice(sum.as_bytes());
        v
    }

    /// Write under a lock.
    pub fn save(&self, path: &Path) -> Result<()> {
        self.save_locked(fsx::Lock::acquire(path)?)
    }

    pub fn save_locked(&self, lock: fsx::Lock) -> Result<()> {
        // Zero the size of racy entries so the next reader rehashes them.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let mut me = self.clone();
        for e in &mut me.entries {
            if e.stat.mtime.0 as u64 >= now.as_secs() && e.stat.mtime.0 != 0 && e.stat.mtime == me.mtime {
                e.stat.size = 0;
            }
        }
        lock.commit(&me.serialize())
    }

    fn pos(&self, path: &[u8], stage: u8) -> std::result::Result<usize, usize> {
        self.entries.binary_search_by(|e| e.path.as_slice().cmp(path).then(e.stage.cmp(&stage)))
    }
    pub fn get(&self, path: &[u8], stage: u8) -> Option<&Entry> {
        self.pos(path, stage).ok().map(|i| &self.entries[i])
    }
    pub fn get_mut(&mut self, path: &[u8], stage: u8) -> Option<&mut Entry> {
        self.pos(path, stage).ok().map(|i| &mut self.entries[i])
    }

    /// Range of entries whose path starts with `prefix`.
    pub fn under(&self, prefix: &[u8]) -> &[Entry] {
        let s = self.entries.partition_point(|e| e.path.as_slice() < prefix);
        let n = self.entries[s..].iter().take_while(|e| e.path.starts_with(prefix)).count();
        &self.entries[s..s + n]
    }

    /// Any stage present for this path?
    pub fn contains(&self, path: &[u8]) -> bool {
        self.under(path).first().is_some_and(|e| e.path == path)
    }

    /// Remove every stage of a path.
    pub fn remove(&mut self, path: &[u8]) -> bool {
        let s = self.entries.partition_point(|e| e.path.as_slice() < path);
        let n = self.entries[s..].iter().take_while(|e| e.path == path).count();
        self.entries.drain(s..s + n);
        if n > 0 {
            self.invalidate(path);
        }
        n > 0
    }

    /// Insert an entry, replacing the same stage. Stage 0 evicts higher stages and
    /// vice versa; entries that conflict as file against directory are dropped.
    pub fn add(&mut self, e: Entry) {
        if e.stage == 0 {
            self.drop_dir_file_conflicts(&e.path);
            let s = self.entries.partition_point(|x| x.path < e.path);
            let n = self.entries[s..].iter().take_while(|x| x.path == e.path).count();
            self.invalidate(&e.path);
            if n == 1 {
                self.entries[s] = e;
            } else {
                self.entries.splice(s..s + n, [e]);
            }
            return;
        }
        if let Ok(i) = self.pos(&e.path, 0) {
            self.entries.remove(i);
        }
        self.invalidate(&e.path);
        match self.pos(&e.path, e.stage) {
            Ok(i) => self.entries[i] = e,
            Err(i) => self.entries.insert(i, e),
        }
    }

    fn drop_dir_file_conflicts(&mut self, path: &[u8]) {
        let mut dir = path.to_vec();
        dir.push(b'/');
        let s = self.entries.partition_point(|e| e.path < dir);
        let n = self.entries[s..].iter().take_while(|e| e.path.starts_with(&dir) ).count();
        self.entries.drain(s..s + n);
        for (i, c) in path.iter().enumerate() {
            if *c == b'/' {
                if let Ok(k) = self.pos(&path[..i], 0) {
                    self.entries.remove(k);
                }
            }
        }
    }

    /// Mark cached trees along a path as stale.
    pub fn invalidate(&mut self, path: &[u8]) {
        let mut node = self.tree.as_mut();
        for comp in path.split(|&c| c == b'/') {
            let Some(t) = node else { return };
            t.count = -1;
            t.oid = None;
            node = t.kids.get_mut(comp);
        }
        // A file that takes the place of a directory leaves a stale subtree behind.
        if let Some(t) = node {
            *t = CacheTree { count: -1, ..Default::default() };
        }
    }

    /// Forget the cached tree entirely.
    pub fn drop_cache_tree(&mut self) {
        self.tree = None;
    }

    pub fn unmerged(&self) -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = self.entries.iter().filter(|e| e.stage > 0).map(|e| e.path.clone()).collect();
        v.dedup();
        v
    }

    /// Write tree objects for the stage 0 entries and refresh the cached tree.
    pub fn write_tree(&mut self, odb: &Odb) -> Result<Oid> {
        if let Some(e) = self.entries.iter().find(|e| e.stage > 0) {
            bail!("cannot write tree: {} is unmerged", String::from_utf8_lossy(&e.path));
        }
        let old = self.tree.take();
        let es: Vec<&Entry> = self.entries.iter().filter(|e| !e.intent_to_add).collect();
        let ita = es.len() != self.entries.len();
        let (oid, mut t) = build(&es, 0, old.as_ref(), odb)?;
        if ita {
            t = CacheTree { count: -1, ..Default::default() };
        }
        self.tree = Some(t);
        Ok(oid)
    }

    /// Replace the contents with a tree, keeping stat data of unchanged entries.
    pub fn read_tree(&mut self, odb: &Odb, tree: Option<&Oid>) -> Result<()> {
        let mut old: HashMap<Vec<u8>, Entry> = HashMap::new();
        for e in self.entries.drain(..) {
            if e.stage == 0 {
                old.insert(e.path.clone(), e);
            }
        }
        self.tree = None;
        if let Some(t) = tree {
            for (path, mode, oid) in flatten(odb, t)? {
                let e = match old.remove(&path) {
                    Some(mut o) => {
                        if o.oid != oid || o.mode != mode || o.intent_to_add {
                            o.stat = Stat::default();
                            o.intent_to_add = false;
                            o.oid = oid;
                            o.mode = mode;
                        }
                        o
                    }
                    None => Entry::new(&path, mode, oid, 0),
                };
                self.entries.push(e);
            }
            self.entries.sort_by(|a, b| a.path.cmp(&b.path));
        }
        Ok(())
    }
}

/// Every non-tree entry below a tree, sorted by path.
pub fn flatten(odb: &Odb, tree: &Oid) -> Result<Vec<(Vec<u8>, u32, Oid)>> {
    fn go(odb: &Odb, t: &Oid, pre: &mut Vec<u8>, out: &mut Vec<(Vec<u8>, u32, Oid)>, depth: usize) -> Result<()> {
        if depth > 512 {
            bail!("tree nesting too deep");
        }
        for e in odb.tree(t)? {
            let n = pre.len();
            pre.extend_from_slice(&e.name);
            if e.is_tree() {
                pre.push(b'/');
                go(odb, &e.oid, pre, out, depth + 1)?;
            } else {
                out.push((pre.clone(), object::canon_mode(e.mode), e.oid));
            }
            pre.truncate(n);
        }
        Ok(())
    }
    let mut out = Vec::new();
    go(odb, tree, &mut Vec::new(), &mut out, 0)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn build(es: &[&Entry], plen: usize, old: Option<&CacheTree>, odb: &Odb) -> Result<(Oid, CacheTree)> {
    if let Some(t) = old {
        if let (Some(o), true) = (t.oid, t.count == es.len() as i64) {
            if odb.has(&o) {
                return Ok((o, t.clone()));
            }
        }
    }
    let mut node = CacheTree { count: es.len() as i64, ..Default::default() };
    let mut out = Vec::new();
    let mut i = 0;
    while i < es.len() {
        let rest = &es[i].path[plen..];
        match rest.iter().position(|&c| c == b'/') {
            None => {
                out.push(TreeEntry { mode: es[i].mode, name: rest.to_vec(), oid: es[i].oid });
                i += 1;
            }
            Some(k) => {
                let name = &rest[..k];
                let full = &es[i].path[..plen + k + 1];
                let n = es[i..].iter().take_while(|e| e.path.starts_with(full)).count();
                // A collapsed sparse directory is stored as a tree entry itself.
                if n == 1 && es[i].mode == MODE_TREE && es[i].path.len() == full.len() {
                    out.push(TreeEntry { mode: MODE_TREE, name: name.to_vec(), oid: es[i].oid });
                } else {
                    let (oid, kid) = build(&es[i..i + n], plen + k + 1, old.and_then(|t| t.kids.get(name)), odb)?;
                    node.kids.insert(name.to_vec(), kid);
                    out.push(TreeEntry { mode: MODE_TREE, name: name.to_vec(), oid });
                }
                i += n;
            }
        }
    }
    let oid = odb.write_tree(out)?;
    node.oid = Some(oid);
    Ok((oid, node))
}

fn parse_cache_tree(d: &[u8], p: &mut usize, hl: usize, depth: usize) -> Option<CacheTree> {
    if depth > 512 {
        return None;
    }
    // Each node: name NUL, "count subtrees\n", optional oid. The root name is empty.
    let line = |p: &mut usize, end: u8| -> Option<Vec<u8>> {
        let n = d.get(*p..)?.iter().position(|&c| c == end)?;
        let s = d[*p..*p + n].to_vec();
        *p += n + 1;
        Some(s)
    };
    if depth == 0 && !line(p, 0)?.is_empty() {
        return None;
    }
    let count: i64 = String::from_utf8(line(p, b' ')?).ok()?.parse().ok()?;
    let subs: usize = String::from_utf8(line(p, b'\n')?).ok()?.parse().ok()?;
    let mut t = CacheTree { count, ..Default::default() };
    if count >= 0 {
        t.oid = Some(Oid::from_bytes(d.get(*p..*p + hl)?));
        *p += hl;
    }
    for _ in 0..subs {
        let name = line(p, 0)?;
        let kid = parse_cache_tree(d, p, hl, depth + 1)?;
        t.kids.insert(name, kid);
    }
    Some(t)
}

fn put_cache_tree(t: &CacheTree, name: &[u8], hl: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(name);
    out.push(0);
    out.extend_from_slice(format!("{} {}\n", if t.oid.is_some() { t.count } else { -1 }, t.kids.len()).as_bytes());
    if let Some(o) = t.oid {
        out.extend_from_slice(&o.as_bytes()[..hl]);
    }
    // Git orders subtrees by name length first, then bytes.
    let mut kids: Vec<_> = t.kids.iter().collect();
    kids.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then(a.0.cmp(b.0)));
    for (n, k) in kids {
        put_cache_tree(k, n, hl, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versions_round_trip_and_damage_is_an_error() {
        let mut ix = Index::new(Algo::Sha1);
        for i in 0..40 {
            let mut e = Entry::new(format!("d{}/f{:03}", i % 5, i).as_bytes(), 0o100644, Algo::Sha1.digest(&[i]), 0);
            e.skip_worktree = i % 7 == 0;
            ix.add(e);
        }
        for v in [2, 4] {
            ix.version = v;
            let d = ix.serialize();
            assert_eq!(Index::parse(&d, Algo::Sha1).unwrap().entries, ix.entries);
            let mut x = 5u32;
            for _ in 0..4000 {
                let mut m = d.clone();
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                let i = (x >> 8) as usize % (m.len() - 20);
                m[i] ^= 1 << (x >> 29);
                let end = m.len() - 20;
                m[end..].fill(0); // a zero checksum disables verification
                let _ = Index::parse(&m, Algo::Sha1);
            }
        }
    }
    #[test]
    fn file_directory_conflicts_are_resolved() {
        let z = Algo::Sha1.zero();
        let mut ix = Index::new(Algo::Sha1);
        ix.add(Entry::new(b"a/b", 0o100644, z, 0));
        ix.add(Entry::new(b"a", 0o100644, z, 0));
        assert_eq!(ix.entries.len(), 1);
        ix.add(Entry::new(b"a/c/d", 0o100644, z, 0));
        assert_eq!(ix.entries[0].path, b"a/c/d");
    }
}
