//! Pushing: the client side of receive-pack.

use super::client::{locate, spawn, Location};
use super::pkt::{self, Pkt};
use crate::bail;
use crate::error::Result;
use crate::hash::Oid;
use crate::objects::{collect, Request};
use crate::odb::packer::{self, PackOpts};
use crate::repo::Repo;
use crate::walk::History;
use std::io::{Read, Write};

/// One requested ref update.
#[derive(Clone, Debug)]
pub struct Cmd {
    pub name: String,
    /// None deletes.
    pub new: Option<Oid>,
    pub force: bool,
}

/// What happened to a ref: old value, and an error if it was rejected.
pub struct Report {
    pub cmd: Cmd,
    pub old: Option<Oid>,
    pub err: Option<String>,
}

/// Make a relative path URL independent of the current directory.
pub fn absolute(repo: &Repo, url: &str) -> String {
    if url.contains("://") || url.starts_with('/') {
        return url.to_string();
    }
    let base = repo.work_tree.as_deref().unwrap_or(&repo.git_dir);
    base.join(url).to_string_lossy().into_owned()
}

fn parse_refs(r: &mut dyn Read) -> Result<(Vec<(String, Oid)>, String)> {
    let (mut refs, mut caps) = (Vec::new(), String::new());
    loop {
        match pkt::read(r)? {
            Pkt::Flush if refs.is_empty() && caps.is_empty() => {
                // Either the end of an HTTP service header or an empty list.
                continue;
            }
            Pkt::Flush => return Ok((refs, caps)),
            Pkt::Data(d) => {
                let t = String::from_utf8_lossy(&d).into_owned();
                if t.starts_with("# service=") || t.starts_with("version ") {
                    continue;
                }
                let (l, c) = t.split_once('\0').unwrap_or((&t, ""));
                if !c.is_empty() {
                    caps = c.trim().to_string();
                }
                if let Some((o, n)) = l.trim_end().split_once(' ') {
                    if n != "capabilities^{}" && !n.ends_with("^{}") {
                        refs.push((n.to_string(), Oid::parse_or_err(o)?));
                    }
                }
            }
            _ => bail!("the remote end hung up unexpectedly"),
        }
    }
}

/// Plan against the advertised refs, then transfer. `plan` maps remote refs to
/// the wanted updates.
pub fn push(
    repo: &Repo,
    url: &str,
    receive_pack: Option<&str>,
    atomic: bool,
    plan: &dyn Fn(&[(String, Oid)]) -> Result<Vec<Cmd>>,
) -> Result<Vec<Report>> {
    match locate(url)? {
        Location::Path(p) => {
            let mut ch = spawn("receive-pack", &p, receive_pack, false)?;
            let (Some(o), Some(mut w)) = (ch.stdout.take(), ch.stdin.take()) else { bail!("no pipes to child") };
            let mut r = std::io::BufReader::new(o);
            let res = (|| {
                let (refs, caps) = parse_refs(&mut r)?;
                let (reports, body) = prepare(repo, &refs, &caps, atomic, plan)?;
                match body {
                    Some(b) => {
                        w.write_all(&b)?;
                        drop(w);
                        read_report(&mut r, reports)
                    }
                    None => {
                        w.write_all(b"0000")?;
                        drop(w);
                        Ok(reports)
                    }
                }
            })();
            let _ = ch.wait();
            res
        }
        Location::Http(u) => {
            let b = super::http::request("GET", &format!("{}/info/refs?service=git-receive-pack", u), &[], &[])?;
            let (refs, caps) = parse_refs(&mut &b[..])?;
            let (reports, body) = prepare(repo, &refs, &caps, atomic, plan)?;
            let Some(body) = body else { return Ok(reports) };
            let res = super::http::request(
                "POST",
                &format!("{}/git-receive-pack", u),
                &[("Content-Type", "application/x-git-receive-pack-request"), ("Accept", "application/x-git-receive-pack-result")],
                &body,
            )?;
            read_report(&mut &res[..], reports)
        }
    }
}

