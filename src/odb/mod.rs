//! Object database: loose objects, packs, alternates.

pub mod bitmap;
pub mod commitgraph;
pub mod delta;
pub mod idx;
pub mod indexpack;
pub mod midx;
pub mod pack;
pub mod packer;

use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::object::{Commit, Kind, Tag, TreeEntry};
use crate::zlib;
use pack::Pack;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Upper bound on a single object, protecting against hostile size headers.
pub const MAX_OBJECT: usize = 1 << 31;

/// A fully resolved object.
#[derive(Clone, Debug)]
pub struct Obj {
    pub kind: Kind,
    pub data: Rc<Vec<u8>>,
}

/// Lookup table state; None inside means no usable multi-pack index.
type MidxState = Option<Rc<(midx::Midx, Vec<Rc<Pack>>)>>;

/// Called with ids that are missing locally, for partial clones.
pub type Promisor = Box<dyn Fn(&[Oid]) -> Result<()>>;

pub struct Odb {
    /// `objects` directories; the first is the one written to.
    pub dirs: Vec<PathBuf>,
    pub algo: Algo,
    packs: RefCell<Option<Vec<Rc<Pack>>>>,
    /// Multi-pack index with its packs resolved, when one is present and usable.
    midx: RefCell<Option<MidxState>>,
    cache: RefCell<HashMap<Oid, Obj>>,
    cache_bytes: Cell<usize>,
    pub promisor: RefCell<Option<Promisor>>,
    pub level: Cell<u32>,
}

impl Odb {
    pub fn open(objects: &Path, algo: Algo) -> Odb {
        let mut dirs = vec![objects.to_path_buf()];
        let mut i = 0;
        while i < dirs.len() && dirs.len() < 32 {
            if let Ok(Some(t)) = fsx::read_opt(&dirs[i].join("info/alternates")) {
                for l in String::from_utf8_lossy(&t).lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
                    let p = dirs[i].join(l);
                    if !dirs.contains(&p) {
                        dirs.push(p);
                    }
                }
            }
            i += 1;
        }
        Odb {
            dirs,
            algo,
            packs: RefCell::new(None),
            midx: RefCell::new(None),
            cache: RefCell::new(HashMap::new()),
            cache_bytes: Cell::new(0),
            promisor: RefCell::new(None),
            level: Cell::new(6),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dirs[0]
    }

    pub fn loose_path(&self, dir: &Path, oid: &Oid) -> PathBuf {
        let h = oid.hex();
        dir.join(&h[..2]).join(&h[2..])
    }

