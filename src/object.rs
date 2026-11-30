//! Object model: blobs, trees, commits and tags.

use crate::bail;
use crate::error::Result;
use crate::hash::{Algo, Oid};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash, PartialOrd, Ord)]
pub enum Kind {
    Commit,
    Tree,
    Blob,
    Tag,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Commit => "commit",
            Kind::Tree => "tree",
            Kind::Blob => "blob",
            Kind::Tag => "tag",
        }
    }
    pub fn parse(s: &[u8]) -> Result<Kind> {
        Ok(match s {
            b"commit" => Kind::Commit,
            b"tree" => Kind::Tree,
            b"blob" => Kind::Blob,
            b"tag" => Kind::Tag,
            _ => bail!("invalid object type \"{}\"", String::from_utf8_lossy(s)),
        })
    }
    /// Pack entry type number.
    pub fn code(self) -> u8 {
        match self {
            Kind::Commit => 1,
            Kind::Tree => 2,
            Kind::Blob => 3,
            Kind::Tag => 4,
        }
    }
    pub fn from_code(c: u8) -> Option<Kind> {
        Some(match c {
            1 => Kind::Commit,
            2 => Kind::Tree,
            3 => Kind::Blob,
            4 => Kind::Tag,
            _ => return None,
        })
    }
}

pub const MODE_TREE: u32 = 0o40000;
pub const MODE_FILE: u32 = 0o100644;
pub const MODE_EXEC: u32 = 0o100755;
pub const MODE_LINK: u32 = 0o120000;
pub const MODE_GITLINK: u32 = 0o160000;

/// Normalize a tree entry mode the way git does when reading trees.
pub fn canon_mode(m: u32) -> u32 {
    match m & 0o170000 {
        0o100000 => {
            if m & 0o100 != 0 {
                MODE_EXEC
            } else {
                MODE_FILE
            }
        }
        0o120000 => MODE_LINK,
        0o040000 => MODE_TREE,
        _ => MODE_GITLINK,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub oid: Oid,
}

impl TreeEntry {
    pub fn is_tree(&self) -> bool {
        self.mode & 0o170000 == MODE_TREE
    }
}

/// Parse a tree object. Structure errors are reported; ordering is left to fsck.
pub fn parse_tree(d: &[u8], algo: Algo) -> Result<Vec<TreeEntry>> {
    let mut out = Vec::new();
    let mut i = 0;
    let n = algo.len();
    while i < d.len() {
        let mut mode = 0u32;
        let start = i;
        while i < d.len() && d[i] != b' ' {
            if !(b'0'..=b'7').contains(&d[i]) || i - start > 6 {
                bail!("malformed mode in tree entry");
            }
            mode = mode << 3 | (d[i] - b'0') as u32;
            i += 1;
        }
        if i == start || i >= d.len() {
            bail!("too-short tree object");
        }
        i += 1;
        let Some(z) = d[i..].iter().position(|&c| c == 0) else { bail!("too-short tree object") };
        if z == 0 {
            bail!("empty filename in tree entry");
        }
        let name = d[i..i + z].to_vec();
        i += z + 1;
        if i + n > d.len() {
            bail!("too-short tree file");
        }
        out.push(TreeEntry { mode, name, oid: Oid::from_bytes(&d[i..i + n]) });
        i += n;
    }
    Ok(out)
}

/// Git's tree ordering: directories compare as if their name ended in '/'.
pub fn tree_name_cmp(a: &[u8], a_dir: bool, b: &[u8], b_dir: bool) -> std::cmp::Ordering {
    let n = a.len().min(b.len());
    a[..n].cmp(&b[..n]).then_with(|| {
        let ch = |s: &[u8], dir: bool| s.get(n).copied().unwrap_or(if dir { b'/' } else { 0 });
        ch(a, a_dir).cmp(&ch(b, b_dir))
    })
}

/// Serialize entries in canonical order.
pub fn write_tree(mut entries: Vec<TreeEntry>) -> Vec<u8> {
    entries.sort_by(|a, b| tree_name_cmp(&a.name, a.is_tree(), &b.name, b.is_tree()));
    let mut v = Vec::new();
    for e in entries {
        v.extend_from_slice(format!("{:o} ", e.mode).as_bytes());
        v.extend_from_slice(&e.name);
        v.push(0);
        v.extend_from_slice(e.oid.as_bytes());
    }
    v
}

/// A commit; unknown headers are kept verbatim in `extra`.
#[derive(Clone, Debug)]
pub struct Commit {
    pub tree: Oid,
    pub parents: Vec<Oid>,
    /// Raw `Name <mail> secs tz` value.
    pub author: Vec<u8>,
    pub committer: Vec<u8>,
    /// Remaining header block, raw, each line including its newline.
    pub extra: Vec<u8>,
    pub message: Vec<u8>,
}

impl Commit {
    pub fn parse(d: &[u8]) -> Result<Commit> {
        let mut c = Commit {
            tree: Oid::from_bytes(&[]),
            parents: vec![],
            author: vec![],
            committer: vec![],
            extra: vec![],
            message: vec![],
        };
        let mut seen_tree = false;
        let mut pos = 0;
        while pos < d.len() {
            let end = d[pos..].iter().position(|&x| x == b'\n').map_or(d.len(), |k| pos + k);
            let line = &d[pos..end];
            let next = (end + 1).min(d.len());
            if line.is_empty() {
                c.message = d[next..].to_vec();
                break;
            }
            if let Some(v) = line.strip_prefix(b"tree ") {
                if !seen_tree {
                    c.tree = Oid::parse_or_err(v)?;
                    seen_tree = true;
                }
            } else if let Some(v) = line.strip_prefix(b"parent ") {
                c.parents.push(Oid::parse_or_err(v)?);
            } else if let Some(v) = line.strip_prefix(b"author ") {
                c.author = v.to_vec();
            } else if let Some(v) = line.strip_prefix(b"committer ") {
                c.committer = v.to_vec();
            } else {
                c.extra.extend_from_slice(&d[pos..next]);
            }
            pos = next;
        }
        if !seen_tree {
            bail!("bogus commit object: no tree header");
        }
        Ok(c)
    }
    pub fn serialize(&self) -> Vec<u8> {
        let mut v = format!("tree {}\n", self.tree).into_bytes();
        for p in &self.parents {
            v.extend_from_slice(format!("parent {}\n", p).as_bytes());
        }
        v.extend_from_slice(b"author ");
        v.extend_from_slice(&self.author);
        v.extend_from_slice(b"\ncommitter ");
        v.extend_from_slice(&self.committer);
        v.push(b'\n');
        v.extend_from_slice(&self.extra);
        v.push(b'\n');
        v.extend_from_slice(&self.message);
        v
    }
    pub fn commit_time(&self) -> i64 {
        Ident::parse(&self.committer).time
    }
    /// First line(s) of the message up to a blank line, joined by spaces.
    pub fn subject(&self) -> String {
        subject_of(&self.message)
    }
    /// Message body after the subject paragraph.
    pub fn body(&self) -> Vec<u8> {
        let m = String::from_utf8_lossy(&self.message);
        let m = m.trim_start_matches('\n');
        match m.find("\n\n") {
            Some(i) => m[i + 2..].trim_start_matches('\n').as_bytes().to_vec(),
            None => vec![],
        }
    }
}

pub fn subject_of(msg: &[u8]) -> String {
    let m = String::from_utf8_lossy(msg);
    m.trim_start_matches('\n').lines().take_while(|l| !l.trim().is_empty()).map(str::trim_end).collect::<Vec<_>>().join(" ")
}

/// A parsed identity line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Ident {
    pub name: String,
    pub mail: String,
    pub time: i64,
    /// Offset from UTC in minutes.
    pub tz: i32,
}

