//! status in long, short and porcelain forms.

use super::{quote_path, rel_path, Cx, Opts, Pathspec};
use crate::diff::rename::{detect, RenameOpts};
use crate::diff::tree::{FileDiff, Side};
use crate::error::{Error, Result};
use crate::index::Index;
use crate::repo::Repo;
use crate::walk::RevWalk;
use crate::wt::status::{diff_files, diff_index, refresh, untracked, Untracked};

pub struct Status {
    pub staged: Vec<FileDiff>,
    pub unstaged: Vec<FileDiff>,
    /// (path, code such as "UU", stages)
    pub unmerged: Vec<(Vec<u8>, String)>,
    pub untracked: Vec<Vec<u8>>,
    pub ignored: Vec<Vec<u8>>,
}

pub fn head_tree(repo: &Repo) -> Result<Option<crate::hash::Oid>> {
    Ok(match repo.refs.head_id()? {
        Some(h) => Some(repo.odb.commit(&h)?.tree),
        None => None,
    })
}

pub fn collect(repo: &Repo, ix: &Index, un: Untracked, ignored: bool, spec: &Pathspec) -> Result<Status> {
    let f = spec.filter();
    let tree = head_tree(repo)?;
    let staged = diff_index(repo, tree.as_ref(), ix, &f)?;
    let load = |s: &Side| repo.odb.blob(&s.oid);
    let renames = repo.config.get("status.renames").or(repo.config.get("diff.renames")) != Some("false");
    let mut staged: Vec<FileDiff> = staged.into_iter().filter(|d| !d.unmerged).collect();
    if renames {
        staged = detect(staged, &RenameOpts::default(), &load)?;
    }
    let unstaged: Vec<FileDiff> = diff_files(repo, ix, &f)?.into_iter().filter(|d| !d.unmerged && ix.get(d.path(), 0).is_some()).collect();
    let mut unmerged = Vec::new();
    for p in ix.unmerged().into_iter().filter(|p| f(p, false)) {
        let mask: u8 = (1..4).filter(|&s| ix.get(&p, s).is_some()).map(|s| 1 << (s - 1)).sum();
        let code = match mask {
            1 => "DD",
            2 => "AU",
            3 => "UD",
            4 => "UA",
            5 => "DU",
            6 => "AA",
            _ => "UU",
        };
        unmerged.push((p, code.to_string()));
    }
    let (untracked, ign) = untracked(repo, ix, un, ignored)?;
    let pick = |v: Vec<Vec<u8>>| v.into_iter().filter(|p| f(p.strip_suffix(b"/").unwrap_or(p), false) || spec.may_contain(p) && p.ends_with(b"/")).collect();
    Ok(Status { staged, unstaged, unmerged, untracked: pick(untracked), ignored: pick(ign) })
}

/// (ahead, behind) of a branch against its upstream.
pub fn ahead_behind(repo: &Repo, a: crate::hash::Oid, b: crate::hash::Oid) -> Result<(usize, usize)> {
    let count = |x, y| -> Result<usize> {
        let mut w = RevWalk::new(repo);
        w.push(x);
        w.hide(y);
        Ok(w.run()?.len())
    };
    Ok((count(a, b)?, count(b, a)?))
}

pub fn status(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["s|short", "porcelain?", "b|branch", "z", "u|untracked-files?", "ignored?", "long", "v|verbose", "renames", "no-renames"],
    )?;
    let repo = cx.repo()?;
    repo.wt()?;
    let spec = Pathspec::parse(repo, &o.paths())?;
    let un = match o.get("u").or(repo.config.get("status.showuntrackedfiles")) {
        Some("no") => Untracked::No,
        Some("all") => Untracked::All,
        Some("") => Untracked::All,
        _ => Untracked::Normal,
    };
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    if refresh(repo, &mut ix)? {
        // Best effort: another process holding the lock is fine.
        let _ = ix.save(&repo.index_path());
        ix = Index::load(&repo.index_path(), repo.algo)?;
    }
    let st = collect(repo, &ix, un, o.has("ignored"), &spec)?;
    let text = match o.get("porcelain") {
        Some("v2" | "2") => porcelain2(repo, &ix, &st, o.has("b"), o.has("z"))?,
        Some(_) => short(repo, &st, o.has("b"), o.has("z"), true)?,
        None if o.has("s") || o.has("z") => short(repo, &st, o.has("b"), o.has("z"), o.has("z"))?,
        None => long(repo, &st, un == Untracked::No)?,
    };
    cx.print(&text)?;
    Ok(0)
}

