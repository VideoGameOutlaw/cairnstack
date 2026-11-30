//! Reading packfiles.

use super::idx::{be32, Idx};
use super::{delta, Obj};
use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::object::Kind;
use crate::zlib;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// What an entry header says its data is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EntryKind {
    Whole(Kind),
    /// Delta against the entry at this absolute offset.
    Ofs(u64),
    Ref(Oid),
}

/// Parse the entry header at `off`; returns kind, inflated size, data offset.
pub fn entry_header(d: &[u8], off: usize, algo: Algo) -> Result<(EntryKind, usize, usize)> {
    let mut p = off;
    let Some(&b) = d.get(p) else { bail!("pack offset out of range") };
    p += 1;
    let ty = b >> 4 & 7;
    let mut size = (b & 15) as usize;
    let mut shift = 4;
    let mut c = b;
    while c & 128 != 0 {
        let Some(&x) = d.get(p) else { bail!("truncated pack entry") };
        c = x;
        p += 1;
        if shift > 57 {
            bail!("pack entry size overflow");
        }
        size |= ((c & 127) as usize) << shift;
        shift += 7;
    }
    if size > super::MAX_OBJECT {
        bail!("pack entry too large");
    }
    let kind = match ty {
        1..=4 => EntryKind::Whole(Kind::from_code(ty).unwrap_or(Kind::Blob)),
        6 => {
            let mut v: u64 = 0;
            let mut n = 0;
            loop {
                let Some(&x) = d.get(p) else { bail!("truncated delta offset") };
                p += 1;
                if n > 0 {
                    v += 1;
                }
                if v >> 56 != 0 {
                    bail!("delta offset overflow");
                }
                v = v << 7 | (x & 127) as u64;
                n += 1;
                if x & 128 == 0 {
                    break;
                }
            }
            if v == 0 || v > off as u64 {
                bail!("delta base offset is out of bound");
            }
            EntryKind::Ofs(off as u64 - v)
        }
        7 => {
            let n = algo.len();
            if p + n > d.len() {
                bail!("truncated delta base id");
            }
            p += n;
            EntryKind::Ref(Oid::from_bytes(&d[p - n..p]))
        }
        _ => bail!("unknown pack entry type {}", ty),
    };
    Ok((kind, size, p))
}

/// Validate header and length; returns the object count.
pub fn check_header(d: &[u8], algo: Algo) -> Result<u32> {
    if d.len() < 12 + algo.len() || &d[..4] != b"PACK" {
        bail!("not a packfile");
    }
    let v = be32(d, 4);
    if v != 2 && v != 3 {
        bail!("unsupported pack version {}", v);
    }
    Ok(be32(d, 8))
}

pub struct Pack {
    pub path: PathBuf,
    pub idx: Idx,
    pub algo: Algo,
    data: RefCell<Option<Rc<Vec<u8>>>>,
    /// Delta-base cache keyed by offset.
    bases: RefCell<HashMap<u64, Obj>>,
    bytes: Cell<usize>,
}

impl Pack {
    /// Open by the path of the `.idx` file.
    pub fn open(idx: &Path, algo: Algo) -> Result<Pack> {
        Ok(Pack {
            path: idx.with_extension("pack"),
            idx: Idx::parse(fsx::read(idx)?, algo)?,
            algo,
            data: RefCell::new(None),
            bases: RefCell::new(HashMap::new()),
            bytes: Cell::new(0),
        })
    }

    /// The pack bytes, loaded on first use.
    pub fn data(&self) -> Result<Rc<Vec<u8>>> {
        if let Some(d) = self.data.borrow().as_ref() {
            return Ok(d.clone());
        }
        let d = Rc::new(fsx::read(&self.path)?);
        let n = check_header(&d, self.algo)?;
        if n as usize != self.idx.len() {
            bail!("packfile {} claims {} objects, index has {}", self.path.display(), n, self.idx.len());
        }
        if &d[d.len() - self.algo.len()..] != self.idx.pack_checksum() {
            bail!("packfile {} does not match index", self.path.display());
        }
        *self.data.borrow_mut() = Some(d.clone());
        Ok(d)
    }

    /// Read the object at `off`. `ext` resolves ref-delta bases outside the pack.
    pub fn read_at(&self, off: u64, ext: &dyn Fn(&Oid) -> Option<Obj>) -> Result<Obj> {
        let d = self.data()?;
        let end = d.len() - self.algo.len();
        let mut chain: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut at = off;
        let mut base = loop {
            if let Some(o) = self.bases.borrow().get(&at) {
                break o.clone();
            }
            if at >= end as u64 {
                bail!("pack offset out of range");
            }
            if chain.len() > 10_000 {
                bail!("delta chain too long");
            }
            let (kind, size, p) = entry_header(&d[..end], at as usize, self.algo)?;
            let (body, _) = zlib::inflate_zlib(&d[p..end], size)?;
            if body.len() != size {
                bail!("pack entry size mismatch at offset {}", at);
            }
            match kind {
                EntryKind::Whole(k) => {
                    let o = Obj { kind: k, data: Rc::new(body) };
                    if !chain.is_empty() {
                        self.keep(at, &o);
                    }
                    break o;
                }
                EntryKind::Ofs(b) => {
                    chain.push((at, body));
                    at = b;
                }
                EntryKind::Ref(id) => {
                    chain.push((at, body));
                    match self.idx.find(&id) {
                        // A cycle of ref deltas would never reach a base.
                        Some(b) if chain.iter().any(|c| c.0 == b) => bail!("delta cycle in pack"),
                        Some(b) => at = b,
                        None => match ext(&id) {
                            Some(o) => break o,
                            None => bail!("missing delta base {}", id),
                        },
                    }
                }
            }
        };
        while let Some((o, dl)) = chain.pop() {
            let data = delta::apply(&base.data, &dl)?;
            base = Obj { kind: base.kind, data: Rc::new(data) };
            if !chain.is_empty() {
                self.keep(o, &base);
            }
        }
        Ok(base)
    }

    fn keep(&self, off: u64, o: &Obj) {
        if self.bytes.get() > 96 << 20 {
            self.bases.borrow_mut().clear();
            self.bytes.set(0);
        }
        self.bytes.set(self.bytes.get() + o.data.len());
        self.bases.borrow_mut().insert(off, o.clone());
    }
}
