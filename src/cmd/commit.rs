//! commit.

use super::{run_hook, Cx, Opts, Pathspec};
use crate::bail;
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::Oid;
use crate::index::Index;
use crate::object::{Commit, Ident, Kind};
use crate::refs::Update;
use crate::repo::Repo;
use crate::say;
use crate::wt::status::refresh;

/// Strip trailing whitespace, collapse blank lines, optionally drop comments.
pub fn cleanup(msg: &str, comments: bool) -> String {
    let mut out: Vec<&str> = Vec::new();
    for l in msg.lines() {
        if comments && l.starts_with('#') {
            continue;
        }
        let t = l.trim_end();
        if t.is_empty() && out.last().is_none_or(|p| p.is_empty()) {
            continue;
        }
        out.push(t);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        String::new()
    } else {
        format!("{}\n", out.join("\n"))
    }
}

/// Create a commit object.
pub fn write_commit(repo: &Repo, tree: Oid, parents: Vec<Oid>, author: &Ident, committer: &Ident, msg: &[u8]) -> Result<Oid> {
    let c = Commit {
        tree,
        parents,
        author: author.format().into_bytes(),
        committer: committer.format().into_bytes(),
        extra: vec![],
        message: msg.to_vec(),
    };
    repo.odb.write(Kind::Commit, &c.serialize())
}

/// Move HEAD (or its branch) to a commit, checking it has not moved meanwhile.
pub fn advance_head(repo: &Repo, old: Option<Oid>, new: Oid, msg: &str) -> Result<()> {
    let who = repo.committer()?.format();
    repo.refs.update(Update::set("HEAD", new, Some(old), Some((who, msg.into()))))
}

/// Files describing an operation in progress that a commit concludes.
pub fn clear_merge_state(repo: &Repo) -> Result<()> {
    for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "CHERRY_PICK_HEAD", "REVERT_HEAD", "SQUASH_MSG", "AUTO_MERGE"] {
        fsx::remove_if(&repo.git_dir.join(f))?;
    }
    Ok(())
}

/// Open the editor on a message and return the cleaned result.
pub fn edit_message(repo: &Repo, initial: &str) -> Result<String> {
    let p = repo.git_dir.join("COMMIT_EDITMSG");
    let hint = "\n# Please enter the commit message for your changes. Lines starting\n# with '#' will be ignored, and an empty message aborts the commit.\n";
    fsx::write_file(&p, format!("{}{}", initial, hint).as_bytes())?;
    super::edit_file(repo, &p)?;
    Ok(cleanup(&String::from_utf8_lossy(&fsx::read(&p)?), true))
}

pub fn read_heads(repo: &Repo, file: &str) -> Result<Vec<Oid>> {
    let d = fsx::read_opt(&repo.git_dir.join(file))?.unwrap_or_default();
    Ok(d.split(|&c| c == b'\n').filter_map(Oid::parse).collect())
}

