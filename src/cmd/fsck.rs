//! fsck: object format rules, connectivity and dangling objects.

use super::{Cx, Opts};
use crate::error::{Error, Result};
use crate::hash::Oid;
use crate::object::{parse_tree, tree_name_cmp, Commit, Kind, Tag, MODE_GITLINK};
use crate::say;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// Format problems of one object.
pub fn check_object(algo: crate::hash::Algo, kind: Kind, d: &[u8]) -> Vec<String> {
    let mut bad = Vec::new();
    match kind {
        Kind::Blob => {}
        Kind::Tree => match parse_tree(d, algo) {
            Err(e) => bad.push(format!("badTree: {}", e)),
            Ok(es) => {
                for e in &es {
                    if !matches!(e.mode, 0o40000 | 0o100644 | 0o100755 | 0o120000 | 0o160000 | 0o100664) {
                        bad.push("badFilemode: contains bad file modes".into());
                    }
                    if e.name.contains(&b'/') {
                        bad.push("fullPathname: contains full pathnames".into());
                    }
                    if e.name == b"." || e.name == b".." {
                        bad.push("hasDot: contains '.' or '..'".into());
                    }
                    if e.name.eq_ignore_ascii_case(b".git") {
                        bad.push("hasDotgit: contains '.git'".into());
                    }
                    if e.oid.is_zero() {
                        bad.push("nullSha1: contains entries pointing to null sha1".into());
                    }
                }
                for w in es.windows(2) {
                    match tree_name_cmp(&w[0].name, w[0].is_tree(), &w[1].name, w[1].is_tree()) {
                        Ordering::Less if w[0].name != w[1].name => {}
                        Ordering::Greater => bad.push("treeNotSorted: not properly sorted".into()),
                        _ => bad.push("duplicateEntries: contains duplicate file entries".into()),
                    }
                }
                let names: HashSet<&[u8]> = es.iter().map(|e| e.name.as_slice()).collect();
                if names.len() != es.len() && bad.is_empty() {
                    bad.push("duplicateEntries: contains duplicate file entries".into());
                }
                let zero_mode = d.first() == Some(&b'0') || {
                    let hl = algo.len();
                    let mut p = 0;
                    let mut z = false;
                    while let Some(n) = d[p..].iter().position(|&c| c == 0) {
                        p += n + 1 + hl;
                        if p >= d.len() {
                            break;
                        }
                        z |= d[p] == b'0';
                    }
                    z
                };
                if zero_mode {
                    bad.push("zeroPaddedFilemode: contains zero-padded file modes".into());
                }
            }
        },
        Kind::Commit => {
            if d.contains(&0) {
                bad.push("nulInCommit: NUL byte in the commit object body".into());
            }
            let mut lines = d.split(|&c| c == b'\n');
            let hex = |l: Option<&[u8]>, p: &[u8]| l.and_then(|l| l.strip_prefix(p)).and_then(Oid::parse).is_some_and(|o| o.algo() == algo);
            if !hex(lines.next(), b"tree ") {
                bad.push("badTreeSha1: invalid 'tree' line format".into());
                return bad;
            }
            let mut l = lines.next();
            while l.is_some_and(|x| x.starts_with(b"parent ")) {
                if !hex(l, b"parent ") {
                    bad.push("badParentSha1: invalid 'parent' line format".into());
                }
                l = lines.next();
            }
            match l.and_then(|x| x.strip_prefix(b"author ")) {
                Some(i) => bad.extend(check_ident(i)),
                None => bad.push("missingAuthor: invalid format - expected 'author' line".into()),
            }
            match lines.next().and_then(|x| x.strip_prefix(b"committer ")) {
                Some(i) => bad.extend(check_ident(i)),
                None => bad.push("missingCommitter: invalid format - expected 'committer' line".into()),
            }
        }
        Kind::Tag => {
            let mut lines = d.split(|&c| c == b'\n');
            let mut want = |p: &str, what: &str| -> Option<Vec<u8>> {
                match lines.next().and_then(|l| l.strip_prefix(p.as_bytes())) {
                    Some(v) => Some(v.to_vec()),
                    None => {
                        bad.push(format!("missing{}: invalid format - expected '{}' line", what, p.trim()));
                        None
                    }
                }
            };
            let o = want("object ", "Object");
            let t = want("type ", "Type");
            want("tag ", "Tag");
            let g = want("tagger ", "TaggerEntry");
            if o.is_some_and(|o| Oid::parse(&o).is_none()) {
                bad.push("badObjectSha1: invalid 'object' line format".into());
            }
            if t.is_some_and(|t| Kind::parse(&t).is_err()) {
                bad.push("badType: invalid 'type' value".into());
            }
            if let Some(g) = g {
                bad.extend(check_ident(&g));
            }
        }
    }
    bad
}

