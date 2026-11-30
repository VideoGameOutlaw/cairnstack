//! add, rm, mv, clean.

use super::{path_arg, quote_path, Cx, Opts, Pathspec};
use crate::bail;
use crate::error::{Error, Result};
use crate::index::{Entry, Index, Stat};
use crate::object::{Kind, MODE_EXEC, MODE_FILE};
use crate::repo::Repo;
use crate::say;
use crate::wt::attr::Attrs;
use crate::wt::checkout::remove_path;
use crate::wt::ignore::Ignore;
use crate::wt::status::{diff_files, hash_file, untracked, Untracked};

/// Stage one work tree file (or its deletion).
pub fn stage(repo: &Repo, attrs: &Attrs, ix: &mut Index, path: &[u8]) -> Result<()> {
    let full = repo.wt_path(path)?;
    match std::fs::symlink_metadata(&full) {
        Ok(m) if m.is_dir() && !full.join(".git").exists() => {
            ix.remove(path);
        }
        Ok(m) => {
            let (mut mode, oid) = hash_file(repo, attrs, path, &full, &m, true)?;
            if repo.config.get_bool("core.filemode") == Some(false) && mode == MODE_FILE {
                if let Some(e) = ix.get(path, 0).filter(|e| e.mode == MODE_EXEC) {
                    mode = e.mode;
                }
            }
            let mut e = Entry::new(path, mode, oid, 0);
            e.stat = Stat::of(&m);
            ix.add(e);
        }
        Err(_) => {
            ix.remove(path);
        }
    }
    Ok(())
}

/// Stage modifications and deletions of tracked files.
pub fn stage_tracked(repo: &Repo, ix: &mut Index, spec: &Pathspec) -> Result<()> {
    let attrs = Attrs::new(repo)?;
    for d in diff_files(repo, ix, &spec.filter())? {
        stage(repo, &attrs, ix, d.path())?;
    }
    Ok(())
}

pub fn add(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &["A|all", "u|update", "f|force", "n|dry-run", "v|verbose", "N|intent-to-add", "chmod=", "sparse"],
    )?;
    let repo = cx.repo()?;
    let args = o.paths();
    if args.is_empty() && !o.has("A") && !o.has("u") {
        return Err(Error::with_code(0, "Nothing specified, nothing added."));
    }
    let spec = Pathspec::parse(repo, &args)?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let attrs = Attrs::new(repo)?;
    let mut changes: Vec<Vec<u8>> = diff_files(repo, &ix, &spec.filter())?.iter().map(|d| d.path().to_vec()).collect();
    if !o.has("u") {
        let (un, _) = untracked(repo, &ix, Untracked::All, false)?;
        changes.extend(un.into_iter().filter(|p| {
            let t = p.strip_suffix(b"/").unwrap_or(p);
            spec.matches(t)
        }));
        // Literal paths may name ignored files.
        let ig = Ignore::new(repo)?;
        let mut blocked = Vec::new();
        for a in &args {
            let p = path_arg(repo, a);
            let Ok(m) = std::fs::symlink_metadata(repo.wt_path(&p)?) else { continue };
            if p.is_empty() || ix.contains(&p) || !ig.is_ignored(&p, m.is_dir()) {
                continue;
            }
            let mut under = p.clone();
            under.push(b'/');
            if m.is_dir() && !ix.under(&under).is_empty() && !o.has("f") {
                continue;
            }
            if !o.has("f") {
                blocked.push(a.clone());
            } else if m.is_dir() {
                walk_files(repo, &p, &mut changes)?;
            } else {
                changes.push(p);
            }
        }
        if !blocked.is_empty() {
            eprintln!("The following paths are ignored by one of your .gitignore files:");
            for b in &blocked {
                eprintln!("{}", b);
            }
            eprintln!("hint: Use -f if you really want to add them.");
            return Err(Error::exit(1));
        }
    }
    // Every literal argument must match something.
    let mut known: Vec<Vec<u8>> = ix.entries.iter().map(|e| e.path.clone()).collect();
    known.extend(changes.iter().cloned());
    for (a, p) in args.iter().zip(args.iter().map(|a| path_arg(repo, a))) {
        let exists = std::fs::symlink_metadata(repo.wt_path(&p)?).is_ok();
        if !exists && spec.unmatched(std::slice::from_ref(a), &known).is_some() && Pathspec::parse(repo, std::slice::from_ref(a))?.unmatched(std::slice::from_ref(a), &known).is_some() {
            bail!("pathspec '{}' did not match any files", a);
        }
    }
    changes.sort();
    changes.dedup();
    let mut report = String::new();
    for p in &changes {
        let t = p.strip_suffix(b"/").unwrap_or(p);
        let gone = std::fs::symlink_metadata(repo.wt_path(t)?).is_err();
        if o.has("n") || o.has("v") {
            report.push_str(&format!("{} '{}'\n", if gone { "remove" } else { "add" }, String::from_utf8_lossy(t)));
        }
        if o.has("n") {
            continue;
        }
        if o.has("N") && !ix.contains(t) {
            let full = repo.wt_path(t)?;
            let m = std::fs::symlink_metadata(&full)?;
            let (mode, _) = hash_file(repo, &attrs, t, &full, &m, false)?;
            let empty = repo.odb.write(Kind::Blob, b"")?;
            let mut e = Entry::new(t, mode, empty, 0);
            e.intent_to_add = true;
            ix.add(e);
        } else {
            stage(repo, &attrs, &mut ix, t)?;
        }
    }
    if let Some(m) = o.get("chmod") {
        let mode = match m {
            "+x" => MODE_EXEC,
            "-x" => MODE_FILE,
            _ => bail!("--chmod param '{}' must be either -x or +x", m),
        };
        let hits: Vec<Vec<u8>> = ix.entries.iter().filter(|e| e.stage == 0 && spec.matches(&e.path)).map(|e| e.path.clone()).collect();
        for p in hits {
            ix.invalidate(&p);
            if let Some(e) = ix.get_mut(&p, 0) {
                e.mode = mode;
            }
        }
    }
    if !o.has("n") {
        ix.save(&repo.index_path())?;
    }
    cx.print(&report)?;
    Ok(0)
}