    /// All packs, scanning the directories on first use.
    pub fn packs(&self) -> Vec<Rc<Pack>> {
        if let Some(p) = self.packs.borrow().as_ref() {
            return p.clone();
        }
        let mut v = Vec::new();
        for d in &self.dirs {
            let Ok(rd) = std::fs::read_dir(d.join("pack")) else { continue };
            let mut names: Vec<PathBuf> =
                rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "idx")).collect();
            names.sort();
            for p in names {
                // A damaged index makes the pack invisible, as in git.
                if let Ok(k) = Pack::open(&p, self.algo) {
                    v.push(Rc::new(k));
                }
            }
        }
        *self.packs.borrow_mut() = Some(v.clone());
        v
    }

    /// Forget cached pack lists so new packs become visible.
    pub fn refresh(&self) {
        *self.packs.borrow_mut() = None;
        *self.midx.borrow_mut() = None;
    }

    pub fn clear_cache(&self) {
        self.cache.borrow_mut().clear();
        self.cache_bytes.set(0);
    }

    fn midx(&self) -> MidxState {
        if let Some(m) = self.midx.borrow().as_ref() {
            return m.clone();
        }
        let packs = self.packs();
        let m = midx::Midx::open(self.dir(), self.algo).ok().flatten().and_then(|m| {
            let found: Option<Vec<Rc<Pack>>> = m
                .packs
                .iter()
                .map(|n| packs.iter().find(|p| p.path.with_extension("idx").ends_with(n.replace(".pack", ".idx"))).cloned())
                .collect();
            found.map(|f| Rc::new((m, f)))
        });
        *self.midx.borrow_mut() = Some(m.clone());
        m
    }

    fn find_packed(&self, oid: &Oid) -> Option<(Rc<Pack>, u64)> {
        if let Some(m) = self.midx() {
            if let Some((p, off)) = m.0.find(oid) {
                return Some((m.1[p].clone(), off));
            }
        }
        self.packs().into_iter().find_map(|p| p.idx.find(oid).map(|o| (p, o)))
    }

    /// Whether the object exists locally (no promisor fetch).
    pub fn has(&self, oid: &Oid) -> bool {
        self.cache.borrow().contains_key(oid) || self.find_packed(oid).is_some() || self.has_loose(oid)
    }

    pub fn has_loose(&self, oid: &Oid) -> bool {
        self.dirs.iter().any(|d| self.loose_path(d, oid).is_file())
    }

    fn read_loose_raw(&self, oid: &Oid) -> Result<Option<Vec<u8>>> {
        for d in &self.dirs {
            if let Some(v) = fsx::read_opt(&self.loose_path(d, oid))? {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }

    /// Read an object if it exists locally.
    pub fn read_opt(&self, oid: &Oid) -> Result<Option<Obj>> {
        if let Some(o) = self.cache.borrow().get(oid) {
            return Ok(Some(o.clone()));
        }
        let mut bad = None;
        if let Some((p, off)) = self.find_packed(oid) {
            match p.read_at(off, &|b| self.read_opt(b).ok().flatten()) {
                Ok(o) => {
                    self.remember(oid, &o);
                    return Ok(Some(o));
                }
                // Fall back to a loose copy before giving up.
                Err(e) => bad = Some(e),
            }
        }
        if let Some(raw) = self.read_loose_raw(oid)? {
            let (kind, data) = decode_loose(&raw).map_err(|e| crate::err!("loose object {} is corrupt: {}", oid, e))?;
            let o = Obj { kind, data: Rc::new(data) };
            self.remember(oid, &o);
            return Ok(Some(o));
        }
        match bad {
            Some(e) => Err(e),
            None => Ok(None),
        }
    }

    fn remember(&self, oid: &Oid, o: &Obj) {
        if o.data.len() > 1 << 20 {
            return;
        }
        if self.cache_bytes.get() > 64 << 20 {
            self.clear_cache();
        }
        self.cache_bytes.set(self.cache_bytes.get() + o.data.len() + 100);
        self.cache.borrow_mut().insert(*oid, o.clone());
    }

    /// Read an object, fetching from the promisor remote when configured.
    pub fn read(&self, oid: &Oid) -> Result<Obj> {
        if let Some(o) = self.read_opt(oid)? {
            return Ok(o);
        }
        self.fetch_missing(&[*oid])?;
        match self.read_opt(oid)? {
            Some(o) => Ok(o),
            None => bail!("unable to read object {}", oid),
        }
    }

    /// Ask the promisor for the subset of `ids` that is missing, in one request.
    pub fn fetch_missing(&self, ids: &[Oid]) -> Result<()> {
        let p = self.promisor.borrow();
        let Some(f) = p.as_ref() else { return Ok(()) };
        let miss: Vec<Oid> = ids.iter().filter(|o| !self.has(o)).copied().collect();
        if !miss.is_empty() {
            f(&miss)?;
            self.refresh();
        }
        Ok(())
    }

    /// Type and size, decoding as little as possible.
    pub fn header(&self, oid: &Oid) -> Result<(Kind, usize)> {
        if let Some(o) = self.cache.borrow().get(oid) {
            return Ok((o.kind, o.data.len()));
        }
        if self.find_packed(oid).is_none() {
            if let Some(raw) = self.read_loose_raw(oid)? {
                let h = zlib::inflate_prefix(&raw, 64)?;
                let (k, n, _) = parse_loose_header(&h)?;
                return Ok((k, n));
            }
        }
        let o = self.read(oid)?;
        Ok((o.kind, o.data.len()))
    }

    pub fn read_kind(&self, oid: &Oid, kind: Kind) -> Result<Rc<Vec<u8>>> {
        let o = self.read(oid)?;
        if o.kind != kind {
            bail!("object {} is a {}, not a {}", oid, o.kind.name(), kind.name());
        }
        Ok(o.data)
    }
    pub fn blob(&self, oid: &Oid) -> Result<Rc<Vec<u8>>> {
        self.read_kind(oid, Kind::Blob)
    }
    pub fn commit(&self, oid: &Oid) -> Result<Commit> {
        Commit::parse(&self.read_kind(oid, Kind::Commit)?)
    }
    pub fn tag(&self, oid: &Oid) -> Result<Tag> {
        Tag::parse(&self.read_kind(oid, Kind::Tag)?)
    }
    pub fn tree(&self, oid: &Oid) -> Result<Vec<TreeEntry>> {
        if *oid == self.algo.empty_tree() {
            return Ok(vec![]);
        }
        crate::object::parse_tree(&self.read_kind(oid, Kind::Tree)?, self.algo)
    }

    /// Store an object as a loose file unless it already exists.
    pub fn write(&self, kind: Kind, data: &[u8]) -> Result<Oid> {
        let oid = self.algo.object_id(kind.name(), data)?;
        if self.has(&oid) {
            return Ok(oid);
        }
        let mut raw = format!("{} {}\0", kind.name(), data.len()).into_bytes();
        raw.extend_from_slice(data);
        let z = zlib::compress(&raw, self.level.get());
        let path = self.loose_path(self.dir(), &oid);
        let Some(sub) = path.parent() else { bail!("bad object path") };
        fsx::mkdir_all(sub)?;
        let tmp = sub.join(format!("tmp_obj_{}", fsx::unique()));
        fsx::write_new(&tmp, &z)?;
        fsx::set_mode(&tmp, 0o444)?;
        fsx::rename(&tmp, &path)?;
        Ok(oid)
    }

    pub fn write_tree(&self, entries: Vec<TreeEntry>) -> Result<Oid> {
        self.write(Kind::Tree, &crate::object::write_tree(entries))
    }

    /// Ids of all loose objects in the primary directory.
    pub fn loose_ids(&self) -> Vec<Oid> {
        let mut v = Vec::new();
        for i in 0..256 {
            let pre = format!("{:02x}", i);
            let Ok(rd) = std::fs::read_dir(self.dir().join(&pre)) else { continue };
            for e in rd.flatten() {
                if let Some(o) = Oid::parse(format!("{}{}", pre, e.file_name().to_string_lossy())) {
                    if o.algo() == self.algo {
                        v.push(o);
                    }
                }
            }
        }
        v.sort();
        v
    }

    /// Every object id known locally, sorted and deduplicated.
    pub fn all_ids(&self) -> Vec<Oid> {
        let mut v = self.loose_ids();
        for p in self.packs() {
            v.extend(p.idx.ids());
        }
        for d in self.dirs.iter().skip(1) {
            v.extend(Odb { dirs: vec![d.clone()], ..Odb::open(d, self.algo) }.loose_ids());
        }
        v.sort();
        v.dedup();
        v
    }

    /// Ids starting with a hex prefix.
    pub fn by_prefix(&self, hex: &str) -> Vec<Oid> {
        let mut v = Vec::new();
        if hex.len() < 2 {
            return v;
        }
        for d in &self.dirs {
            let Ok(rd) = std::fs::read_dir(d.join(&hex[..2])) else { continue };
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&hex[2..]) {
                    v.extend(Oid::parse(format!("{}{}", &hex[..2], n)));
                }
            }
        }
        for p in self.packs() {
            v.extend(p.idx.by_prefix(hex));
        }
        v.sort();
        v.dedup();
        v
    }

    /// Shortest unique abbreviation of at least `min` digits.
    pub fn abbrev(&self, oid: &Oid, min: usize) -> String {
        let h = oid.hex();
        let mut n = min.clamp(4, h.len());
        while n < h.len() && self.by_prefix(&h[..n]).iter().any(|o| o != oid) {
            n += 1;
        }
        h[..n].to_string()
    }

    /// Default abbreviation length, scaled to the object count like git's `auto`.
    pub fn auto_abbrev(&self) -> usize {
        let mut count: u64 = self.packs().iter().map(|p| p.idx.len() as u64).sum();
        if let Ok(rd) = std::fs::read_dir(self.dir().join("17")) {
            count += rd.count() as u64 * 256;
        }
        let bits = 64 - count.leading_zeros() as usize;
        bits.div_ceil(2).max(7)
    }
}

