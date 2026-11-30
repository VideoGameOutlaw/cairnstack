//! Attributes from `.gitattributes`, `info/attributes` and `core.attributesFile`.

use super::ignore::Pattern;
use crate::error::Result;
use crate::fsx;
use crate::repo::Repo;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Set,
    Unset,
    Str(String),
    Unspecified,
}

#[derive(Clone, Debug)]
struct Rule {
    pat: Pattern,
    set: Vec<(String, Value)>,
}

pub struct Attrs<'a> {
    repo: &'a Repo,
    global: Vec<Rule>,
    info: Vec<Rule>,
    macros: RefCell<HashMap<String, Vec<(String, Value)>>>,
    per_dir: RefCell<HashMap<Vec<u8>, Rc<Vec<Rule>>>>,
    /// Read `.gitattributes` from this tree instead of the work tree.
    tree: Option<crate::hash::Oid>,
}

fn parse_states<'b>(it: impl Iterator<Item = &'b str>) -> Vec<(String, Value)> {
    it.map(|t| {
        if let Some(n) = t.strip_prefix('-') {
            (n.to_string(), Value::Unset)
        } else if let Some(n) = t.strip_prefix('!') {
            (n.to_string(), Value::Unspecified)
        } else if let Some((n, v)) = t.split_once('=') {
            (n.to_string(), Value::Str(v.to_string()))
        } else {
            (t.to_string(), Value::Set)
        }
    })
    .collect()
}

impl<'a> Attrs<'a> {
    pub fn new(repo: &'a Repo) -> Result<Attrs<'a>> {
        let mut a = Attrs {
            repo,
            global: vec![],
            info: vec![],
            macros: RefCell::new(HashMap::from([(
                "binary".to_string(),
                vec![
                    ("diff".into(), Value::Unset),
                    ("merge".into(), Value::Unset),
                    ("text".into(), Value::Unset),
                ],
            )])),
            per_dir: RefCell::default(),
            tree: None,
        };
        if let Some(p) = repo.config.get("core.attributesfile") {
            a.global = a.parse(&fsx::read_opt(std::path::Path::new(p))?.unwrap_or_default(), b"");
        }
        a.info = a.parse(&fsx::read_opt(&repo.common.join("info/attributes"))?.unwrap_or_default(), b"");
        Ok(a)
    }

    /// Attributes as recorded in a tree.
    pub fn from_tree(repo: &'a Repo, tree: crate::hash::Oid) -> Result<Attrs<'a>> {
        Ok(Attrs { tree: Some(tree), ..Attrs::new(repo)? })
    }

    fn parse(&self, d: &[u8], base: &[u8]) -> Vec<Rule> {
        let mut out = Vec::new();
        for l in String::from_utf8_lossy(d).lines() {
            let l = l.trim_start();
            if l.is_empty() || l.starts_with('#') {
                continue;
            }
            let (pat, rest) = match l.strip_prefix('"').and_then(|q| q.split_once('"')) {
                Some((p, r)) => (p.to_string(), r),
                None => {
                    let i = l.find([' ', '\t']).unwrap_or(l.len());
                    (l[..i].to_string(), &l[i..])
                }
            };
            let states = parse_states(rest.split([' ', '\t', '\r']).filter(|s| !s.is_empty()));
            if let Some(m) = pat.strip_prefix("[attr]") {
                if base.is_empty() {
                    self.macros.borrow_mut().insert(m.to_string(), states);
                }
                continue;
            }
            // Negative patterns are forbidden in attribute files.
            if pat.starts_with('!') {
                continue;
            }
            if let Some(p) = super::ignore::parse_line(pat.as_bytes(), base) {
                out.push(Rule { pat: p, set: states });
            }
        }
        out
    }

    fn dir_rules(&self, dir: &[u8]) -> Rc<Vec<Rule>> {
        if let Some(r) = self.per_dir.borrow().get(dir) {
            return r.clone();
        }
        let mut f = dir.to_vec();
        f.extend_from_slice(b".gitattributes");
        let d = match &self.tree {
            Some(t) => crate::rev::tree_path(self.repo, t, &f)
                .ok()
                .flatten()
                .and_then(|e| self.repo.odb.blob(&e.oid).ok())
                .map(|b| b.to_vec()),
            None => match self.repo.wt_path(&f).ok().and_then(|p| fsx::read_opt(&p).ok().flatten()) {
                Some(d) => Some(d),
                // Before a first checkout the file may exist only in the index.
                None if dir.is_empty() => self.index_copy(),
                None => None,
            },
        };
        let r = Rc::new(self.parse(&d.unwrap_or_default(), dir));
        self.per_dir.borrow_mut().insert(dir.to_vec(), r.clone());
        r
    }

    fn index_copy(&self) -> Option<Vec<u8>> {
        let p = self.repo.index_path();
        let raw = fsx::read_opt(&p).ok().flatten()?;
        // Parsing a large index is slow; most repositories have no such entry.
        if !raw.windows(14).any(|w| w == b".gitattributes") {
            return None;
        }
        let ix = crate::index::Index::parse(&raw, self.repo.algo).ok()?;
        Some(self.repo.odb.blob(&ix.get(b".gitattributes", 0)?.oid).ok()?.to_vec())
    }

    /// All attributes of a path.
    pub fn all(&self, path: &[u8]) -> HashMap<String, Value> {
        let mut m = HashMap::new();
        let mut apply = |rules: &[Rule]| {
            for r in rules {
                if r.pat.matches(path, false, false) {
                    for (n, v) in &r.set {
                        self.assign(&mut m, n, v, 0);
                    }
                }
            }
        };
        apply(&self.global);
        apply(&self.dir_rules(b""));
        for (i, &c) in path.iter().enumerate() {
            if c == b'/' {
                apply(&self.dir_rules(&path[..i + 1]));
            }
        }
        apply(&self.info);
        m.retain(|_, v| *v != Value::Unspecified);
        m
    }

    fn assign(&self, m: &mut HashMap<String, Value>, n: &str, v: &Value, depth: usize) {
        m.insert(n.to_string(), v.clone());
        if *v == Value::Set && depth < 8 {
            let mac = self.macros.borrow().get(n).cloned();
            for (k, mv) in mac.unwrap_or_default() {
                self.assign(m, &k, &mv, depth + 1);
            }
        }
    }

    pub fn get(&self, path: &[u8], name: &str) -> Value {
        self.all(path).remove(name).unwrap_or(Value::Unspecified)
    }
}

/// Line-ending conversion chosen for a path.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Eol {
    /// Normalize CRLF to LF on the way in; None asks the content (text=auto).
    pub text: Option<bool>,
    /// Write CRLF on the way out.
    pub crlf: bool,
}

impl Eol {
    pub const NONE: Eol = Eol { text: Some(false), crlf: false };