fn branch_line(repo: &Repo) -> Result<String> {
    let Some(b) = repo.refs.head_branch()? else { return Ok("## HEAD (no branch)\n".into()) };
    let short = crate::rev::short_ref(&b);
    let Some(h) = repo.refs.head_id()? else { return Ok(format!("## No commits yet on {}\n", short)) };
    let Some(up) = crate::rev::upstream(repo, &b) else { return Ok(format!("## {}\n", short)) };
    let us = crate::rev::short_ref(&up);
    let tail = match repo.refs.id(&up)? {
        None => " [gone]".to_string(),
        Some(u) => match ahead_behind(repo, h, u)? {
            (0, 0) => String::new(),
            (a, 0) => format!(" [ahead {}]", a),
            (0, b) => format!(" [behind {}]", b),
            (a, b) => format!(" [ahead {}, behind {}]", a, b),
        },
    };
    Ok(format!("## {}...{}{}\n", short, us, tail))
}

fn short(repo: &Repo, st: &Status, branch: bool, z: bool, top: bool) -> Result<String> {
    use std::collections::BTreeMap;
    let mut rows: BTreeMap<Vec<u8>, (char, char, Option<Vec<u8>>)> = BTreeMap::new();
    for d in &st.staged {
        let from = d.score.and(d.old.as_ref()).map(|s| s.path.clone());
        rows.insert(d.path().to_vec(), (d.status(), ' ', from));
    }
    for d in &st.unstaged {
        rows.entry(d.path().to_vec()).or_insert((' ', ' ', None)).1 = d.status();
    }
    for (p, c) in &st.unmerged {
        let mut it = c.chars();
        rows.insert(p.clone(), (it.next().unwrap_or('U'), it.next().unwrap_or('U'), None));
    }
    let show = |p: &[u8]| {
        if z {
            return String::from_utf8_lossy(p).into_owned();
        }
        let q = if top { quote_path(p) } else { rel_path(repo, p) };
        if q.contains(' ') && !q.starts_with('"') {
            format!("\"{}\"", q)
        } else {
            q
        }
    };
    let end = if z { "\0" } else { "\n" };
    let mut s = String::new();
    if branch {
        s.push_str(branch_line(repo)?.trim_end());
        s.push_str(end);
    }
    for (p, (x, y, from)) in rows {
        match from {
            Some(f) if z => s.push_str(&format!("{}{} {}\0{}\0", x, y, show(&p), show(&f))),
            Some(f) => s.push_str(&format!("{}{} {} -> {}\n", x, y, show(&f), show(&p))),
            None => s.push_str(&format!("{}{} {}{}", x, y, show(&p), end)),
        }
    }
    for p in &st.untracked {
        s.push_str(&format!("?? {}{}", show(p), end));
    }
    for p in &st.ignored {
        s.push_str(&format!("!! {}{}", show(p), end));
    }
    Ok(s)
}