/// Parse "<kind> <size>\0"; returns header length including the NUL.
pub fn parse_loose_header(h: &[u8]) -> Result<(Kind, usize, usize)> {
    let Some(z) = h.iter().position(|&c| c == 0) else { bail!("missing object header") };
    let Some(sp) = h[..z].iter().position(|&c| c == b' ') else { bail!("malformed object header") };
    let kind = Kind::parse(&h[..sp])?;
    let digits = &h[sp + 1..z];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) || (digits.len() > 1 && digits[0] == b'0') {
        bail!("malformed object size");
    }
    let n: usize = String::from_utf8_lossy(digits).parse().map_err(|_| crate::err!("object size overflow"))?;
    Ok((kind, n, z + 1))
}

/// Decode a loose object file.
pub fn decode_loose(raw: &[u8]) -> Result<(Kind, Vec<u8>)> {
    let head = zlib::inflate_prefix(raw, 64)?;
    let (kind, n, hl) = parse_loose_header(&head)?;
    if n > MAX_OBJECT {
        bail!("object too large");
    }
    let (mut d, used) = zlib::inflate_zlib(raw, n + hl)?;
    if used != raw.len() {
        bail!("garbage at end of loose object");
    }
    if d.len() != n + hl {
        bail!("object size mismatch");
    }
    d.drain(..hl);
    Ok((kind, d))
}
