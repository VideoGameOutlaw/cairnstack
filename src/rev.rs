//! Revision names: parsing expressions like `HEAD~2^{tree}:path`.

use crate::bail;
use crate::error::Result;
use crate::hash::Oid;
use crate::object::{Kind, TreeEntry};
use crate::repo::Repo;
use crate::walk::History;

/// Look a path up in a tree.
pub fn tree_path(repo: &Repo, tree: &Oid, path: &[u8]) -> Result<Option<TreeEntry>> {
    let mut cur = *tree;
    let comps: Vec<&[u8]> = path.split(|&c| c == b'/').filter(|c| !c.is_empty()).collect();
    for (i, c) in comps.iter().enumerate() {
        let Some(e) = repo.odb.tree(&cur)?.into_iter().find(|e| e.name == *c) else { return Ok(None) };
        if i + 1 == comps.len() {
            return Ok(Some(e));
        }
        if !e.is_tree() {
            return Ok(None);
        }
        cur = e.oid;
    }
    Ok(None)
}

/// Peel tags (and commits to trees) until the wanted kind; None means any non-tag.
pub fn peel(repo: &Repo, oid: &Oid, want: Option<Kind>) -> Result<Oid> {
    let mut o = *oid;
    for _ in 0..64 {
        let (kind, _) = repo.odb.header(&o)?;
        if Some(kind) == want || (want.is_none() && kind != Kind::Tag) {
            return Ok(o);
        }
        match kind {
            Kind::Tag => o = repo.odb.tag(&o)?.object,
            Kind::Commit if want == Some(Kind::Tree) => o = repo.odb.commit(&o)?.tree,
            _ => bail!("object {} is a {}, not a {}", o, kind.name(), want.map_or("object", |k| k.name())),
        }
    }
    bail!("tag chain too long: {}", oid)
}

/// The ref a short name means, by git's lookup order.
pub fn dwim_ref(repo: &Repo, name: &str) -> Result<Option<(String, Oid)>> {
    for pat in ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
        let full = format!("{}{}", pat, name);
        // Bare names are only special refs such as HEAD and MERGE_HEAD.
        if pat.is_empty() && !name.starts_with("refs/") && !name.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
            continue;
        }
        if !crate::refs::valid_name(&full) {
            continue;
        }
        if let Some(o) = repo.refs.id(&full)? {
            return Ok(Some((full, o)));
        }
    }
    let full = format!("refs/remotes/{}/HEAD", name);
    if crate::refs::valid_name(&full) {
        if let Some(o) = repo.refs.id(&full)? {
            return Ok(Some((full, o)));
        }
    }
    Ok(None)
}

/// Upstream ref of a branch (full names).
pub fn upstream(repo: &Repo, branch: &str) -> Option<String> {
    let short = branch.strip_prefix("refs/heads/")?;
    let remote = repo.config.get(&format!("branch.{}.remote", short))?;
    let merge = repo.config.get(&format!("branch.{}.merge", short))?;
    if remote == "." {
        return Some(merge.to_string());
    }
    for spec in repo.config.get_all(&format!("remote.{}.fetch", remote)) {
        if let Some(d) = crate::net::refspec::Refspec::parse(spec).ok().and_then(|r| r.map(merge)) {
            return Some(d);
        }
    }
    None
}

/// The n-th previously checked out branch.
pub fn previous_branch(repo: &Repo, n: usize) -> Result<Option<String>> {
    let log = repo.refs.log("HEAD")?;
    let mut k = 0;
    for e in log.iter().rev() {
        if let Some(r) = e.msg.strip_prefix("checkout: moving from ") {
            k += 1;
            if k == n {
                return Ok(r.split(" to ").next().map(str::to_string));
            }
        }
    }
    Ok(None)
}