    pub fn of(attrs: &Attrs, path: &[u8]) -> Eol {
        let m = attrs.all(path);
        let cfg = &attrs.repo.config;
        let autocrlf = cfg.get("core.autocrlf").unwrap_or("false").to_lowercase();
        let eol_attr = match m.get("eol") {
            Some(Value::Str(s)) => Some(s.as_str()),
            _ => None,
        };
        let text = match m.get("text") {
            Some(Value::Set) => Some(Some(true)),
            Some(Value::Unset) => return Eol::NONE,
            Some(Value::Str(s)) if s == "auto" => Some(None),
            _ if eol_attr.is_some() => Some(Some(true)),
            _ => None,
        };
        let out_crlf = match eol_attr {
            Some("crlf") => true,
            Some("lf") => false,
            _ => match autocrlf.as_str() {
                "true" => true,
                "input" => false,
                _ => cfg.get("core.eol") == Some("crlf"),
            },
        };
        match text {
            Some(t) => Eol { text: t, crlf: out_crlf },
            None if autocrlf == "true" || autocrlf == "input" => Eol { text: None, crlf: autocrlf == "true" },
            None => Eol::NONE,
        }
    }

    /// Work tree to repository.
    pub fn clean(self, d: Vec<u8>, staged_has_crlf: bool) -> Vec<u8> {
        match self.text {
            Some(false) => return d,
            None if looks_binary(&d) || staged_has_crlf => return d,
            _ => {}
        }
        if !d.windows(2).any(|w| w == b"\r\n") {
            return d;
        }
        let mut v = Vec::with_capacity(d.len());
        for (i, &c) in d.iter().enumerate() {
            if c == b'\r' && d.get(i + 1) == Some(&b'\n') {
                continue;
            }
            v.push(c);
        }
        v
    }

    /// Repository to work tree.
    pub fn smudge(self, d: &[u8]) -> Vec<u8> {
        let skip = match self.text {
            Some(false) => true,
            Some(true) => false,
            None => looks_binary(d) || d.contains(&b'\r'),
        };
        if skip || !self.crlf {
            return d.to_vec();
        }
        let mut v = Vec::with_capacity(d.len() + d.len() / 30);
        for (i, &c) in d.iter().enumerate() {
            if c == b'\n' && (i == 0 || d[i - 1] != b'\r') {
                v.push(b'\r');
            }
            v.push(c);
        }
        v
    }
}

/// Git's content test used by text=auto.
fn looks_binary(d: &[u8]) -> bool {
    let (mut printable, mut non, mut i) = (0usize, 0usize, 0);
    while i < d.len() {
        match d[i] {
            0 => return true,
            b'\r' => {
                if d.get(i + 1) != Some(&b'\n') {
                    return true;
                }
                i += 1;
            }
            b'\n' => {}
            127 => non += 1,
            8 | 9 | 27 | 12 => printable += 1,
            c if c < 32 => non += 1,
            _ => printable += 1,
        }
        i += 1;
    }
    (printable >> 7) < non
}
