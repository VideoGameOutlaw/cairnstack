//! receive-pack: the server side of push.

use super::pkt::{self, Pkt};
use crate::bail;
use crate::error::Result;
use crate::hash::Oid;
use crate::odb::indexpack;
use crate::refs::Update;
use crate::repo::Repo;
use crate::walk::History;
use std::io::{Read, Write};

pub fn advertise(repo: &Repo, w: &mut dyn Write) -> Result<()> {
    let caps = format!(
        "report-status delete-refs ofs-delta atomic quiet object-format={} agent=cairn/{}",
        repo.algo.name(),
        env!("CARGO_PKG_VERSION")
    );
    let refs = repo.refs.list("refs/")?;
    if refs.is_empty() {
        pkt::write(w, format!("{} capabilities^{{}}\0{}\n", repo.algo.zero(), caps).as_bytes())?;
    }
    for (i, (n, o)) in refs.iter().enumerate() {
        let tail = if i == 0 { format!("\0{}", caps) } else { String::new() };
        pkt::write(w, format!("{} {}{}\n", o, n, tail).as_bytes())?;
    }
    pkt::flush(w)
}

struct Cmd {
    old: Oid,
    new: Oid,
    name: String,
    err: Option<String>,
}

pub fn serve(repo: &Repo, r: &mut dyn Read, w: &mut dyn Write) -> Result<()> {
    let mut cmds: Vec<Cmd> = Vec::new();
    let mut caps = String::new();
    loop {
        match pkt::read(r)? {
            Pkt::Eof if cmds.is_empty() => return Ok(()),
            Pkt::Flush => break,
            Pkt::Data(d) => {
                let t = String::from_utf8_lossy(&d).into_owned();
                let (line, c) = t.split_once('\0').unwrap_or((&t, ""));
                if !c.is_empty() {
                    caps = c.trim().to_string();
                }
                if line.starts_with("shallow ") {
                    bail!("pushes from shallow repositories are not supported");
                }
                let mut it = line.trim_end().splitn(3, ' ');
                let (a, b, n) = (it.next(), it.next(), it.next());
                let (Some(a), Some(b), Some(n)) = (a, b, n) else { bail!("protocol error: malformed command") };
                cmds.push(Cmd { old: Oid::parse_or_err(a)?, new: Oid::parse_or_err(b)?, name: n.into(), err: None });
            }
            _ => bail!("the remote end hung up unexpectedly"),
        }
    }
    if cmds.is_empty() {
        return Ok(());
    }
    let mut unpack = "ok".to_string();
    if cmds.iter().any(|c| !c.new.is_zero()) {
        if let Err(e) = unpack_objects(repo, r, &cmds) {
            unpack = e.msg.replace('\n', " ");
        }
    }
    for c in &mut cmds {
        if unpack != "ok" {
            c.err = Some("unpacker error".into());
        } else if let Err(e) = check(repo, c) {
            c.err = Some(e.msg);
        }
    }
    let atomic = caps.split(' ').any(|c| c == "atomic");
    if atomic && cmds.iter().any(|c| c.err.is_some()) {
        cmds.iter_mut().filter(|c| c.err.is_none()).for_each(|c| c.err = Some("atomic push failure".into()));
    }
    let who = repo.committer().map(|i| i.format()).unwrap_or_else(|_| format!("cairn <cairn@localhost> {} +0000", crate::date::now()));
    let up = |c: &Cmd| Update {
        name: c.name.clone(),
        new: (!c.new.is_zero()).then_some(crate::refs::RefVal::Id(c.new)),
        expect: Some((!c.old.is_zero()).then_some(c.old)),
        log: Some((who.clone(), "push".into())),
    };
    if atomic {
        let v: Vec<Update> = cmds.iter().filter(|c| c.err.is_none()).map(up).collect();
        if let Err(e) = repo.refs.transaction(v) {
            cmds.iter_mut().for_each(|c| c.err = Some(e.msg.clone()));
        }
    } else {
        for c in cmds.iter_mut().filter(|c| c.err.is_none()) {
            if let Err(e) = repo.refs.transaction(vec![up(c)]) {
                c.err = Some(e.msg);
            }
        }
    }
    if caps.split(' ').any(|c| c == "report-status") {
        pkt::line(w, &format!("unpack {}", unpack))?;
        for c in &cmds {
            match &c.err {
                None => pkt::line(w, &format!("ok {}", c.name))?,
                Some(e) => pkt::line(w, &format!("ng {} {}", c.name, e.lines().next().unwrap_or("failed")))?,
            }
        }
        pkt::flush(w)?;
    }
    Ok(())
}

fn unpack_objects(repo: &Repo, r: &mut dyn Read, cmds: &[Cmd]) -> Result<()> {
    let mut data = Vec::new();
    r.read_to_end(&mut data)?;
    let mut x = indexpack::index(&repo.odb, data, true)?;
    // Refuse content that can never be checked out safely.
    let known: Vec<Oid> = repo.refs.list("refs/")?.into_iter().map(|x| x.1).collect();
    if !x.entries.is_empty() {
        indexpack::store(&repo.odb, &x.data, &x.sum, &mut x.entries, None)?;
    }
    let tips: Vec<Oid> = cmds.iter().filter(|c| !c.new.is_zero()).map(|c| c.new).collect();
    super::client::check_connected(repo, &tips, &known)
}

fn check(repo: &Repo, c: &Cmd) -> Result<()> {
    if !c.name.starts_with("refs/") || !crate::refs::valid_name(&c.name) {
        bail!("funny refname");
    }
    if !repo.is_bare() && repo.refs.head_branch()?.as_deref() == Some(&c.name) {
        match repo.config.get("receive.denycurrentbranch") {
            Some("ignore" | "warn" | "false") => {}
            _ => bail!("branch is currently checked out"),
        }
    }
    if c.new.is_zero() && repo.config.get_bool("receive.denydeletes") == Some(true) {
        bail!("deletion prohibited");
    }
    if c.name.starts_with("refs/heads/") && !c.new.is_zero() {
        if repo.odb.header(&c.new)?.0 != crate::object::Kind::Commit {
            bail!("branch must point at a commit");
        }
        if !c.old.is_zero()
            && repo.config.get_bool("receive.denynonfastforwards") == Some(true)
            && !History::new(repo).is_ancestor(&c.old, &c.new)?
        {
            bail!("non-fast-forward");
        }
    }
    Ok(())
}