fn check_ident(i: &[u8]) -> Option<String> {
    let s = String::from_utf8_lossy(i);
    let e = |m: &str| Some(m.to_string());
    let Some(lt) = s.find('<') else { return e("missingEmail: invalid author/committer line - missing email") };
    if s.starts_with('<') {
        return e("missingNameBeforeEmail: invalid author/committer line - missing space before email");
    }
    if !s[..lt].ends_with(' ') {
        return e("missingSpaceBeforeEmail: invalid author/committer line - missing space before email");
    }
    let Some(gt) = s[lt..].find('>').map(|g| g + lt) else { return e("badEmail: invalid author/committer line - bad email") };
    if s[lt + 1..gt].contains('<') {
        return e("badEmail: invalid author/committer line - bad email");
    }
    let Some(rest) = s[gt + 1..].strip_prefix(' ') else { return e("missingSpaceBeforeDate: missing space before date") };
    let mut p = rest.split(' ');
    let (t, z) = (p.next().unwrap_or(""), p.next().unwrap_or(""));
    if t.is_empty() || !t.bytes().all(|c| c.is_ascii_digit()) {
        return e("badDate: invalid author/committer line - bad date");
    }
    if t.len() > 1 && t.starts_with('0') {
        return e("zeroPaddedDate: invalid author/committer line - zero-padded date");
    }
    if t.parse::<i64>().is_err() {
        return e("badDateOverflow: date causes integer overflow");
    }
    let ok = z.len() == 5 && (z.starts_with('+') || z.starts_with('-')) && z[1..].bytes().all(|c| c.is_ascii_digit());
    if !ok || p.next().is_some() {
        return e("badTimezone: invalid author/committer line - bad time zone");
    }
    None
}

/// Objects an object refers to, with the expected kind.
fn links(kind: Kind, d: &[u8], algo: crate::hash::Algo, shallow: bool) -> Vec<(Oid, Kind)> {
    match kind {
        Kind::Blob => vec![],
        Kind::Tree => parse_tree(d, algo)
            .unwrap_or_default()
            .into_iter()
            .filter(|e| e.mode != MODE_GITLINK)
            .map(|e| (e.oid, if e.is_tree() { Kind::Tree } else { Kind::Blob }))
            .collect(),
        Kind::Commit => match Commit::parse(d) {
            Ok(c) => {
                let mut v = vec![(c.tree, Kind::Tree)];
                if !shallow {
                    v.extend(c.parents.iter().map(|p| (*p, Kind::Commit)));
                }
                v
            }
            Err(_) => vec![],
        },
        Kind::Tag => Tag::parse(d).map_or(vec![], |t| vec![(t.object, t.kind)]),
    }
}