impl Ident {
    pub fn parse(raw: &[u8]) -> Ident {
        let s = String::from_utf8_lossy(raw);
        let mut id = Ident::default();
        let (Some(a), Some(b)) = (s.find('<'), s.rfind('>')) else { return id };
        if b < a {
            return id;
        }
        id.name = s[..a].trim().to_string();
        id.mail = s[a + 1..b].to_string();
        let mut it = s[b + 1..].split_whitespace();
        id.time = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        id.tz = it.next().map(parse_tz).unwrap_or(0);
        id
    }
    pub fn format(&self) -> String {
        format!("{} <{}> {} {}", self.name, self.mail, self.time, crate::date::format_tz(self.tz))
    }
}

pub fn parse_tz(s: &str) -> i32 {
    let v: i32 = s.parse().unwrap_or(0);
    let a = v.abs();
    let m = (a / 100) * 60 + a % 100;
    if v < 0 {
        -m
    } else {
        m
    }
}

/// An annotated tag.
#[derive(Clone, Debug)]
pub struct Tag {
    pub object: Oid,
    pub kind: Kind,
    pub name: Vec<u8>,
    pub tagger: Vec<u8>,
    pub message: Vec<u8>,
}

impl Tag {
    pub fn parse(d: &[u8]) -> Result<Tag> {
        let (head, message) = match d.windows(2).position(|w| w == b"\n\n") {
            Some(i) => (&d[..i + 1], d[i + 2..].to_vec()),
            None => (d, vec![]),
        };
        let mut t = Tag { object: Oid::from_bytes(&[]), kind: Kind::Commit, name: vec![], tagger: vec![], message };
        let (mut o, mut k) = (false, false);
        for line in head.split(|&c| c == b'\n') {
            if let Some(v) = line.strip_prefix(b"object ") {
                t.object = Oid::parse_or_err(v)?;
                o = true;
            } else if let Some(v) = line.strip_prefix(b"type ") {
                t.kind = Kind::parse(v)?;
                k = true;
            } else if let Some(v) = line.strip_prefix(b"tag ") {
                t.name = v.to_vec();
            } else if let Some(v) = line.strip_prefix(b"tagger ") {
                t.tagger = v.to_vec();
            }
        }
        if !o || !k {
            bail!("bogus tag object");
        }
        Ok(t)
    }
    pub fn serialize(&self) -> Vec<u8> {
        let mut v = format!("object {}\ntype {}\ntag ", self.object, self.kind.name()).into_bytes();
        v.extend_from_slice(&self.name);
        v.extend_from_slice(b"\ntagger ");
        v.extend_from_slice(&self.tagger);
        v.extend_from_slice(b"\n\n");
        v.extend_from_slice(&self.message);
        v
    }
}