type Prepared = (Vec<Report>, Option<Vec<u8>>);

fn prepare(repo: &Repo, refs: &[(String, Oid)], caps: &str, atomic: bool, plan: &dyn Fn(&[(String, Oid)]) -> Result<Vec<Cmd>>) -> Result<Prepared> {
    let zero = repo.algo.zero();
    let h = History::new(repo);
    let mut reports = Vec::new();
    for c in plan(refs)? {
        let old = refs.iter().find(|r| r.0 == c.name).map(|r| r.1);
        let mut err = None;
        if let (Some(o), Some(n), false) = (old, c.new, c.force) {
            if c.name.starts_with("refs/tags/") && o != n {
                err = Some("already exists".to_string());
            } else if o != n && !repo.odb.has(&o) {
                err = Some("fetch first".into());
            } else if o != n && !h.is_ancestor(&o, &n).unwrap_or(false) {
                err = Some("non-fast-forward".into());
            }
        }
        if c.new.is_none() && old.is_none() {
            err = Some("remote ref does not exist".into());
        }
        reports.push(Report { cmd: c, old, err });
    }
    if atomic && reports.iter().any(|r| r.err.is_some()) {
        reports.iter_mut().filter(|r| r.err.is_none()).for_each(|r| r.err = Some("atomic push failed".into()));
    }
    let todo: Vec<&Report> = reports.iter().filter(|r| r.err.is_none() && r.old != r.cmd.new).collect();
    if todo.is_empty() {
        return Ok((reports, None));
    }
    let has = |c: &str| caps.split(' ').any(|x| x == c);
    let mut my = vec!["report-status".to_string(), format!("agent=cairn/{}", env!("CARGO_PKG_VERSION"))];
    if caps.contains("object-format=") {
        my.push(format!("object-format={}", repo.algo.name()));
    }
    if atomic {
        if !has("atomic") {
            bail!("the receiving end does not support --atomic push");
        }
        my.push("atomic".into());
    }
    let mut body = Vec::new();
    for (i, r) in todo.iter().enumerate() {
        let tail = if i == 0 { format!("\0 {}", my.join(" ")) } else { String::new() };
        let l = format!("{} {} {}{}", r.old.unwrap_or(zero), r.cmd.new.unwrap_or(zero), r.cmd.name, tail);
        pkt::write(&mut body, l.as_bytes())?;
    }
    pkt::flush(&mut body)?;
    let wants: Vec<Oid> = todo.iter().filter_map(|r| r.cmd.new).collect();
    if !wants.is_empty() {
        let haves: Vec<Oid> = refs.iter().map(|r| r.1).filter(|o| repo.odb.has(o)).collect();
        let (items, bases) = collect(repo, &Request { wants, haves, ..Default::default() })?;
        let b = packer::build(&repo.odb, items, &PackOpts { ofs: has("ofs-delta"), bases, ..Default::default() })?;
        body.extend(b.data);
    }
    Ok((reports, Some(body)))
}

fn read_report(r: &mut dyn Read, mut reports: Vec<Report>) -> Result<Vec<Report>> {
    let mut first = true;
    loop {
        match pkt::read(r)? {
            Pkt::Flush => return Ok(reports),
            Pkt::Eof if !first => return Ok(reports),
            p @ Pkt::Data(_) => {
                first = false;
                let t = p.text().unwrap_or_default();
                if let Some(s) = t.strip_prefix("unpack ") {
                    if s != "ok" {
                        bail!("remote unpack failed: {}", s);
                    }
                } else if let Some(rest) = t.strip_prefix("ng ") {
                    let (n, why) = rest.split_once(' ').unwrap_or((rest, "failed"));
                    if let Some(x) = reports.iter_mut().find(|x| x.cmd.name == n) {
                        x.err = Some(format!("remote rejected: {}", why));
                    }
                }
            }
            _ => bail!("the remote end hung up unexpectedly"),
        }
    }
}