pub fn fsck(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["strict", "full", "no-dangling", "dangling", "unreachable", "connectivity-only", "no-progress", "lost-found", "name-objects"])?;
    let repo = cx.repo()?;
    let mut report: Vec<String> = Vec::new();
    let mut errs = 0;
    let partial = repo.config.get("extensions.partialclone").is_some();
    let shallow = crate::walk::shallow_set(repo);
    // Packs first: checksums and index agreement.
    for p in repo.odb.packs() {
        if let Err(e) = super::maint::verify_one(repo, &p.path.with_extension("idx")) {
            report.push(format!("error: {}: {}", p.path.display(), e));
            errs |= 1;
        }
    }
    let mut kinds: HashMap<Oid, Kind> = HashMap::new();
    let mut refs_out: HashMap<Oid, Vec<(Oid, Kind)>> = HashMap::new();
    for id in repo.odb.all_ids() {
        let ob = match repo.odb.read_opt(&id) {
            Ok(Some(o)) => o,
            Ok(None) => continue,
            Err(e) => {
                report.push(format!("error: {}: object corrupt or missing: {}", id, e));
                errs |= 1;
                continue;
            }
        };
        match repo.algo.object_id(ob.kind.name(), &ob.data) {
            Ok(h) if h == id => {}
            Ok(h) => {
                report.push(format!("error: {}: hash-path mismatch, found {}", id, h));
                errs |= 1;
                continue;
            }
            Err(e) => {
                report.push(format!("error: {}: {}", id, e));
                errs |= 1;
                continue;
            }
        }
        for b in check_object(repo.algo, ob.kind, &ob.data) {
            report.push(format!("error in {} {}: {}", ob.kind.name(), id, b));
            errs |= 4;
        }
        kinds.insert(id, ob.kind);
        refs_out.insert(id, links(ob.kind, &ob.data, repo.algo, shallow.contains(&id)));
        repo.odb.clear_cache();
    }
    let mut missing: HashSet<Oid> = HashSet::new();
    for (id, ls) in &refs_out {
        for (t, k) in ls {
            match kinds.get(t) {
                Some(x) if x == k => {}
                Some(x) => {
                    report.push(format!("error: broken link from {} to {}: object is a {}, not a {}", id, t, x.name(), k.name()));
                    errs |= 2;
                }
                None if *t == repo.algo.empty_tree() || partial => {}
                None => {
                    if missing.insert(*t) {
                        report.push(format!("missing {} {}", k.name(), t));
                    }
                    errs |= 2;
                }
            }
        }
    }
    // Refs must point at existing objects; branches at commits.
    for (n, id) in repo.refs.list("refs/")? {
        match kinds.get(&id) {
            None if partial => {}
            None => {
                report.push(format!("error: {}: invalid sha1 pointer {}", n, id));
                errs |= 2;
            }
            Some(k) if n.starts_with("refs/heads/") && *k != Kind::Commit => {
                report.push(format!("error: {}: not a commit", n));
                errs |= 2;
            }
            _ => {}
        }
    }
    let ix = crate::index::Index::load(&repo.index_path(), repo.algo)?;
    for e in &ix.entries {
        if e.mode != MODE_GITLINK && !kinds.contains_key(&e.oid) && !partial {
            report.push(format!("missing blob {}", e.oid));
            errs |= 2;
        }
    }
    let mut live: HashSet<Oid> = HashSet::new();
    let mut st = super::maint::roots(repo)?;
    while let Some(x) = st.pop() {
        if live.insert(x) {
            st.extend(refs_out.get(&x).into_iter().flatten().map(|l| l.0));
        }
    }
    let mut dead: Vec<(&Oid, &Kind)> = kinds.iter().filter(|(o, _)| !live.contains(o)).collect();
    dead.sort();
    let targets: HashSet<Oid> = dead.iter().flat_map(|(o, _)| refs_out[*o].iter().map(|l| l.0)).collect();
    for (id, k) in dead {
        if o.has("unreachable") {
            report.push(format!("unreachable {} {}", k.name(), id));
        } else if !o.has("no-dangling") && !targets.contains(id) {
            report.push(format!("dangling {} {}", k.name(), id));
        }
    }
    for r in report {
        if r.starts_with("error") {
            eprintln!("{}", r);
        } else {
            say!(cx, "{}", r);
        }
    }
    if errs != 0 {
        return Err(Error::exit(errs));
    }
    Ok(0)
}