pub fn commit(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(
        argv,
        &[
            "m|message=", "F|file=", "a|all", "amend", "allow-empty", "allow-empty-message", "no-edit", "e|edit", "q|quiet",
            "author=", "date=", "fixup=", "squash=", "C|reuse-message=", "reset-author", "n|no-verify", "cleanup=",
            "s|signoff", "o|only", "i|include", "no-gpg-sign", "trailer=",
        ],
    )?;
    let repo = cx.repo()?;
    repo.wt()?;
    let mut ix = Index::load(&repo.index_path(), repo.algo)?;
    let head = repo.refs.head_id()?;
    let merge_heads = read_heads(repo, "MERGE_HEAD")?;
    let picking = read_heads(repo, "CHERRY_PICK_HEAD")?.first().copied();
    let paths = o.paths();
    let spec = Pathspec::parse(repo, &paths)?;
    let mut full: Option<Index> = None;
    if o.has("a") {
        super::add::stage_tracked(repo, &mut ix, &Pathspec::default())?;
    } else if !paths.is_empty() {
        if !merge_heads.is_empty() && !o.has("i") {
            bail!("cannot do a partial commit during a merge.");
        }
        let known: Vec<Vec<u8>> = ix.entries.iter().map(|e| e.path.clone()).collect();
        if let Some(a) = spec.unmatched(&paths, &known) {
            return Err(Error::with_code(1, format!("pathspec '{}' did not match any file(s) known to git", a)));
        }
        if o.has("i") {
            super::add::stage_tracked(repo, &mut ix, &spec)?;
        } else {
            // Commit only the named paths on top of HEAD; keep the rest staged.
            let mut real = ix.clone();
            super::add::stage_tracked(repo, &mut real, &spec)?;
            let mut only = Index::new(repo.algo);
            only.read_tree(&repo.odb, super::status::head_tree(repo)?.as_ref())?;
            let gone: Vec<Vec<u8>> = only.entries.iter().filter(|e| spec.matches(&e.path) && real.get(&e.path, 0).is_none()).map(|e| e.path.clone()).collect();
            gone.iter().for_each(|p| {
                only.remove(p);
            });
            for e in real.entries.iter().filter(|e| e.stage == 0 && spec.matches(&e.path)) {
                only.add(e.clone());
            }
            full = Some(real);
            ix = only;
        }
    }
    if !ix.unmerged().is_empty() {
        let mut s = String::from("Committing is not possible because you have unmerged files.\n");
        for p in ix.unmerged() {
            s.push_str(&format!("U\t{}\n", String::from_utf8_lossy(&p)));
        }
        s.push_str("Exiting because of an unresolved conflict.");
        return Err(Error::new(s));
    }
    if !o.has("n") && !run_hook(repo, "pre-commit", &[])? {
        return Err(Error::exit(1));
    }
    refresh(repo, &mut ix)?;
    let tree = ix.write_tree(&repo.odb)?;
    let amending = if o.has("amend") {
        let Some(h) = head else { bail!("You have nothing to amend.") };
        if !merge_heads.is_empty() {
            bail!("You are in the middle of a merge -- cannot amend.");
        }
        Some(repo.odb.commit(&h)?)
    } else {
        None
    };
    let mut parents = match &amending {
        Some(c) => c.parents.clone(),
        None => head.into_iter().collect(),
    };
    parents.extend(&merge_heads);
    // A commit that changes nothing is refused unless it concludes a merge.
    let base = match parents.first() {
        Some(p) => Some(repo.odb.commit(p)?.tree),
        None => None,
    };
    let unchanged = base == Some(tree) || (base.is_none() && ix.entries.is_empty());
    if unchanged && merge_heads.is_empty() && !o.has("allow-empty") && amending.is_none() {
        if picking.is_some() {
            return Err(Error::with_code(1, "The previous cherry-pick is now empty, possibly due to conflict resolution."));
        }
        ix.save(&repo.index_path())?;
        return super::status::nothing(cx);
    }
    let msg = message(repo, &o, amending.as_ref(), picking)?;
    if msg.is_empty() && !o.has("allow-empty-message") {
        eprintln!("Aborting commit due to empty commit message.");
        return Err(Error::exit(1));
    }
    let committer = repo.committer()?;
    let author = author(repo, &o, amending.as_ref(), picking)?;
    let mut c = Commit {
        tree,
        parents,
        author: author.format().into_bytes(),
        committer: committer.format().into_bytes(),
        extra: vec![],
        message: msg.into_bytes(),
    };
    if !c.message.is_ascii() && std::str::from_utf8(&c.message).is_err() {
        c.extra = b"encoding ISO-8859-1\n".to_vec();
    }
    let id = repo.odb.write(Kind::Commit, &c.serialize())?;
    let kind = if amending.is_some() {
        " (amend)"
    } else if head.is_none() {
        " (initial)"
    } else if !merge_heads.is_empty() {
        " (merge)"
    } else if picking.is_some() {
        " (cherry-pick)"
    } else {
        ""
    };
    // Objects, then index, then the ref: a crash at any point loses nothing.
    full.as_mut().unwrap_or(&mut ix).save(&repo.index_path())?;
    advance_head(repo, head, id, &format!("commit{}: {}", kind, c.subject()))?;
    clear_merge_state(repo)?;
    run_hook(repo, "post-commit", &[])?;
    if !o.has("q") {
        let b = repo.refs.head_branch()?.map_or("detached HEAD".to_string(), |b| crate::rev::short_ref(&b).to_string());
        let root = if head.is_none() { " (root-commit)" } else { "" };
        let (ab, subj) = (repo.abbrev(&id), c.subject());
        let summary = super::difft::summary_line(repo, base.as_ref(), &tree)?;
        say!(cx, "[{}{} {}] {}", b, root, ab, subj);
        cx.print(&summary)?;
    }
    Ok(0)
}