/// Resolve an expression to an object id.
pub fn parse(repo: &Repo, spec: &str) -> Result<Oid> {
    match try_parse(repo, spec)? {
        Some(o) => Ok(o),
        None => bail!(
            "ambiguous argument '{}': unknown revision or path not in the working tree.",
            spec
        ),
    }
}

/// Resolve to a commit.
pub fn parse_commit(repo: &Repo, spec: &str) -> Result<Oid> {
    peel(repo, &parse(repo, spec)?, Some(Kind::Commit))
}

pub fn try_parse(repo: &Repo, spec: &str) -> Result<Option<Oid>> {
    if let Some(rest) = spec.strip_prefix(":/") {
        return find_message(repo, &repo.refs.list("refs/")?.into_iter().map(|x| x.1).collect::<Vec<_>>(), rest);
    }
    if let Some(rest) = spec.strip_prefix(':') {
        let (stage, path) = match rest.as_bytes() {
            [s @ b'0'..=b'3', b':', ..] => (s - b'0', &rest[2..]),
            _ => (0, rest),
        };
        let ix = crate::index::Index::load(&repo.index_path(), repo.algo)?;
        let p = crate::cmd::path_arg(repo, path);
        return Ok(ix.get(&p, stage).map(|e| e.oid));
    }
    // A colon outside braces separates a tree-ish from a path.
    let mut depth = 0;
    for (i, c) in spec.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            ':' if depth == 0 => {
                let Some(o) = try_parse(repo, &spec[..i])? else { return Ok(None) };
                let tree = peel(repo, &o, Some(Kind::Tree))?;
                let path = &spec[i + 1..];
                if path.is_empty() {
                    return Ok(Some(tree));
                }
                let full = if path.starts_with("./") || path.starts_with("../") {
                    crate::cmd::path_arg(repo, path)
                } else {
                    path.as_bytes().to_vec()
                };
                return match tree_path(repo, &tree, &full)? {
                    Some(e) => Ok(Some(e.oid)),
                    None => bail!("path '{}' does not exist in '{}'", path, &spec[..i]),
                };
            }
            _ => {}
        }
    }
    parse_suffixed(repo, spec)
}

fn parse_suffixed(repo: &Repo, spec: &str) -> Result<Option<Oid>> {
    // Find the base: everything before the first ^ or ~ outside braces.
    let mut depth = 0;
    let mut cut = spec.len();
    for (i, c) in spec.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            '^' | '~' if depth == 0 => {
                cut = i;
                break;
            }
            _ => {}
        }
    }
    let Some(mut cur) = parse_base(repo, &spec[..cut])? else { return Ok(None) };
    let b = spec.as_bytes();
    let mut i = cut;
    while i < b.len() {
        let op = b[i];
        i += 1;
        if op == b'^' && b.get(i) == Some(&b'{') {
            let Some(e) = spec[i..].find('}') else { return Ok(None) };
            let inner = &spec[i + 1..i + e];
            i += e + 1;
            cur = match inner {
                "" => peel(repo, &cur, None)?,
                "object" => cur,
                k if k.starts_with('/') => match find_message(repo, &[cur], &k[1..])? {
                    Some(o) => o,
                    None => return Ok(None),
                },
                k => peel(repo, &cur, Some(Kind::parse(k.as_bytes())?))?,
            };
            continue;
        }
        let s = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let n: usize = if s == i { 1 } else { spec[s..i].parse().map_err(|_| crate::err!("bad revision '{}'", spec))? };
        cur = peel(repo, &cur, Some(Kind::Commit))?;
        let hist = History::new(repo);
        if op == b'^' {
            if n > 0 {
                match hist.info(&cur)?.parents.get(n - 1) {
                    Some(p) => cur = *p,
                    None => return Ok(None),
                }
            }
        } else if op == b'~' {
            for _ in 0..n {
                match hist.info(&cur)?.parents.first() {
                    Some(p) => cur = *p,
                    None => return Ok(None),
                }
            }
        } else {
            return Ok(None);
        }
    }
    Ok(Some(cur))
}

