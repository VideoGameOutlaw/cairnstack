//! Ignore rules from `.gitignore`, `info/exclude` and `core.excludesFile`.

use super::wildmatch::{has_glob, wildmatch, CASEFOLD, PATHNAME};
use crate::error::Result;
use crate::fsx;
use crate::repo::Repo;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Clone, Debug)]
pub struct Pattern {
    pub pat: Vec<u8>,
    /// Directory the pattern came from, "" or ending in '/'.
    pub base: Vec<u8>,
    pub negated: bool,
    pub dir_only: bool,
    /// Contains a slash other than a trailing one: match against the whole path.
    pub anchored: bool,
}

/// Parse one pattern line.
pub fn parse_line(line: &[u8], base: &[u8]) -> Option<Pattern> {
    let mut l = line;
    if l.last() == Some(&b'\r') {
        l = &l[..l.len() - 1];
    }
    // Trailing unescaped spaces are ignored.
    let mut end = l.len();
    while end > 0 && l[end - 1] == b' ' {
        let bs = l[..end - 1].iter().rev().take_while(|&&c| c == b'\\').count();
        if bs % 2 == 1 {
            break;
        }
        end -= 1;
    }
    l = &l[..end];
    if l.is_empty() || l[0] == b'#' {
        return None;
    }
    let negated = l[0] == b'!';
    if negated {
        l = &l[1..];
    }
    let dir_only = l.last() == Some(&b'/');
    if dir_only {
        l = &l[..l.len() - 1];
    }
    let mut anchored = l.contains(&b'/');
    if l.first() == Some(&b'/') {
        l = &l[1..];
        anchored = true;
    }
    if l.is_empty() {
        return None;
    }
    Some(Pattern { pat: l.to_vec(), base: base.to_vec(), negated, dir_only, anchored })
}

pub fn parse_file(d: &[u8], base: &[u8]) -> Vec<Pattern> {
    let d = d.strip_prefix(&[0xef, 0xbb, 0xbf][..]).unwrap_or(d);
    d.split(|&c| c == b'\n').filter_map(|l| parse_line(l, base)).collect()
}

impl Pattern {
    pub fn matches(&self, path: &[u8], is_dir: bool, icase: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let Some(rel) = path.strip_prefix(self.base.as_slice()) else { return false };
        let fold = if icase { CASEFOLD } else { 0 };
        if !self.anchored {
            let name = rel.rsplit(|&c| c == b'/').next().unwrap_or(rel);
            if !has_glob(&self.pat) && !icase {
                return name == self.pat.as_slice();
            }
            return wildmatch(&self.pat, name, fold);
        }
        wildmatch(&self.pat, rel, PATHNAME | fold)
    }
}

/// Last matching pattern decides.
pub fn decide(pats: &[Pattern], path: &[u8], is_dir: bool, icase: bool) -> Option<bool> {
    pats.iter().rev().find(|p| p.matches(path, is_dir, icase)).map(|p| !p.negated)
}

/// Ignore state for a work tree, reading `.gitignore` files lazily.
pub struct Ignore<'a> {
    repo: &'a Repo,
    /// Lowest precedence first: excludesFile, then info/exclude.
    global: Vec<Pattern>,
    per_dir: RefCell<HashMap<Vec<u8>, Rc<Vec<Pattern>>>>,
    dir_cache: RefCell<HashMap<Vec<u8>, bool>>,
    icase: bool,
}

impl<'a> Ignore<'a> {
    pub fn new(repo: &'a Repo) -> Result<Ignore<'a>> {
        let mut global = Vec::new();
        let file = repo.config.get("core.excludesfile").map(|p| match p.strip_prefix("~/") {
                Some(r) => crate::config::home().join(r),
                None => p.into(),
            });
        if let Some(p) = file {
            global.extend(parse_file(&fsx::read_opt(&p)?.unwrap_or_default(), b""));
        }
        let ex = fsx::read_opt(&repo.common.join("info/exclude"))?.unwrap_or_default();
        global.extend(parse_file(&ex, b""));
        Ok(Ignore {
            repo,
            global,
            per_dir: RefCell::default(),
            dir_cache: RefCell::default(),
            icase: repo.config.get_bool("core.ignorecase").unwrap_or(false),
        })
    }

    fn dir_patterns(&self, dir: &[u8]) -> Rc<Vec<Pattern>> {
        if let Some(p) = self.per_dir.borrow().get(dir) {
            return p.clone();
        }
        let mut f = dir.to_vec();
        f.extend_from_slice(b".gitignore");
        let d = self.repo.wt_path(&f).ok().and_then(|p| fsx::read_opt(&p).ok().flatten()).unwrap_or_default();
        let r = Rc::new(parse_file(&d, dir));
        self.per_dir.borrow_mut().insert(dir.to_vec(), r.clone());
        r
    }

    /// Decision for this path alone, not considering parents.
    fn own(&self, path: &[u8], is_dir: bool) -> Option<bool> {
        let mut cut = path.len();
        while let Some(i) = path[..cut].iter().rposition(|&c| c == b'/') {
            if let Some(r) = decide(&self.dir_patterns(&path[..i + 1]), path, is_dir, self.icase) {
                return Some(r);
            }
            cut = i;
        }
        decide(&self.dir_patterns(b""), path, is_dir, self.icase).or_else(|| decide(&self.global, path, is_dir, self.icase))
    }

    /// Whether a path is ignored; an ignored parent directory settles it.
    pub fn is_ignored(&self, path: &[u8], is_dir: bool) -> bool {
        for (i, &c) in path.iter().enumerate() {
            if c == b'/' && i > 0 {
                let dir = &path[..i];
                let hit = self.dir_cache.borrow().get(dir).copied();
                let ig = match hit {
                    Some(v) => v,
                    None => {
                        let v = self.own(dir, true).unwrap_or(false);
                        self.dir_cache.borrow_mut().insert(dir.to_vec(), v);
                        v
                    }
                };
                if ig {
                    return true;
                }
            }
        }
        self.own(path, is_dir).unwrap_or(false)
    }
}
