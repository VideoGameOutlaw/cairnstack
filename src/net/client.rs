//! Fetching: protocol v2 client over a pipe or HTTP.

use super::pkt::{self, Pkt};
use crate::bail;
use crate::error::Result;
use crate::hash::{Algo, Oid};
use crate::objects::Request;
use crate::odb::indexpack;
use crate::repo::Repo;
use crate::walk::{shallow_set, History};
use std::collections::{BinaryHeap, HashSet};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};

/// A ref advertised by the remote.
#[derive(Clone, Debug)]
pub struct RemoteRef {
    pub name: String,
    pub id: Option<Oid>,
    pub symref: Option<String>,
    pub peeled: Option<Oid>,
}

enum Link {
    Pipe { child: Child, r: std::io::BufReader<std::process::ChildStdout>, w: Option<std::process::ChildStdin> },
    Http { url: String },
}

pub struct Client {
    link: Link,
    caps: Vec<String>,
    pub algo: Algo,
}

/// Where a remote lives.
pub enum Location {
    Path(std::path::PathBuf),
    Http(String),
}

/// Classify a URL. Only local paths and loopback HTTP are supported.
pub fn locate(url: &str) -> Result<Location> {
    if let Some(p) = url.strip_prefix("file://") {
        return Ok(Location::Path(p.into()));
    }
    if url.starts_with("http://") {
        return Ok(Location::Http(url.trim_end_matches('/').to_string()));
    }
    if url.contains("://") || (url.contains(':') && !url.starts_with('/') && !url.starts_with('.') && !std::path::Path::new(url).exists()) {
        bail!("unsupported transport for '{}': only local paths, file:// and http:// are implemented", url);
    }
    Ok(Location::Path(url.into()))
}

/// Start a service process for a local path.
pub fn spawn(service: &str, path: &std::path::Path, override_cmd: Option<&str>, v2: bool) -> Result<Child> {
    let mut c = match override_cmd {
        Some(s) => {
            let mut c = Command::new("sh");
            c.arg("-c").arg(format!("{} \"$@\"", s)).arg(s).arg(path);
            c
        }
        None => {
            let mut c = Command::new(std::env::current_exe()?);
            c.arg(service).arg(path);
            c
        }
    };
    for k in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE", "GIT_OBJECT_DIRECTORY"] {
        c.env_remove(k);
    }
    if v2 {
        c.env("GIT_PROTOCOL", "version=2");
    } else {
        c.env_remove("GIT_PROTOCOL");
    }
    c.stdin(Stdio::piped()).stdout(Stdio::piped());
    c.spawn().map_err(|e| crate::err!("cannot run {}: {}", service, e))
}

/// Read a v2 capability advertisement.
fn read_caps(r: &mut dyn Read) -> Result<Vec<String>> {
    let mut v = Vec::new();
    loop {
        match pkt::read(r)? {
            Pkt::Flush if v.is_empty() => {}
            Pkt::Flush => break,
            p @ Pkt::Data(_) => {
                let t = p.text().unwrap_or_default();
                if !t.starts_with("# service=") {
                    v.push(t);
                }
            }
            _ => bail!("the remote end hung up unexpectedly"),
        }
    }
    if v.first().map(String::as_str) != Some("version 2") {
        bail!("remote does not speak protocol version 2");
    }
    Ok(v)
}

impl Client {
    pub fn connect(url: &str, upload_pack: Option<&str>) -> Result<Client> {
        let (link, caps) = match locate(url)? {
            Location::Path(p) => {
                let mut child = spawn("upload-pack", &p, upload_pack, true)?;
                let (Some(o), Some(i)) = (child.stdout.take(), child.stdin.take()) else { bail!("no pipes to child") };
                let mut r = std::io::BufReader::new(o);
                let caps = read_caps(&mut r).map_err(|e| {
                    let _ = child.kill();
                    let _ = child.wait();
                    crate::err!("Could not read from remote repository '{}': {}", p.display(), e)
                })?;
                (Link::Pipe { child, r, w: Some(i) }, caps)
            }
            Location::Http(u) => {
                let body = super::http::request(
                    "GET",
                    &format!("{}/info/refs?service=git-upload-pack", u),
                    &[("Git-Protocol", "version=2")],
                    &[],
                )?;
                (Link::Http { url: u }, read_caps(&mut &body[..])?)
            }
        };
        let algo = match caps.iter().find_map(|c| c.strip_prefix("object-format=")) {
            Some("sha256") => Algo::Sha256,
            _ => Algo::Sha1,
        };
        Ok(Client { link, caps, algo })
    }

    fn supports(&self, cmd: &str, feature: &str) -> bool {
        self.caps.iter().any(|c| c == cmd || c.strip_prefix(cmd).and_then(|r| r.strip_prefix('=')).is_some_and(|f| feature.is_empty() || f.split(' ').any(|x| x == feature)))
    }