fn walk_files(repo: &Repo, dir: &[u8], out: &mut Vec<Vec<u8>>) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    for e in std::fs::read_dir(repo.wt_path(dir)?)?.flatten() {
        let mut p = dir.to_vec();
        p.push(b'/');
        p.extend_from_slice(e.file_name().as_bytes());
        if e.file_type()?.is_dir() {
            if e.file_name() != ".git" {
                walk_files(repo, &p, out)?;
            }
        } else {
            out.push(p);
        }
    }
    Ok(())
}

pub fn rm(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["cached", "f|force", "r", "n|dry-run", "q|quiet", "ignore-unmatch"])?;
    let repo = cx.repo()?;
    let args = o.paths();
    if args.is_empty() {
        bail!("No pathspec was given. Which files should I remove?");
    }
    let spec = Pathspec::parse(repo, &args)?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let mut hits: Vec<Vec<u8>> = ix.entries.iter().filter(|e| spec.matches(&e.path)).map(|e| e.path.clone()).collect();
    hits.dedup();
    if let (Some(a), false) = (spec.unmatched(&args, &hits), o.has("ignore-unmatch")) {
        bail!("pathspec '{}' did not match any files", a);
    }
    if !o.has("r") {
        for a in &args {
            let p = path_arg(repo, a);
            if !hits.contains(&p) && hits.iter().any(|h| h.starts_with(&p)) && !crate::wt::wildmatch::has_glob(a.as_bytes()) {
                bail!("not removing '{}' recursively without -r", a);
            }
        }
    }
    if !o.has("f") {
        let head = match repo.refs.head_id()? {
            Some(h) => Some(repo.odb.commit(&h)?.tree),
            None => None,
        };
        let f = spec.filter();
        let staged: Vec<Vec<u8>> = crate::wt::status::diff_index(repo, head.as_ref(), &ix, &f)?
            .iter().filter(|d| !d.unmerged).map(|d| d.path().to_vec()).collect();
        let local: Vec<Vec<u8>> = diff_files(repo, &ix, &f)?
            .iter().filter(|d| !d.unmerged && d.new.is_some()).map(|d| d.path().to_vec()).collect();
        let both: Vec<_> = staged.iter().filter(|p| local.contains(p)).collect();
        let mut msg = String::new();
        if !both.is_empty() {
            msg.push_str("the following file has staged content different from both the\nfile and the HEAD:\n");
            both.iter().for_each(|p| msg.push_str(&format!("    {}\n", quote_path(p))));
        } else if !o.has("cached") {
            for (v, what) in [(&staged, "changes staged in the index"), (&local, "local modifications")] {
                let v: Vec<_> = v.iter().filter(|p| hits.contains(p)).collect();
                if !v.is_empty() {
                    msg.push_str(&format!("the following file has {}:\n", what));
                    v.iter().for_each(|p| msg.push_str(&format!("    {}\n", quote_path(p))));
                }
            }
        }
        if !msg.is_empty() {
            return Err(Error::with_code(1, msg.trim_end().to_string()));
        }
    }
    let mut report = String::new();
    for p in &hits {
        report.push_str(&format!("rm '{}'\n", String::from_utf8_lossy(p)));
        if o.has("n") {
            continue;
        }
        if !o.has("cached") {
            remove_path(repo, p)?;
        }
        ix.remove(p);
    }
    if !o.has("n") {
        ix.save(&repo.index_path())?;
    }
    if !o.has("q") {
        cx.print(&report)?;
    }
    Ok(0)
}