fn find_message(repo: &Repo, tips: &[Oid], text: &str) -> Result<Option<Oid>> {
    let re = crate::regex::Regex::new(text, false)?;
    let mut w = crate::walk::RevWalk::new(repo);
    for t in tips {
        if let Ok(c) = peel(repo, t, Some(Kind::Commit)) {
            w.push(c);
        }
    }
    for c in w.run()? {
        if re.is_match(&repo.odb.commit(&c)?.message) {
            return Ok(Some(c));
        }
    }
    Ok(None)
}

fn parse_base(repo: &Repo, s: &str) -> Result<Option<Oid>> {
    if s.is_empty() {
        return Ok(None);
    }
    if s == "@" {
        return repo.refs.head_id();
    }
    if s.ends_with('}') {
        if let Some(i) = s.find("@{") {
            let name = &s[..i];
            let inner = &s[i + 2..s.len() - 1];
            return parse_at(repo, name, inner);
        }
    }
    if s.len() == repo.algo.hex_len() {
        if let Some(o) = Oid::parse(s) {
            return Ok(Some(o));
        }
    }
    if let Some((_, o)) = dwim_ref(repo, s)? {
        return Ok(Some(o));
    }
    // `git describe` output ends in -g<hex>.
    let hex = match s.rfind("-g") {
        Some(i) if s[i + 2..].len() >= 4 => &s[i + 2..],
        _ => s,
    };
    if hex.len() >= 4 && hex.len() <= repo.algo.hex_len() && hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        let mut m = repo.odb.by_prefix(&hex.to_lowercase());
        if m.len() > 1 {
            // Prefer the only commit among the candidates.
            let c: Vec<Oid> = m.iter().filter(|o| repo.odb.header(o).is_ok_and(|h| h.0 == Kind::Commit)).copied().collect();
            if c.len() == 1 {
                m = c;
            }
        }
        match m.len() {
            0 => {}
            1 => return Ok(Some(m[0])),
            _ => bail!("short object ID {} is ambiguous", hex),
        }
    }
    Ok(None)
}

fn parse_at(repo: &Repo, name: &str, inner: &str) -> Result<Option<Oid>> {
    if let Some(n) = inner.strip_prefix('-').and_then(|x| x.parse::<usize>().ok()) {
        return match previous_branch(repo, n)? {
            Some(b) => parse_base(repo, &b),
            None => Ok(None),
        };
    }
    let full = if name.is_empty() || name == "@" {
        match repo.refs.head_branch()? {
            Some(b) => b,
            None => "HEAD".to_string(),
        }
    } else if name == "HEAD" {
        "HEAD".to_string()
    } else {
        match dwim_ref(repo, name)? {
            Some((f, _)) => f,
            None => return Ok(None),
        }
    };
    if matches!(inner, "u" | "upstream" | "U") {
        let b = if full == "HEAD" { repo.refs.head_branch()?.unwrap_or(full) } else { full };
        return match upstream(repo, &b) {
            Some(u) => repo.refs.id(&u),
            None => bail!("no upstream configured for branch '{}'", b.trim_start_matches("refs/heads/")),
        };
    }
    let Ok(n) = inner.parse::<usize>() else { bail!("unsupported reflog selector '{}'", inner) };
    let log = repo.refs.log(&full)?;
    if n == 0 {
        return repo.refs.id(&full);
    }
    if n < log.len() {
        return Ok(Some(log[log.len() - 1 - n].new));
    }
    if n == log.len() && !log[0].old.is_zero() {
        return Ok(Some(log[0].old));
    }
    bail!("log for '{}' only has {} entries", name, log.len())
}

/// Expand an abbreviated ref or branch name for display.
pub fn short_ref(name: &str) -> &str {
    for p in ["refs/heads/", "refs/tags/", "refs/remotes/"] {
        if let Some(s) = name.strip_prefix(p) {
            return s;
        }
    }
    name
}
