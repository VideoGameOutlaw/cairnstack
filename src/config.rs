//! Git configuration files: parsing with includes, lookup and in-place editing.

use crate::bail;
use crate::error::Result;
use crate::fsx;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Entry {
    /// `section.sub.key` with section and key lowercased.
    pub key: String,
    /// None for a bare key, which means true.
    pub value: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Config {
    pub entries: Vec<Entry>,
}

/// Facts that conditional includes are matched against.
#[derive(Clone, Debug, Default)]
pub struct IncludeCtx {
    pub git_dir: Option<PathBuf>,
    pub branch: Option<String>,
}

/// Normalize `Section.Sub.Key`; the subsection keeps its case.
pub fn normalize(key: &str) -> Option<String> {
    let first = key.find('.')?;
    let last = key.rfind('.')?;
    let (sec, name) = (&key[..first], &key[last + 1..]);
    let ok = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !ok(sec) || !ok(name) || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return None;
    }
    let mid = if first == last { "" } else { &key[first..last] };
    Some(format!("{}{}.{}", sec.to_lowercase(), mid, name.to_lowercase()))
}

/// One parsed item with its byte span, so edits can preserve the rest.
#[derive(Debug)]
struct Item {
    start: usize,
    end: usize,
    /// "" for a section header.
    key: String,
    section: String,
    value: Option<String>,
}

fn parse_items(d: &[u8], what: &str) -> Result<Vec<Item>> {
    let mut out: Vec<Item> = Vec::new();
    let mut i = if d.starts_with(&[0xef, 0xbb, 0xbf]) { 3 } else { 0 };
    let mut section = String::new();
    let mut line = 1;
    macro_rules! bad {
        () => {
            bail!("bad config line {} in file {}", line, what)
        };
    }
    while i < d.len() {
        match d[i] {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'#' | b';' => {
                while i < d.len() && d[i] != b'\n' {
                    i += 1;
                }
            }
            b'[' => {
                let start = i;
                i += 1;
                let s = i;
                while i < d.len() && (d[i].is_ascii_alphanumeric() || d[i] == b'-' || d[i] == b'.') {
                    i += 1;
                }
                let mut name = String::from_utf8_lossy(&d[s..i]).to_lowercase();
                if name.is_empty() {
                    bad!();
                }
                while i < d.len() && (d[i] == b' ' || d[i] == b'\t') {
                    i += 1;
                }
                if i < d.len() && d[i] == b'"' {
                    i += 1;
                    let mut sub = Vec::new();
                    loop {
                        match d.get(i) {
                            None | Some(b'\n') => bad!(),
                            Some(b'"') => break,
                            Some(b'\\') => {
                                i += 1;
                                match d.get(i) {
                                    None | Some(b'\n') => bad!(),
                                    Some(&c) => sub.push(c),
                                }
                            }
                            Some(&c) => sub.push(c),
                        }
                        i += 1;
                    }
                    i += 1;
                    name.push('.');
                    name.push_str(&String::from_utf8_lossy(&sub));
                }
                if d.get(i) != Some(&b']') {
                    bad!();
                }
                i += 1;
                section = name;
                out.push(Item { start, end: i, key: String::new(), section: section.clone(), value: None });
            }
            c if c.is_ascii_alphabetic() && !section.is_empty() => {
                let start = i;
                while i < d.len() && (d[i].is_ascii_alphanumeric() || d[i] == b'-') {
                    i += 1;
                }
                let key = format!("{}.{}", section, String::from_utf8_lossy(&d[start..i]).to_lowercase());
                while i < d.len() && (d[i] == b' ' || d[i] == b'\t') {
                    i += 1;
                }
                let value = match d.get(i) {
                    Some(b'=') => {
                        i += 1;
                        let (v, e, nl) = match parse_value(d, i) {
                            Some(x) => x,
                            None => bad!(),
                        };
                        i = e;
                        line += nl;
                        Some(v)
                    }
                    None | Some(b'\n') | Some(b'\r') | Some(b'#') | Some(b';') => None,
                    _ => bad!(),
                };
                out.push(Item { start, end: i, key, section: section.clone(), value });
            }
            _ => bad!(),
        }
    }
    Ok(out)
}