pub fn mv(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["f|force", "n|dry-run", "k", "v|verbose"])?;
    let repo = cx.repo()?;
    let args = o.paths();
    let Some((dst, srcs)) = args.split_last().filter(|x| !x.1.is_empty()) else {
        return Err(Error::with_code(129, "usage: cairn mv <source>... <destination>"));
    };
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let dpath = path_arg(repo, dst);
    let into = dpath.is_empty() || repo.wt_path(&dpath)?.is_dir();
    if srcs.len() > 1 && !into {
        bail!("destination '{}' is not a directory", dst);
    }
    let mut report = String::new();
    for s in srcs {
        let sp = path_arg(repo, s);
        let full = repo.wt_path(&sp)?;
        if std::fs::symlink_metadata(&full).is_err() {
            bail!("bad source, source={}, destination={}", s, dst);
        }
        let mut target = dpath.clone();
        if into {
            if !target.is_empty() {
                target.push(b'/');
            }
            target.extend_from_slice(sp.rsplit(|&c| c == b'/').next().unwrap_or(&sp));
        }
        let tfull = repo.wt_path(&target)?;
        if std::fs::symlink_metadata(&tfull).is_ok() && !o.has("f") {
            bail!("destination exists, source={}, destination={}", s, String::from_utf8_lossy(&target));
        }
        let mut under = sp.clone();
        under.push(b'/');
        let moved: Vec<(Vec<u8>, Entry)> = ix
            .entries
            .iter()
            .filter(|e| e.stage == 0 && (e.path == sp || e.path.starts_with(&under)))
            .map(|e| {
                let mut n = target.clone();
                n.extend_from_slice(&e.path[sp.len()..]);
                (n, e.clone())
            })
            .collect();
        if moved.is_empty() {
            bail!("not under version control, source={}, destination={}", s, String::from_utf8_lossy(&target));
        }
        report.push_str(&format!("Renaming {} to {}\n", s, String::from_utf8_lossy(&target)));
        if o.has("n") {
            continue;
        }
        std::fs::rename(&full, &tfull).map_err(|e| crate::err!("renaming '{}' failed: {}", s, e))?;
        for (n, mut e) in moved {
            ix.remove(&e.path);
            e.path = n;
            ix.add(e);
        }
    }
    if !o.has("n") {
        ix.save(&repo.index_path())?;
    }
    if o.has("v") || o.has("n") {
        cx.print(&report)?;
    }
    Ok(0)
}

pub fn clean(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["f|force", "n|dry-run", "d", "x", "X", "q|quiet"])?;
    let repo = cx.repo()?;
    if !o.has("f") && !o.has("n") {
        bail!("clean.requireForce is true and -f not given: refusing to clean");
    }
    let ix = Index::load(&repo.index_path(), repo.algo)?;
    let spec = Pathspec::parse(repo, &o.paths())?;
    let (un, ig) = untracked(repo, &ix, Untracked::Normal, o.has("x") || o.has("X"))?;
    let mut v = if o.has("X") { vec![] } else { un };
    if o.has("x") || o.has("X") {
        v.extend(ig);
    }
    let mut lines = Vec::new();
    for p in v {
        let dir = p.ends_with(b"/");
        let t = p.strip_suffix(b"/").unwrap_or(&p);
        if (dir && !o.has("d")) || !spec.matches(t) {
            continue;
        }
        let show = quote_path(&p);
        if o.has("n") {
            lines.push(format!("Would remove {}", show));
            continue;
        }
        let full = repo.wt_path(t)?;
        if dir {
            if full.join(".git").exists() {
                continue;
            }
            crate::fsx::remove_tree(&full)?;
        } else {
            crate::fsx::remove(&full)?;
        }
        lines.push(format!("Removing {}", show));
    }
    if !o.has("q") {
        for l in lines {
            say!(cx, "{}", l);
        }
    }
    Ok(0)
}