    /// Send a request and hand back a reader for the response.
    fn call(&mut self, req: &[u8]) -> Result<Box<dyn Read + '_>> {
        match &mut self.link {
            Link::Pipe { r, w, .. } => {
                let Some(w) = w.as_mut() else { bail!("connection closed") };
                w.write_all(req)?;
                w.flush()?;
                Ok(Box::new(r))
            }
            Link::Http { url } => {
                let b = super::http::request(
                    "POST",
                    &format!("{}/git-upload-pack", url),
                    &[("Git-Protocol", "version=2"), ("Content-Type", "application/x-git-upload-pack-request"), ("Accept", "application/x-git-upload-pack-result")],
                    req,
                )?;
                Ok(Box::new(std::io::Cursor::new(b)))
            }
        }
    }

    fn head(&self, cmd: &str) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        pkt::line(&mut v, &format!("command={}", cmd))?;
        pkt::line(&mut v, concat!("agent=cairn/", env!("CARGO_PKG_VERSION")))?;
        if self.supports("object-format", "") {
            pkt::line(&mut v, &format!("object-format={}", self.algo.name()))?;
        }
        pkt::delim(&mut v)?;
        Ok(v)
    }

    pub fn ls_refs(&mut self, prefixes: &[String]) -> Result<Vec<RemoteRef>> {
        let mut q = self.head("ls-refs")?;
        pkt::line(&mut q, "peel")?;
        pkt::line(&mut q, "symrefs")?;
        if self.supports("ls-refs", "unborn") {
            pkt::line(&mut q, "unborn")?;
        }
        for p in prefixes {
            pkt::line(&mut q, &format!("ref-prefix {}", p))?;
        }
        pkt::flush(&mut q)?;
        let mut r = self.call(&q)?;
        let mut out = Vec::new();
        loop {
            match pkt::read(&mut *r)? {
                Pkt::Flush => return Ok(out),
                p @ Pkt::Data(_) => {
                    let t = p.text().unwrap_or_default();
                    let mut it = t.split(' ');
                    let id = it.next().unwrap_or("");
                    let Some(name) = it.next() else { bail!("malformed ls-refs line: {}", t) };
                    if name != "HEAD" && !crate::refs::valid_name(name) {
                        continue;
                    }
                    let mut rr = RemoteRef { name: name.into(), id: None, symref: None, peeled: None };
                    if id != "unborn" {
                        rr.id = Some(Oid::parse_or_err(id)?);
                    }
                    for a in it {
                        if let Some(s) = a.strip_prefix("symref-target:") {
                            rr.symref = Some(s.into());
                        } else if let Some(p) = a.strip_prefix("peeled:") {
                            rr.peeled = Oid::parse(p);
                        }
                    }
                    out.push(rr);
                }
                _ => bail!("the remote end hung up unexpectedly"),
            }
        }
    }

    /// Fetch objects into the repository. `depth` deepens, `filter` omits objects.
    pub fn fetch(&mut self, repo: &Repo, wants: &[Oid], depth: Option<u32>, filter: Option<&str>, no_haves: bool) -> Result<()> {
        let mut uniq: Vec<Oid> = wants.to_vec();
        uniq.sort();
        uniq.dedup();
        if uniq.is_empty() {
            return Ok(());
        }
        let mine = shallow_set(repo);
        let mut common_args = Vec::new();
        for c in ["thin-pack", "no-progress", "ofs-delta"] {
            pkt::line(&mut common_args, c)?;
        }
        for w in &uniq {
            pkt::line(&mut common_args, &format!("want {}", w))?;
        }
        if depth.is_some() || !mine.is_empty() {
            if !self.supports("fetch", "shallow") {
                bail!("server does not support shallow clones");
            }
            for s in &mine {
                pkt::line(&mut common_args, &format!("shallow {}", s))?;
            }
        }
        if let Some(d) = depth {
            pkt::line(&mut common_args, &format!("deepen {}", d))?;
        }
        if let Some(f) = filter {
            if self.supports("fetch", "filter") {
                pkt::line(&mut common_args, &format!("filter {}", f))?;
            } else {
                eprintln!("warning: filtering not recognized by server, ignoring");
            }
        }
        let mut haves = if no_haves { vec![] } else { candidates(repo)? };
        let mut acked: Vec<Oid> = Vec::new();
        let mut batch = 16;
        let promisor = filter.is_some() || no_haves || repo.config.get("extensions.partialclone").is_some();
        loop {
            let mut q = self.head("fetch")?;
            q.extend_from_slice(&common_args);
            for a in &acked {
                pkt::line(&mut q, &format!("have {}", a))?;
            }
            let n = batch.min(haves.len());
            for h in haves.drain(..n) {
                pkt::line(&mut q, &format!("have {}", h))?;
            }
            batch = (batch * 2).min(512);
            let done = haves.is_empty();
            if done {
                pkt::line(&mut q, "done")?;
            }
            pkt::flush(&mut q)?;
            let stateless = matches!(self.link, Link::Http { .. });
            let mut r = self.call(&q)?;
            let mut ready = false;
            loop {
                let sec = match pkt::read(&mut *r)? {
                    p @ Pkt::Data(_) => p.text().unwrap_or_default(),
                    _ => bail!("expected a fetch response section"),
                };
                match sec.as_str() {
                    "packfile" => {
                        let data = pkt::demux(&mut *r)?;
                        drop(r);
                        return store(repo, data, promisor);
                    }
                    "acknowledgments" | "shallow-info" | "wanted-refs" => {
                        let mut end = false;
                        loop {
                            match pkt::read(&mut *r)? {
                                Pkt::Delim => break,
                                Pkt::Flush => {
                                    end = true;
                                    break;
                                }
                                p @ Pkt::Data(_) => {
                                    let t = p.text().unwrap_or_default();
                                    if t == "ready" {
                                        ready = true;
                                    } else if let Some(o) = t.strip_prefix("ACK ").and_then(|x| Oid::parse(x.split(' ').next().unwrap_or(""))) {
                                        acked.push(o);
                                    } else if sec == "shallow-info" {
                                        update_shallow(repo, &t)?;
                                    }
                                }
                                _ => bail!("the remote end hung up unexpectedly"),
                            }
                        }
                        if end {
                            break;
                        }
                    }
                    s => bail!("unexpected section '{}' in fetch response", s),
                }
            }
            if ready && !stateless {
                bail!("server said ready but sent no pack");
            }
            if done {
                bail!("server sent no pack");
            }
            acked.sort();
            acked.dedup();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Link::Pipe { child, w, .. } = &mut self.link {
            // A flush ends the session politely; closing the pipe ends the process.
            if let Some(w) = w.as_mut() {
                let _ = w.write_all(b"0000");
            }
            *w = None;
            let _ = child.wait();
        }
    }
}

