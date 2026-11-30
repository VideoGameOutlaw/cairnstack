//! grep over the work tree, the index or a tree.

use super::{quote_path, rel_path, Cx, Opts, Pathspec};
use crate::bail;
use crate::error::{Error, Result};
use crate::index::{flatten, Index};
use crate::object::{Kind, MODE_GITLINK, MODE_LINK};
use crate::regex::Regex;

pub fn grep(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["n|line-number", "i|ignore-case", "w|word-regexp", "v|invert-match", "l|files-with-matches|name-only", "L|files-without-match", "c|count", "e=", "E|extended-regexp", "F|fixed-strings", "G|basic-regexp", "h", "H", "cached", "q|quiet", "o|only-matching", "I", "a|text", "A=", "B=", "C=", "untracked"],
    )?;
    let repo = cx.repo()?;
    let mut args = o.args.clone();
    let mut pats: Vec<String> = o.all("e").to_vec();
    if pats.is_empty() {
        if args.is_empty() {
            bail!("no pattern given");
        }
        pats.push(args.remove(0));
    }
    let res: Result<Vec<Regex>> = pats
        .iter()
        .map(|p| {
            if o.has("F") {
                Ok(Regex::literal(p.as_bytes(), o.has("i")))
            } else {
                Regex::with(p.as_bytes(), o.has("E"), o.has("i"))
            }
        })
        .collect();
    let res = res?;
    let mut revs = Vec::new();
    while o.rest.is_some() && !args.is_empty() || args.first().is_some_and(|a| crate::rev::try_parse(repo, a).is_ok_and(|x| x.is_some())) {
        revs.push(args.remove(0));
    }
    let mut paths = args;
    paths.extend(o.rest.clone().unwrap_or_default());
    let spec = Pathspec::parse(repo, &paths)?;
    let spec = if paths.is_empty() && !repo.prefix.is_empty() { Pathspec::parse(repo, &[".".to_string()])? } else { spec };
    // (display prefix, path, content)
    let mut files: Vec<(String, Vec<u8>, Option<crate::hash::Oid>)> = Vec::new();
    if revs.is_empty() {
        let ix = Index::load(&repo.index_path(), repo.algo)?;
        let mut last: &[u8] = b"";
        for e in &ix.entries {
            if e.path != last && spec.matches(&e.path) && e.mode != MODE_GITLINK && e.mode != MODE_LINK {
                let from_index = o.has("cached") || e.skip_worktree;
                files.push((String::new(), e.path.clone(), from_index.then_some(e.oid)));
            }
            last = &e.path;
        }
        if o.has("untracked") {
            let (un, _) = crate::wt::status::untracked(repo, &ix, crate::wt::status::Untracked::All, false)?;
            files.extend(un.into_iter().filter(|p| spec.matches(p)).map(|p| (String::new(), p, None)));
            files.sort_by(|a, b| a.1.cmp(&b.1));
        }
    }
    for r in &revs {
        let t = crate::rev::peel(repo, &crate::rev::parse(repo, r)?, Some(Kind::Tree))?;
        for (p, m, oid) in flatten(&repo.odb, &t)? {
            if spec.matches(&p) && m != MODE_GITLINK && m != MODE_LINK {
                files.push((format!("{}:", r), p, Some(oid)));
            }
        }
    }
    let num = |k: &str| o.get(k).or(o.get("C")).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
    let (after, before) = (num("A"), num("B"));
    let mut out = Vec::new();
    let mut any = false;
    for (pre, p, oid) in files {
        let d = match oid {
            Some(id) => repo.odb.blob(&id)?.to_vec(),
            None => match crate::fsx::read_opt(&repo.wt_path(&p)?)? {
                Some(d) => d,
                None => continue,
            },
        };
        let name = format!("{}{}", pre, if pre.is_empty() { rel_path(repo, &p) } else { quote_path(&p) });
        let bin = !o.has("a") && crate::diff::is_binary(&d);
        if bin && o.has("I") {
            continue;
        }
        let lines: Vec<&[u8]> = crate::diff::split_lines(&d);
        let hits: Vec<(usize, (usize, usize))> =
            lines.iter().enumerate().filter_map(|(i, l)| {
                let l = l.strip_suffix(b"\n").unwrap_or(l);
                let m = res.iter().filter_map(|r| find(r, l, o.has("w"))).min();
                if m.is_some() != o.has("v") { Some((i, m.unwrap_or((0, 0)))) } else { None }
            }).collect();
        if o.has("L") {
            if hits.is_empty() {
                any = true;
                out.extend_from_slice(format!("{}\n", name).as_bytes());
            }
            continue;
        }
        if hits.is_empty() {
            continue;
        }
        any = true;
        if o.has("q") {
            break;
        }
        if o.has("l") {
            out.extend_from_slice(format!("{}\n", name).as_bytes());
            continue;
        }
        let head = if o.has("h") { String::new() } else { name.clone() };
        if o.has("c") {
            out.extend_from_slice(format!("{}{}{}\n", head, if head.is_empty() { "" } else { ":" }, hits.len()).as_bytes());
            continue;
        }
        if bin {
            out.extend_from_slice(format!("Binary file {} matches\n", name).as_bytes());
            continue;
        }
        let put = |out: &mut Vec<u8>, i: usize, sep: char, body: &[u8]| {
            if !head.is_empty() {
                out.extend_from_slice(format!("{}{}", head, sep).as_bytes());
            }
            if o.has("n") {
                out.extend_from_slice(format!("{}{}", i + 1, sep).as_bytes());
            }
            out.extend_from_slice(body);
            out.push(b'\n');
        };
        let mut shown: Option<usize> = None;
        let set: std::collections::HashSet<usize> = hits.iter().map(|h| h.0).collect();
        for (i, (s, e)) in hits {
            let l = lines[i].strip_suffix(b"\n").unwrap_or(lines[i]);
            if o.has("o") {
                let mut at = (s, e);
                loop {
                    if at.1 > at.0 {
                        put(&mut out, i, ':', &l[at.0..at.1]);
                    }
                    let from = at.1.max(at.0 + 1);
                    match res.iter().filter_map(|r| if from <= l.len() { r.find_at(l, from) } else { None }).min() {
                        Some(m) => at = m,
                        None => break,
                    }
                }
                continue;
            }
            let lo = i.saturating_sub(before).max(shown.map_or(0, |x| x + 1));
            if (before > 0 || after > 0) && shown.is_some_and(|x| lo > x + 1) {
                out.extend_from_slice(b"--\n");
            }
            for k in lo..i {
                put(&mut out, k, '-', lines[k].strip_suffix(b"\n").unwrap_or(lines[k]));
            }
            put(&mut out, i, ':', l);
            shown = Some(i);
            for k in i + 1..(i + 1 + after).min(lines.len()) {
                if set.contains(&k) {
                    break;
                }
                put(&mut out, k, '-', lines[k].strip_suffix(b"\n").unwrap_or(lines[k]));
                shown = Some(k);
            }
        }
    }
    cx.write(&out)?;
    if any {
        Ok(0)
    } else {
        Err(Error::exit(1))
    }
}

fn find(r: &Regex, l: &[u8], word: bool) -> Option<(usize, usize)> {
    let mut from = 0;
    let w = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while let Some((s, e)) = r.find_at(l, from) {
        let edge = (s == 0 || !w(l[s - 1])) && (e == l.len() || !w(l[e])) && e > s;
        if !word || edge {
            return Some((s, e));
        }
        from = s + 1;
        if from > l.len() {
            break;
        }
    }
    None
}