fn message(repo: &Repo, o: &Opts, amending: Option<&Commit>, picking: Option<Oid>) -> Result<String> {
    let commit_of = |s: &str| -> Result<Commit> { repo.odb.commit(&crate::rev::parse_commit(repo, s)?) };
    let mut text = String::new();
    let mut given = true;
    if o.has("m") {
        text = o.all("m").iter().map(|m| format!("{}\n", m.trim_end_matches('\n'))).collect::<Vec<_>>().join("\n");
    } else if let Some(f) = o.get("F") {
        text = if f == "-" {
            std::io::read_to_string(std::io::stdin())?
        } else {
            String::from_utf8_lossy(&fsx::read(std::path::Path::new(f))?).into_owned()
        };
    } else if let Some(c) = o.get("C") {
        text = String::from_utf8_lossy(&commit_of(c)?.message).into_owned();
    } else if let Some(c) = amending {
        text = String::from_utf8_lossy(&c.message).into_owned();
        given = o.has("no-edit");
    } else if let Some(m) = fsx::read_opt(&repo.git_dir.join("MERGE_MSG"))? {
        text = String::from_utf8_lossy(&m).into_owned();
        given = o.has("no-edit") || std::env::var("GIT_EDITOR").is_err();
    } else if let Some(c) = picking {
        text = String::from_utf8_lossy(&repo.odb.commit(&c)?.message).into_owned();
    } else {
        given = false;
    }
    for (flag, word) in [("fixup", "fixup!"), ("squash", "squash!")] {
        if let Some(c) = o.get(flag) {
            let c = c.strip_prefix("amend:").unwrap_or(c);
            let head = format!("{} {}\n", word, commit_of(c)?.subject());
            text = if text.is_empty() { head } else { format!("{}\n{}", head, text) };
            given = true;
        }
    }
    if o.has("s") {
        let id = repo.committer()?;
        let line = format!("Signed-off-by: {} <{}>", id.name, id.mail);
        if !text.contains(&line) {
            text = format!("{}\n{}{}\n", text.trim_end(), if text.contains("\nSigned-off-by: ") { "" } else { "\n" }, line);
        }
    }
    if !given || o.has("e") {
        return edit_message(repo, &text);
    }
    Ok(match o.get("cleanup") {
        Some("verbatim") => text,
        // MERGE_MSG carries commented conflict lists.
        _ => cleanup(&text, !o.has("m") && !o.has("F") && amending.is_none() && !o.has("C")),
    })
}

fn author(repo: &Repo, o: &Opts, amending: Option<&Commit>, picking: Option<Oid>) -> Result<Ident> {
    let mut a = match (amending, picking) {
        (Some(c), _) if !o.has("reset-author") => Ident::parse(&c.author),
        (_, Some(p)) if !o.has("reset-author") => Ident::parse(&repo.odb.commit(&p)?.author),
        _ => match o.get("C") {
            Some(c) => Ident::parse(&repo.odb.commit(&crate::rev::parse_commit(repo, c)?)?.author),
            None => repo.author()?,
        },
    };
    if let Some(s) = o.get("author") {
        let id = Ident::parse(s.as_bytes());
        if id.mail.is_empty() {
            bail!("--author '{}' is not 'Name <email>'", s);
        }
        a.name = id.name;
        a.mail = id.mail;
    }
    if let Some(d) = o.get("date") {
        let Some((t, z)) = crate::date::parse(d) else { bail!("invalid date format: {}", d) };
        a.time = t;
        a.tz = z;
    }
    Ok(a)
}