/// Commits to offer as common, newest first.
fn candidates(repo: &Repo) -> Result<Vec<Oid>> {
    let h = History::new(repo);
    let mut q = BinaryHeap::new();
    let mut seen = HashSet::new();
    let mut tips: Vec<Oid> = repo.refs.list("refs/")?.into_iter().map(|x| x.1).collect();
    tips.extend(repo.refs.head_id()?);
    for o in tips {
        if let Ok(c) = crate::rev::peel(repo, &o, Some(crate::object::Kind::Commit)) {
            if seen.insert(c) {
                q.push((h.info(&c)?.time, c));
            }
        }
    }
    let mut out = Vec::new();
    while let Some((_, c)) = q.pop() {
        out.push(c);
        if out.len() >= 2048 {
            break;
        }
        for p in &h.info(&c)?.parents {
            if seen.insert(*p) && repo.odb.has(p) {
                q.push((h.info(p)?.time, *p));
            }
        }
    }
    Ok(out)
}

/// Apply one `shallow`/`unshallow` line to the shallow file.
fn update_shallow(repo: &Repo, t: &str) -> Result<()> {
    let mut s = shallow_set(repo);
    if let Some(o) = t.strip_prefix("shallow ").and_then(Oid::parse) {
        s.insert(o);
    } else if let Some(o) = t.strip_prefix("unshallow ").and_then(Oid::parse) {
        s.remove(&o);
    } else {
        bail!("bad shallow line: {}", t);
    }
    let p = repo.common.join("shallow");
    let mut v: Vec<Oid> = s.into_iter().collect();
    v.sort();
    if v.is_empty() {
        return crate::fsx::remove_if(&p);
    }
    crate::fsx::Lock::acquire(&p)?.commit(v.iter().map(|o| format!("{}\n", o)).collect::<String>().as_bytes())
}

fn store(repo: &Repo, data: Vec<u8>, promisor: bool) -> Result<()> {
    let mut x = indexpack::index(&repo.odb, data, true)?;
    if x.entries.is_empty() {
        return Ok(());
    }
    indexpack::store(&repo.odb, &x.data, &x.sum, &mut x.entries, promisor.then_some("promisor"))?;
    Ok(())
}

/// Verify that everything reachable from new tips is present.
pub fn check_connected(repo: &Repo, tips: &[Oid], known: &[Oid]) -> Result<()> {
    let partial = repo.config.get("extensions.partialclone").is_some();
    let shallow = shallow_set(repo);
    if partial {
        // Promised objects may be absent; the commits themselves must exist.
        for t in tips {
            repo.odb.header(t)?;
        }
        return Ok(());
    }
    let r = Request { wants: tips.to_vec(), haves: known.to_vec(), shallow, ..Default::default() };
    let (items, _) = crate::objects::collect(repo, &r)?;
    for i in items {
        if !repo.odb.has(&i.oid) {
            bail!("remote did not send all necessary objects: {} is missing", i.oid);
        }
    }
    Ok(())
}