/// Parse a value starting after '='. Returns (value, end, continued lines).
fn parse_value(d: &[u8], mut i: usize) -> Option<(String, usize, usize)> {
    let mut v: Vec<u8> = Vec::new();
    let (mut quoted, mut nl) = (false, 0);
    // Length to keep when trimming unquoted trailing blanks.
    let mut keep = 0;
    while matches!(d.get(i), Some(b' ' | b'\t')) {
        i += 1;
    }
    loop {
        match d.get(i) {
            None => {
                if quoted {
                    return None;
                }
                break;
            }
            Some(b'\n') => {
                if quoted {
                    return None;
                }
                break;
            }
            Some(b'\r') if d.get(i + 1) == Some(&b'\n') => break,
            Some(b'#' | b';') if !quoted => {
                while i < d.len() && d[i] != b'\n' {
                    i += 1;
                }
                break;
            }
            Some(b'"') => {
                quoted = !quoted;
                keep = v.len();
            }
            Some(b'\\') => {
                i += 1;
                match d.get(i)? {
                    b'\n' => {
                        nl += 1;
                        i += 1;
                        continue;
                    }
                    b'n' => v.push(b'\n'),
                    b't' => v.push(b'\t'),
                    b'b' => v.push(8),
                    b'"' => v.push(b'"'),
                    b'\\' => v.push(b'\\'),
                    _ => return None,
                }
                keep = v.len();
            }
            Some(&c) => {
                v.push(c);
                if quoted || !(c == b' ' || c == b'\t') {
                    keep = v.len();
                }
            }
        }
        i += 1;
    }
    v.truncate(keep);
    Some((String::from_utf8_lossy(&v).into_owned(), i, nl))
}

impl Config {
    pub fn parse(d: &[u8], what: &str) -> Result<Config> {
        let items = parse_items(d, what)?;
        Ok(Config {
            entries: items.into_iter().filter(|i| !i.key.is_empty()).map(|i| Entry { key: i.key, value: i.value }).collect(),
        })
    }

    /// Load a file and everything it includes.
    pub fn load(&mut self, path: &Path, ctx: &IncludeCtx, depth: usize) -> Result<()> {
        let Some(d) = fsx::read_opt(path)? else { return Ok(()) };
        if depth > 10 {
            bail!("exceeded maximum include depth (10) while including {}", path.display());
        }
        for e in Config::parse(&d, &path.display().to_string())?.entries {
            let target = if e.key == "include.path" {
                e.value.clone()
            } else if e.key.starts_with("includeif.") && e.key.ends_with(".path") {
                let cond = &e.key["includeif.".len()..e.key.len() - ".path".len()];
                if include_matches(cond, path, ctx) {
                    e.value.clone()
                } else {
                    None
                }
            } else {
                None
            };
            self.entries.push(e);
            if let Some(t) = target {
                let p = match t.strip_prefix("~/") {
                    Some(rest) => home().join(rest),
                    None => path.parent().unwrap_or(Path::new(".")).join(&t),
                };
                self.load(&p, ctx, depth + 1)?;
            }
        }
        Ok(())
    }

    /// Last value of a key. A bare key reads as "true".
    pub fn get(&self, key: &str) -> Option<&str> {
        let k = normalize(key)?;
        self.entries.iter().rev().find(|e| e.key == k).map(|e| e.value.as_deref().unwrap_or("true"))
    }
    pub fn get_all(&self, key: &str) -> Vec<&str> {
        let Some(k) = normalize(key) else { return vec![] };
        self.entries.iter().filter(|e| e.key == k).map(|e| e.value.as_deref().unwrap_or("true")).collect()
    }
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        match self.get(key)?.to_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => Some(true),
            "false" | "no" | "off" | "0" | "" => Some(false),
            other => other.parse::<i64>().ok().map(|v| v != 0),
        }
    }
    pub fn get_int(&self, key: &str) -> Option<i64> {
        parse_int(self.get(key)?)
    }
    /// Distinct subsections of a section, e.g. remote names.
    pub fn subsections(&self, section: &str) -> Vec<String> {
        let pre = format!("{}.", section);
        let mut v: Vec<String> = Vec::new();
        for e in &self.entries {
            if let Some(rest) = e.key.strip_prefix(&pre) {
                if let Some(i) = rest.rfind('.') {
                    if !v.iter().any(|x| x == &rest[..i]) {
                        v.push(rest[..i].to_string());
                    }
                }
            }
        }
        v
    }
}

