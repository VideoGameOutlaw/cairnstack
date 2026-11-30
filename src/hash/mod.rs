//! Hash functions and object identifiers.

pub mod crc;
pub mod sha1;
pub mod sha256;

use crate::error::Result;
use std::fmt;

/// Object hash algorithm of a repository.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Algo {
    Sha1,
    Sha256,
}

impl Algo {
    pub fn len(self) -> usize {
        match self {
            Algo::Sha1 => 20,
            Algo::Sha256 => 32,
        }
    }
    pub fn is_empty(self) -> bool {
        false
    }
    pub fn hex_len(self) -> usize {
        self.len() * 2
    }
    pub fn name(self) -> &'static str {
        match self {
            Algo::Sha1 => "sha1",
            Algo::Sha256 => "sha256",
        }
    }
    /// Hash function id used in index, MIDX and commit-graph headers.
    pub fn version_byte(self) -> u8 {
        match self {
            Algo::Sha1 => 1,
            Algo::Sha256 => 2,
        }
    }
    pub fn hasher(self) -> Hasher {
        match self {
            Algo::Sha1 => Hasher::Sha1(Box::default()),
            Algo::Sha256 => Hasher::Sha256(Box::default()),
        }
    }
    pub fn zero(self) -> Oid {
        Oid { n: self.len() as u8, b: [0; 32] }
    }
    /// Hash a whole buffer. Collision detection is not consulted.
    pub fn digest(self, data: &[u8]) -> Oid {
        let mut h = self.hasher();
        h.update(data);
        h.finish_unchecked()
    }
    /// Object id of `data` as an object of type `kind`.
    pub fn object_id(self, kind: &str, data: &[u8]) -> Result<Oid> {
        let mut h = self.hasher();
        h.update(format!("{} {}\0", kind, data.len()).as_bytes());
        h.update(data);
        h.finish()
    }
    pub fn empty_tree(self) -> Oid {
        self.digest(b"tree 0\0")
    }
    pub fn empty_blob(self) -> Oid {
        self.digest(b"blob 0\0")
    }
}

/// Streaming hasher over either algorithm.
pub enum Hasher {
    Sha1(Box<sha1::Sha1>),
    Sha256(Box<sha256::Sha256>),
}

impl Hasher {
    pub fn update(&mut self, d: &[u8]) {
        match self {
            Hasher::Sha1(h) => h.update(d),
            Hasher::Sha256(h) => h.update(d),
        }
    }
    /// Finish; fails when the SHA-1 collision detector fired.
    pub fn finish(self) -> Result<Oid> {
        match self {
            Hasher::Sha1(h) => {
                let (d, collision) = h.finish();
                if collision {
                    crate::bail!("SHA-1 appears to be part of a collision attack: {}", Oid::from_bytes(&d));
                }
                Ok(Oid::from_bytes(&d))
            }
            Hasher::Sha256(h) => Ok(Oid::from_bytes(&h.finish())),
        }
    }
    pub fn finish_unchecked(self) -> Oid {
        match self {
            Hasher::Sha1(h) => Oid::from_bytes(&h.finish().0),
            Hasher::Sha256(h) => Oid::from_bytes(&h.finish()),
        }
    }
}

/// A 20 or 32 byte object name.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Oid {
    b: [u8; 32],
    n: u8,
}

impl Oid {
    /// Build from a raw 20 or 32 byte slice (callers guarantee the length).
    pub fn from_bytes(s: &[u8]) -> Oid {
        let mut b = [0u8; 32];
        let n = s.len().min(32);
        b[..n].copy_from_slice(&s[..n]);
        Oid { n: n as u8, b }
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.b[..self.n as usize]
    }
    pub fn is_zero(&self) -> bool {
        self.b.iter().all(|&x| x == 0)
    }
    pub fn algo(&self) -> Algo {
        if self.n == 32 {
            Algo::Sha256
        } else {
            Algo::Sha1
        }
    }
    pub fn hex(&self) -> String {
        to_hex(self.as_bytes())
    }
    pub fn short(&self, n: usize) -> String {
        let mut h = self.hex();
        h.truncate(n);
        h
    }
    /// Parse a full-length hex id.
    pub fn parse(s: impl AsRef<[u8]>) -> Option<Oid> {
        let s = s.as_ref();
        if s.len() != 40 && s.len() != 64 {
            return None;
        }
        from_hex(s).map(|v| Oid::from_bytes(&v))
    }
    pub fn parse_or_err(s: impl AsRef<[u8]>) -> Result<Oid> {
        let s = s.as_ref();
        Oid::parse(s).ok_or_else(|| crate::err!("bad object id '{}'", String::from_utf8_lossy(s)))
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}
impl fmt::Debug for Oid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.hex())
    }
}

pub fn to_hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(D[(x >> 4) as usize] as char);
        s.push(D[(x & 15) as usize] as char);
    }
    s
}

pub fn from_hex(s: &[u8]) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let v = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    s.chunks(2).map(|p| Some(v(p[0])? << 4 | v(p[1])?)).collect()
}
