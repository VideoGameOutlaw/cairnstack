//! bisect: find the commit that introduced a change by halving history.

use super::{Cx, Opts};
use crate::bail;
use crate::error::Result;
use crate::fsx;
use crate::hash::Oid;
use crate::refs::Update;
use crate::repo::Repo;
use crate::say;
use crate::walk::RevWalk;
use std::collections::{HashMap, HashSet};

pub fn bisect(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let Some(sub) = argv.first() else { bail!("usage: cairn bisect [start|bad|good|skip|reset|run|log]") };
    let o = Opts::parse(&argv[1..], &["no-checkout"])?;
    let repo = cx.repo()?;
    let log = repo.git_dir.join("BISECT_LOG");
    let start = repo.git_dir.join("BISECT_START");
    match sub.as_str() {
        "start" => {
            let b = match repo.refs.head_branch()? {
                Some(b) => crate::rev::short_ref(&b).to_string(),
                None => crate::rev::parse_commit(repo, "HEAD")?.hex(),
            };
            if !start.exists() {
                fsx::write_file(&start, format!("{}\n", b).as_bytes())?;
            }
            clear(repo)?;
            fsx::write_file(&log, b"git bisect start\n")?;
            fsx::write_file(&repo.git_dir.join("BISECT_TERMS"), b"bad\ngood\n")?;
            for (i, a) in o.args.iter().enumerate() {
                mark(repo, if i == 0 { "bad" } else { "good" }, a)?;
            }
            next(cx)
        }
        "bad" | "new" | "good" | "old" | "skip" => {
            if !start.exists() {
                bail!("You need to start by \"git bisect start\"");
            }
            let kind = match sub.as_str() {
                "bad" | "new" => "bad",
                "skip" => "skip",
                _ => "good",
            };
            let args = if o.args.is_empty() { vec!["HEAD".to_string()] } else { o.args.clone() };
            for a in &args {
                mark(repo, kind, a)?;
            }
            next(cx)
        }
        "reset" => {
            let Some(d) = fsx::read_opt(&start)? else {
                say!(cx, "We are not bisecting.");
                return Ok(0);
            };
            let back = o.args.first().cloned().unwrap_or_else(|| String::from_utf8_lossy(&d).trim().to_string());
            super::branch::checkout(cx, &["-q".into(), back])?;
            let repo = cx.repo()?;
            clear(repo)?;
            for f in ["BISECT_LOG", "BISECT_START", "BISECT_TERMS", "BISECT_EXPECTED_REV"] {
                fsx::remove_if(&repo.git_dir.join(f))?;
            }
            Ok(0)
        }
        "log" => {
            let d = fsx::read_opt(&log)?.unwrap_or_default();
            cx.write(&d)?;
            Ok(0)
        }
        "run" => loop {
            let repo = cx.repo()?;
            let st = std::process::Command::new(&o.args[0]).args(&o.args[1..]).current_dir(repo.wt()?).status()?;
            let kind = match st.code() {
                Some(0) => "good",
                Some(125) => "skip",
                Some(1..=127) => "bad",
                _ => bail!("bisect run failed: exit code {:?}", st.code()),
            };
            let head = crate::rev::parse_commit(repo, "HEAD")?;
            mark(repo, kind, &head.hex())?;
            if next(cx)? == 10 {
                return Ok(0);
            }
        },
        s => bail!("unknown bisect subcommand: {}", s),
    }
}

fn clear(repo: &Repo) -> Result<()> {
    let ups: Vec<Update> = repo.refs.list("refs/bisect/")?.into_iter().map(|(n, o)| Update::delete(&n, Some(o))).collect();
    if !ups.is_empty() {
        repo.refs.transaction(ups)?;
    }
    Ok(())
}

fn mark(repo: &Repo, kind: &str, rev: &str) -> Result<()> {
    let id = crate::rev::parse_commit(repo, rev)?;
    let name = if kind == "bad" { "refs/bisect/bad".to_string() } else { format!("refs/bisect/{}-{}", kind, id) };
    repo.refs.transaction(vec![Update::set(&name, id, None, None)])?;
    let s = repo.odb.commit(&id)?.subject();
    fsx::append(&repo.git_dir.join("BISECT_LOG"), format!("# {}: [{}] {}\ngit bisect {} {}\n", kind, id, s, kind, id).as_bytes())
}

/// Check out the next commit to test. Returns 10 when the answer is known.
fn next(cx: &mut Cx) -> Result<i32> {
    let repo = cx.repo()?;
    let refs = repo.refs.list("refs/bisect/")?;
    let bad = refs.iter().find(|r| r.0 == "refs/bisect/bad").map(|r| r.1);
    let pick = |p: &str| -> Vec<Oid> { refs.iter().filter(|r| r.0.starts_with(p)).map(|r| r.1).collect() };
    let good = pick("refs/bisect/good-");
    let skip: HashSet<Oid> = pick("refs/bisect/skip-").into_iter().collect();
    let (Some(bad), false) = (bad, good.is_empty()) else {
        say!(cx, "status: waiting for {}", if bad.is_none() { "both good and bad commits" } else { "good commit(s), bad commit known" });
        return Ok(0);
    };
    let h = crate::walk::History::new(repo);
    for g in &good {
        if !h.is_ancestor(g, &bad)? {
            bail!("Some good revs are not ancestors of the bad rev.\ngit bisect cannot work properly in this case.");
        }
    }
    let mut w = RevWalk::new(repo);
    w.push(bad);
    good.iter().for_each(|g| w.hide(*g));
    let list = w.run()?;
    // Weight of each commit: how many candidates it reaches.
    let set: HashSet<Oid> = list.iter().copied().collect();
    let n = list.len();
    let mut best: Option<(usize, Oid)> = None;
    let mut memo: HashMap<Oid, usize> = HashMap::new();
    for c in list.iter().rev() {
        let ps: Vec<Oid> = w.hist.info(c)?.parents.iter().filter(|p| set.contains(p)).copied().collect();
        let weight = match &ps[..] {
            [] => 1,
            [p] if memo.contains_key(p) => memo[p] + 1,
            _ => {
                let mut seen = HashSet::from([*c]);
                let mut st = vec![*c];
                while let Some(x) = st.pop() {
                    st.extend(w.hist.info(&x)?.parents.iter().filter(|p| set.contains(p) && seen.insert(**p)));
                }
                seen.len()
            }
        };
        memo.insert(*c, weight);
        let score = weight.min(n - weight);
        if !skip.contains(c) && *c != bad && best.is_none_or(|b| score > b.0) {
            best = Some((score, *c));
        }
    }
    if n == 1 {
        let c = repo.odb.commit(&bad)?;
        say!(cx, "{} is the first bad commit", bad);
        say!(cx, "{}", c.subject());
        return Ok(10);
    }
    let Some((_, c)) = best else {
        say!(cx, "There are only 'skip'ped commits left to test.");
        return Ok(2);
    };
    let left = n / 2;
    let steps = (n as f64).log2().floor() as usize;
    say!(cx, "Bisecting: {} revision{} left to test after this (roughly {} step{})", left, if left == 1 { "" } else { "s" }, steps, if steps == 1 { "" } else { "s" });
    let repo = cx.repo()?;
    fsx::write_file(&repo.git_dir.join("BISECT_EXPECTED_REV"), format!("{}\n", c).as_bytes())?;
    super::branch::move_to(repo, c, None, &c.hex(), false)?;
    let s = repo.odb.commit(&c)?.subject();
    say!(cx, "[{}] {}", c, s);
    Ok(0)
}