fn porcelain2(repo: &Repo, ix: &Index, st: &Status, branch: bool, z: bool) -> Result<String> {
    use std::collections::BTreeMap;
    let end = if z { "\0" } else { "\n" };
    let mut s = String::new();
    if branch {
        let head = repo.refs.head_id()?;
        s.push_str(&format!("# branch.oid {}{}", head.map_or("(initial)".into(), |h| h.hex()), end));
        let b = repo.refs.head_branch()?;
        s.push_str(&format!("# branch.head {}{}", b.as_deref().map_or("(detached)", crate::rev::short_ref), end));
        if let Some(up) = b.and_then(|b| crate::rev::upstream(repo, &b)) {
            s.push_str(&format!("# branch.upstream {}{}", crate::rev::short_ref(&up), end));
            if let (Some(h), Some(u)) = (head, repo.refs.id(&up)?) {
                let (a, b) = ahead_behind(repo, h, u)?;
                s.push_str(&format!("# branch.ab +{} -{}{}", a, b, end));
            }
        }
    }
    let mut paths: BTreeMap<Vec<u8>, (Option<&FileDiff>, Option<&FileDiff>)> = BTreeMap::new();
    for d in &st.staged {
        paths.entry(d.path().to_vec()).or_default().0 = Some(d);
    }
    for d in &st.unstaged {
        paths.entry(d.path().to_vec()).or_default().1 = Some(d);
    }
    let q = |p: &[u8]| if z { String::from_utf8_lossy(p).into_owned() } else { quote_path(p) };
    let zero = repo.algo.zero();
    for (p, (a, b)) in paths {
        let e = ix.get(&p, 0);
        let sub = "N...";
        let side = |s: Option<&Side>| s.map_or((0, zero), |s| (s.mode, s.oid));
        let ih = e.map_or((0, zero), |e| if e.intent_to_add { (0, zero) } else { (e.mode, e.oid) });
        let hh = match a {
            Some(d) => side(d.old.as_ref()),
            None => ih,
        };
        let mw = match b {
            Some(d) => d.new.as_ref().map_or(0, |n| n.mode),
            None => ih.0,
        };
        let x = a.map_or('.', |d| d.status());
        let y = b.map_or('.', |d| d.status());
        match a.filter(|d| d.score.is_some()) {
            Some(d) => {
                let pc = crate::diff::rename::percent(d.score.unwrap_or(0));
                let from = d.old.as_ref().map_or(&b""[..], |o| &o.path);
                let sep = if z { "\0" } else { "\t" };
                s.push_str(&format!(
                    "2 {}{} {} {:06o} {:06o} {:06o} {} {} {}{} {}{}{}{}",
                    x, y, sub, hh.0, ih.0, mw, hh.1, ih.1, x, pc, q(&p), sep, q(from), end
                ));
            }
            None => s.push_str(&format!(
                "1 {}{} {} {:06o} {:06o} {:06o} {} {} {}{}",
                x, y, sub, hh.0, ih.0, mw, hh.1, ih.1, q(&p), end
            )),
        }
    }
    for (p, c) in &st.unmerged {
        let f = |n: u8| ix.get(p, n).map_or((0, zero), |e| (e.mode, e.oid));
        let (a, b, d) = (f(1), f(2), f(3));
        let mw = std::fs::symlink_metadata(repo.wt_path(p)?).map_or(0, |m| crate::wt::status::mode_of(&m, repo, None));
        s.push_str(&format!(
            "u {} N... {:06o} {:06o} {:06o} {:06o} {} {} {} {}{}",
            c, a.0, b.0, d.0, mw, a.1, b.1, d.1, q(p), end
        ));
    }
    for p in &st.untracked {
        s.push_str(&format!("? {}{}", q(p), end));
    }
    for p in &st.ignored {
        s.push_str(&format!("! {}{}", q(p), end));
    }
    Ok(s)
}

fn word(c: char) -> &'static str {
    match c {
        'A' => "new file:   ",
        'D' => "deleted:    ",
        'R' => "renamed:    ",
        'C' => "copied:     ",
        'T' => "typechange: ",
        _ => "modified:   ",
    }
}

