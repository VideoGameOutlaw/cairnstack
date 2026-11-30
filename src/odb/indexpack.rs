//! Receiving packs: verify every byte, resolve deltas, complete thin packs.

use super::idx::{self, IdxEntry};
use super::pack::{check_header, entry_header, EntryKind};
use super::{delta, Odb};
use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::crc::crc32;
use crate::hash::Oid;
use crate::object::Kind;
use crate::zlib;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

pub struct Indexed {
    pub data: Vec<u8>,
    pub sum: Oid,
    pub entries: Vec<IdxEntry>,
    pub kinds: HashMap<Oid, Kind>,
}

struct Raw {
    off: usize,
    crc: u32,
    /// Offset and length of the compressed body.
    body: usize,
    size: usize,
    kind: EntryKind,
}

/// Parse and verify a complete pack. With `thin`, missing bases are taken from
/// the object database and appended.
pub fn index(odb: &Odb, mut data: Vec<u8>, thin: bool) -> Result<Indexed> {
    let algo = odb.algo;
    let n = check_header(&data, algo)? as usize;
    let end = data.len() - algo.len();
    if algo.digest(&data[..end]).as_bytes() != &data[end..] {
        bail!("pack is corrupted (checksum mismatch)");
    }
    // Every entry takes at least 10 bytes or so; reject absurd counts early.
    if n > end {
        bail!("pack claims too many objects");
    }
    let mut raws: Vec<Raw> = Vec::with_capacity(n);
    let mut pos = 12;
    for _ in 0..n {
        let (kind, size, body) = entry_header(&data[..end], pos, algo)?;
        let (out, used) = zlib::inflate_zlib(&data[body..end], size)?;
        if out.len() != size {
            bail!("pack entry at offset {} has wrong size", pos);
        }
        let next = body + used;
        raws.push(Raw { off: pos, crc: crc32(&data[pos..next]), body, size, kind });
        pos = next;
    }
    if pos != end {
        bail!("pack has junk at the end");
    }
    let by_off: HashMap<u64, usize> = raws.iter().enumerate().map(|(i, r)| (r.off as u64, i)).collect();
    let mut kids_ofs: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut kids_ref: HashMap<Oid, Vec<usize>> = HashMap::new();
    for (i, r) in raws.iter().enumerate() {
        match r.kind {
            EntryKind::Ofs(b) => match by_off.get(&b) {
                Some(k) => kids_ofs.entry(*k).or_default().push(i),
                None => bail!("delta base offset is out of bound"),
            },
            EntryKind::Ref(o) => kids_ref.entry(o).or_default().push(i),
            EntryKind::Whole(_) => {}
        }
    }
    let mut ids: Vec<Option<(Oid, Kind)>> = vec![None; n];
    let inflate = |d: &[u8], r: &Raw| -> Result<Vec<u8>> { Ok(zlib::inflate_zlib(&d[r.body..], r.size)?.0) };
    // Depth-first resolution holding only the current path in memory.
    let mut resolve = |data: &[u8], root: Option<usize>, id: Oid, kind: Kind, body: Rc<Vec<u8>>| -> Result<()> {
        let mut stack = vec![(root, id, body)];
        while let Some((i, id, body)) = stack.pop() {
            let mut kids = i.and_then(|i| kids_ofs.remove(&i)).unwrap_or_default();
            kids.extend(kids_ref.remove(&id).unwrap_or_default());
            for k in kids {
                let t = delta::apply(&body, &inflate(data, &raws[k])?)?;
                let o = algo.object_id(kind.name(), &t)?;
                ids[k] = Some((o, kind));
                stack.push((Some(k), o, Rc::new(t)));
            }
        }
        Ok(())
    };
    for (i, r) in raws.iter().enumerate() {
        if let EntryKind::Whole(kind) = r.kind {
            let body = inflate(&data, r)?;
            let o = algo.object_id(kind.name(), &body)?;
            collide(odb, &o, kind, &body)?;
            resolve(&data, Some(i), o, kind, Rc::new(body))?;
        }
    }
    let mut appended = Vec::new();
    if thin {
        let want: std::collections::BTreeSet<Oid> = raws
            .iter()
            .filter_map(|r| match r.kind {
                EntryKind::Ref(o) => Some(o),
                _ => None,
            })
            .collect();
        for o in want {
            if let Some(b) = odb.read_opt(&o)? {
                resolve(&data, None, o, b.kind, b.data.clone())?;
                appended.push((o, b));
            }
        }
    }
    let mut kinds = HashMap::new();
    let mut entries = Vec::with_capacity(n);
    for (i, r) in raws.iter().enumerate() {
        let (o, k) = match (r.kind, ids[i]) {
            (EntryKind::Whole(kind), _) => (algo.object_id(kind.name(), &inflate(&data, r)?)?, kind),
            (_, Some(x)) => x,
            _ => bail!("pack has unresolved deltas"),
        };
        kinds.insert(o, k);
        entries.push(IdxEntry { oid: o, offset: r.off as u64, crc: r.crc });
    }
    let have: std::collections::HashSet<Oid> = entries.iter().map(|e| e.oid).collect();
    if have.len() != entries.len() {
        bail!("pack contains duplicate objects");
    }
    let mut sum = Oid::from_bytes(&data[end..]);
    let mut seen = have;
    appended.retain(|(o, _)| seen.insert(*o));
    if !appended.is_empty() {
        data.truncate(end);
        for (o, b) in appended {
            let off = data.len();
            super::packer::append_whole(&mut data, b.kind, &b.data);
            kinds.insert(o, b.kind);
            entries.push(IdxEntry { oid: o, offset: off as u64, crc: crc32(&data[off..]) });
        }
        data[8..12].copy_from_slice(&(entries.len() as u32).to_be_bytes());
        sum = algo.digest(&data);
        data.extend_from_slice(sum.as_bytes());
    }
    Ok(Indexed { data, sum, entries, kinds })
}

/// An incoming object with an id we already have must have the same bytes.
fn collide(odb: &Odb, o: &Oid, kind: Kind, body: &[u8]) -> Result<()> {
    if odb.has(o) {
        let mine = odb.read(o)?;
        if mine.kind != kind || mine.data.as_slice() != body {
            bail!("SHA1 COLLISION FOUND WITH {} !", o);
        }
    }
    Ok(())
}

/// Write pack then index under their final names; returns the pack path.
pub fn store(odb: &Odb, data: &[u8], sum: &Oid, entries: &mut [IdxEntry], suffix: Option<&str>) -> Result<PathBuf> {
    let dir = odb.dir().join("pack");
    fsx::mkdir_all(&dir)?;
    let pack = dir.join(format!("pack-{}.pack", sum));
    let ix = dir.join(format!("pack-{}.idx", sum));
    if !ix.exists() {
        let tag = fsx::unique();
        let (tp, ti) = (dir.join(format!("tmp_pack_{}", tag)), dir.join(format!("tmp_idx_{}", tag)));
        fsx::write_new(&tp, data)?;
        fsx::write_new(&ti, &idx::write(entries, sum, odb.algo))?;
        fsx::set_mode(&tp, 0o444)?;
        fsx::set_mode(&ti, 0o444)?;
        fsx::rename(&tp, &pack)?;
        fsx::rename(&ti, &ix)?;
    }
    if let Some(s) = suffix {
        let p = pack.with_extension(s);
        if !p.exists() {
            fsx::write_new(&p, b"")?;
        }
    }
    odb.refresh();
    Ok(pack)
}
