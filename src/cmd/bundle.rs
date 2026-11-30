//! bundle: refs and a pack in one file.

use super::{Cx, Opts};
use crate::bail;
use crate::error::{Error, Result};
use crate::fsx;
use crate::hash::{Algo, Oid};
use crate::objects::{collect, Request};
use crate::odb::indexpack;
use crate::odb::packer::{build, PackOpts};
use crate::repo::Repo;
use crate::say;
use crate::walk::RevArgs;
use std::path::Path;

struct Bundle {
    prereq: Vec<Oid>,
    refs: Vec<(String, Oid)>,
    pack: Vec<u8>,
}

fn read(p: &str) -> Result<Bundle> {
    let d = fsx::read(Path::new(p))?;
    let Some(end) = d.windows(2).position(|w| w == b"\n\n") else { bail!("'{}' does not look like a v2 or v3 bundle file", p) };
    let head = String::from_utf8_lossy(&d[..end]).into_owned();
    let mut it = head.lines();
    let v = it.next().unwrap_or("");
    if v != "# v2 git bundle" && v != "# v3 git bundle" {
        bail!("'{}' does not look like a v2 or v3 bundle file", p);
    }
    let mut b = Bundle { prereq: vec![], refs: vec![], pack: d[end + 2..].to_vec() };
    for l in it {
        if let Some(c) = l.strip_prefix('@') {
            if c.starts_with("filter=") {
                bail!("filtered bundles are not supported");
            }
        } else if let Some(x) = l.strip_prefix('-') {
            b.prereq.push(Oid::parse_or_err(x.split(' ').next().unwrap_or(""))?);
        } else if let Some((o, n)) = l.split_once(' ') {
            b.refs.push((n.to_string(), Oid::parse_or_err(o)?));
        } else {
            bail!("unrecognized header line in bundle: {}", l);
        }
    }
    Ok(b)
}

fn missing(repo: &Repo, b: &Bundle) -> Vec<Oid> {
    b.prereq.iter().filter(|o| !repo.odb.has(o)).copied().collect()
}

pub fn bundle(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let Some(sub) = argv.first() else { bail!("usage: cairn bundle (create|verify|list-heads|unbundle)") };
    let o = Opts::parse(&argv[1..], &["all", "branches", "tags", "q|quiet", "version="])?;
    let repo = cx.repo()?;
    let Some(file) = o.args.first() else { bail!("need a <file> argument") };
    match sub.as_str() {
        "create" => {
            let mut ra = RevArgs::default();
            let mut refs: Vec<(String, Oid)> = Vec::new();
            for (k, p) in [("all", "refs/"), ("branches", "refs/heads/"), ("tags", "refs/tags/")] {
                if o.has(k) {
                    refs.extend(repo.refs.list(p)?);
                }
            }
            if o.has("all") {
                refs.extend(repo.refs.head_id()?.map(|h| ("HEAD".to_string(), h)));
            }
            for a in &o.args[1..] {
                if !ra.add(repo, a)? {
                    bail!("bad revision '{}'", a);
                }
                let tip = a.rsplit("..").next().unwrap_or(a);
                if !a.starts_with('^') {
                    if let Some((f, id)) = crate::rev::dwim_ref(repo, if tip.is_empty() { "HEAD" } else { tip })? {
                        refs.push((f, id));
                    }
                }
            }
            if refs.is_empty() {
                bail!("Refusing to create empty bundle.");
            }
            let wants: Vec<Oid> = refs.iter().map(|r| r.1).collect();
            let (items, bases) = collect(repo, &Request { wants, haves: ra.hidden.clone(), ..Default::default() })?;
            let mut s = if repo.algo == Algo::Sha1 { "# v2 git bundle\n".to_string() } else { "# v3 git bundle\n@object-format=sha256\n".into() };
            // The boundary: parents of included commits that are not included.
            let inc: std::collections::HashSet<Oid> = items.iter().map(|i| i.oid).collect();
            let mut pre: Vec<Oid> = Vec::new();
            if !ra.hidden.is_empty() {
                for i in items.iter().filter(|i| i.kind == crate::object::Kind::Commit) {
                    pre.extend(repo.odb.commit(&i.oid)?.parents.into_iter().filter(|p| !inc.contains(p)));
                }
                pre.sort();
                pre.dedup();
            }
            for p in pre {
                s.push_str(&format!("-{} {}\n", p, repo.odb.commit(&p)?.subject()));
            }
            refs.sort_by_key(|r| r.0 == "HEAD");
            refs.dedup();
            for (n, id) in &refs {
                s.push_str(&format!("{} {}\n", id, n));
            }
            s.push('\n');
            let b = build(&repo.odb, items, &PackOpts { bases, ..Default::default() })?;
            let mut d = s.into_bytes();
            d.extend(b.data);
            fsx::write_file(Path::new(file), &d)?;
            Ok(0)
        }
        "verify" => {
            let b = read(file)?;
            let m = missing(repo, &b);
            if !m.is_empty() {
                let l: Vec<String> = m.iter().map(Oid::hex).collect();
                return Err(Error::with_code(1, format!("Repository lacks these prerequisite commits:\n{}", l.join("\n"))));
            }
            indexpack::index(&repo.odb, b.pack, true)?;
            say!(cx, "{} is okay", file);
            Ok(0)
        }
        "list-heads" => {
            for (n, id) in read(file)?.refs {
                say!(cx, "{} {}", id, n);
            }
            Ok(0)
        }
        "unbundle" => {
            let b = read(file)?;
            if !missing(repo, &b).is_empty() {
                bail!("Repository lacks prerequisite commits");
            }
            let mut x = indexpack::index(&repo.odb, b.pack, true)?;
            indexpack::store(&repo.odb, &x.data, &x.sum, &mut x.entries, None)?;
            for (n, id) in b.refs {
                say!(cx, "{} {}", id, n);
            }
            Ok(0)
        }
        s => bail!("unknown bundle subcommand: {}", s),
    }
}