fn long(repo: &Repo, st: &Status, no_untracked: bool) -> Result<String> {
    let mut s = String::new();
    let head = repo.refs.head_id()?;
    match repo.refs.head_branch()? {
        Some(b) => {
            s.push_str(&format!("On branch {}\n", crate::rev::short_ref(&b)));
            if let (Some(h), Some(up)) = (head, crate::rev::upstream(repo, &b)) {
                let us = crate::rev::short_ref(&up);
                let pl = |n: usize| if n == 1 { "commit" } else { "commits" };
                match repo.refs.id(&up)? {
                    None => s.push_str(&format!("Your branch is based on '{}', but the upstream is gone.\n\n", us)),
                    Some(u) => match ahead_behind(repo, h, u)? {
                        (0, 0) => s.push_str(&format!("Your branch is up to date with '{}'.\n\n", us)),
                        (a, 0) => s.push_str(&format!("Your branch is ahead of '{}' by {} {}.\n\n", us, a, pl(a))),
                        (0, n) => s.push_str(&format!("Your branch is behind '{}' by {} {}, and can be fast-forwarded.\n\n", us, n, pl(n))),
                        (a, n) => s.push_str(&format!("Your branch and '{}' have diverged,\nand have {} and {} different commits each, respectively.\n\n", us, a, n)),
                    },
                }
            }
        }
        None => s.push_str(&format!("HEAD detached at {}\n", head.map_or(String::new(), |h| repo.abbrev(&h)))),
    }
    let g = &repo.git_dir;
    let merging = g.join("MERGE_HEAD").exists();
    if merging {
        s.push_str(if st.unmerged.is_empty() {
            "All conflicts fixed but you are still merging.\n  (use \"git commit\" to conclude merge)\n\n"
        } else {
            "You have unmerged paths.\n  (fix conflicts and run \"git commit\")\n  (use \"git merge --abort\" to abort the merge)\n\n"
        });
    } else if g.join("rebase-merge").exists() {
        s.push_str("You are currently rebasing.\n\n");
    } else if g.join("CHERRY_PICK_HEAD").exists() {
        s.push_str("You are currently cherry-picking.\n\n");
    } else if g.join("REVERT_HEAD").exists() {
        s.push_str("You are currently reverting.\n\n");
    }
    if head.is_none() {
        s.push_str("\nNo commits yet\n\n");
    }
    let rel = |p: &[u8]| rel_path(repo, p);
    let row = |d: &FileDiff| match (&d.score, &d.old) {
        (Some(_), Some(o)) => format!("\t{}{} -> {}\n", word(d.status()), rel(&o.path), rel(d.path())),
        _ => format!("\t{}{}\n", word(d.status()), rel(d.path())),
    };
    if !st.staged.is_empty() {
        let hint = if head.is_some() { "git restore --staged <file>..." } else { "git rm --cached <file>..." };
        s.push_str(&format!("Changes to be committed:\n  (use \"{}\" to unstage)\n", hint));
        st.staged.iter().for_each(|d| s.push_str(&row(d)));
        s.push('\n');
    }
    if !st.unmerged.is_empty() {
        s.push_str("Unmerged paths:\n  (use \"git add <file>...\" to mark resolution)\n");
        for (p, c) in &st.unmerged {
            let w = match c.as_str() {
                "DD" => "both deleted:    ",
                "AU" => "added by us:     ",
                "UD" => "deleted by them: ",
                "UA" => "added by them:   ",
                "DU" => "deleted by us:   ",
                "AA" => "both added:      ",
                _ => "both modified:   ",
            };
            s.push_str(&format!("\t{}{}\n", w, rel(p)));
        }
        s.push('\n');
    }
    if !st.unstaged.is_empty() {
        let del = st.unstaged.iter().any(|d| d.new.is_none());
        s.push_str(&format!("Changes not staged for commit:\n  (use \"git add{} <file>...\" to update what will be committed)\n", if del { "/rm" } else { "" }));
        s.push_str("  (use \"git restore <file>...\" to discard changes in working directory)\n");
        st.unstaged.iter().for_each(|d| s.push_str(&row(d)));
        s.push('\n');
    }
    for (title, v, hint) in [("Untracked files", &st.untracked, "git add <file>..."), ("Ignored files", &st.ignored, "git add -f <file>...")] {
        if !v.is_empty() {
            s.push_str(&format!("{}:\n  (use \"{}\" to include in what will be committed)\n", title, hint));
            v.iter().for_each(|p| s.push_str(&format!("\t{}\n", rel(p))));
            s.push('\n');
        }
    }
    if st.staged.is_empty() {
        s.push_str(if !st.unstaged.is_empty() || !st.unmerged.is_empty() {
            "no changes added to commit (use \"git add\" and/or \"git commit -a\")\n"
        } else if !st.untracked.is_empty() {
            "nothing added to commit but untracked files present (use \"git add\" to track)\n"
        } else if head.is_none() {
            "nothing to commit (create/copy files and use \"git add\" to track)\n"
        } else if merging || no_untracked {
            if merging { "" } else { "nothing to commit (use -u to show untracked files)\n" }
        } else {
            "nothing to commit, working tree clean\n"
        });
    }
    Ok(s)
}

/// Text shown when there is nothing to commit.
pub fn nothing(cx: &mut Cx) -> Result<i32> {
    let repo = cx.repo()?;
    let ix = Index::load(&repo.index_path(), repo.algo)?;
    let st = collect(repo, &ix, Untracked::Normal, false, &Pathspec::default())?;
    let t = long(repo, &st, false)?;
    cx.print(&t)?;
    Err(Error::exit(1))
}