pub fn parse_int(v: &str) -> Option<i64> {
    let v = v.trim();
    let (n, m) = match v.chars().last()?.to_ascii_lowercase() {
        'k' => (&v[..v.len() - 1], 1i64 << 10),
        'm' => (&v[..v.len() - 1], 1 << 20),
        'g' => (&v[..v.len() - 1], 1 << 30),
        _ => (v, 1),
    };
    n.parse::<i64>().ok()?.checked_mul(m)
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn include_matches(cond: &str, file: &Path, ctx: &IncludeCtx) -> bool {
    use crate::wt::wildmatch::{wildmatch, PATHNAME, CASEFOLD};
    let prep = |p: &str| -> String {
        let mut p = if let Some(r) = p.strip_prefix("~/") {
            home().join(r).to_string_lossy().into_owned()
        } else if let Some(r) = p.strip_prefix("./") {
            file.parent().unwrap_or(Path::new("/")).join(r).to_string_lossy().into_owned()
        } else if p.starts_with('/') {
            p.to_string()
        } else {
            format!("**/{}", p)
        };
        if p.ends_with('/') {
            p.push_str("**");
        }
        p
    };
    if let Some(p) = cond.strip_prefix("gitdir:").or_else(|| cond.strip_prefix("gitdir/i:")) {
        let fold = cond.starts_with("gitdir/i:");
        let Some(g) = &ctx.git_dir else { return false };
        let g = g.to_string_lossy();
        return wildmatch(prep(p).as_bytes(), g.as_bytes(), PATHNAME | if fold { CASEFOLD } else { 0 });
    }
    if let Some(p) = cond.strip_prefix("onbranch:") {
        let Some(b) = &ctx.branch else { return false };
        let pat = if p.ends_with('/') { format!("{}**", p) } else { p.to_string() };
        return wildmatch(pat.as_bytes(), b.as_bytes(), PATHNAME);
    }
    false
}

fn quote(v: &str) -> String {
    let needs = v.starts_with([' ', '\t']) || v.ends_with([' ', '\t']) || v.contains(['#', ';']);
    let mut s = String::new();
    for c in v.chars() {
        match c {
            '\n' => s.push_str("\\n"),
            '\t' => s.push_str("\\t"),
            '"' => s.push_str("\\\""),
            '\\' => s.push_str("\\\\"),
            c => s.push(c),
        }
    }
    if needs {
        format!("\"{}\"", s)
    } else {
        s
    }
}

fn header(section: &str) -> String {
    match section.split_once('.') {
        Some((a, b)) => format!("[{} \"{}\"]", a, b.replace('\\', "\\\\").replace('"', "\\\"")),
        None => format!("[{}]", section),
    }
}

/// How `edit` changes a key.
pub enum Edit<'a> {
    Set(&'a str),
    Add(&'a str),
    Unset,
}

/// Edit a config file under its lock, keeping unrelated text byte-for-byte.
pub fn edit(path: &Path, key: &str, how: Edit) -> Result<()> {
    let Some(k) = normalize(key) else { bail!("invalid key: {}", key) };
    let lock = fsx::Lock::acquire(path)?;
    let d = fsx::read_opt(path)?.unwrap_or_default();
    let items = parse_items(&d, &path.display().to_string())?;
    let dot = k.rfind('.').unwrap_or(0);
    let section = &k[..dot];
    let name = &key[key.rfind('.').unwrap_or(0) + 1..];
    let found = items.iter().rposition(|i| i.key == k);
    let mut out = d.clone();
    let line_of = |v: &str| format!("\t{} = {}\n", name, quote(v));
    match (&how, found) {
        (Edit::Set(v), Some(i)) => {
            out.splice(items[i].start..items[i].end, format!("{} = {}", name, quote(v)).into_bytes());
        }
        (Edit::Unset, _) => {
            for it in items.iter().rev().filter(|i| i.key == k) {
                let s = d[..it.start].iter().rposition(|&c| c == b'\n').map_or(0, |p| p + 1);
                let e = d[it.end..].iter().position(|&c| c == b'\n').map_or(d.len(), |p| it.end + p + 1);
                out.drain(s..e);
            }
            // Drop the section header when nothing is left under it.
            let left = items.iter().any(|i| i.section == section && !i.key.is_empty() && i.key != k);
            if !left && found.is_some() {
                if let Some(h) = parse_items(&out, "")?.iter().find(|i| i.key.is_empty() && i.section == section) {
                    let e = out[h.end..].iter().position(|&c| c == b'\n').map_or(out.len(), |p| h.end + p + 1);
                    let s = out[..h.start].iter().rposition(|&c| c == b'\n').map_or(0, |p| p + 1);
                    out.drain(s..e);
                }
            }
        }
        (Edit::Set(v) | Edit::Add(v), _) => {
            // Insert after the last line of the section, or append a new section.
            match items.iter().rposition(|i| i.section == section) {
                Some(i) => {
                    let e = d[items[i].end..].iter().position(|&c| c == b'\n').map(|p| items[i].end + p + 1);
                    match e {
                        Some(e) => {
                            out.splice(e..e, line_of(v).into_bytes());
                        }
                        None => {
                            out.push(b'\n');
                            out.extend_from_slice(line_of(v).as_bytes());
                        }
                    }
                }
                None => {
                    if !out.is_empty() && out.last() != Some(&b'\n') {
                        out.push(b'\n');
                    }
                    out.extend_from_slice(format!("{}\n{}", header(section), line_of(v)).as_bytes());
                }
            }
        }
    }
    lock.commit(&out)
}

/// Remove or rename a whole section (None removes it).
pub fn edit_section(path: &Path, section: &str, new: Option<&str>) -> Result<()> {
    let lock = fsx::Lock::acquire(path)?;
    let d = fsx::read_opt(path)?.unwrap_or_default();
    let items = parse_items(&d, "")?;
    let mut out = Vec::new();
    let mut pos = 0;
    let heads: Vec<&Item> = items.iter().filter(|i| i.key.is_empty()).collect();
    for (n, h) in heads.iter().enumerate() {
        if h.section != section {
            continue;
        }
        let s = d[..h.start].iter().rposition(|&c| c == b'\n').map_or(0, |p| p + 1);
        out.extend_from_slice(&d[pos..s]);
        match new {
            Some(name) => {
                out.extend_from_slice(header(name).as_bytes());
                pos = h.end;
            }
            None => pos = heads.get(n + 1).map_or(d.len(), |h| h.start),
        }
    }
    out.extend_from_slice(&d[pos..]);
    lock.commit(&out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn values_and_subsections() {
        let c = Config::parse(
            b"[core]\n\tBare = false ; c\n[remote \"O.x\"]\n url = \"a # b\" c  # t\n[a]b\n k = x\\\n y\\t\"z \"\n",
            "t",
        )
        .unwrap();
        assert_eq!(c.get("core.bare"), Some("false"));
        assert_eq!(c.get("remote.O.x.url"), Some("a # b c"));
        assert_eq!(c.get("remote.o.x.url"), None);
        assert_eq!(c.get_bool("a.b"), Some(true));
        assert_eq!(c.get("a.k"), Some("x y\tz "));
        assert!(Config::parse(b"[a\nb", "t").is_err());
        assert!(Config::parse(b"[a]\nk = \"x\n", "t").is_err());
        assert_eq!(parse_int("2k"), Some(2048));
    }
}
