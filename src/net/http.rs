//! Minimal HTTP/1.1: enough for git's smart protocol, loopback only.

use crate::bail;
use crate::error::{Error, Result};
use crate::repo::Repo;
use crate::zlib;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};

const MAX_BODY: usize = 1 << 30;

struct Head {
    first: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn get(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0.eq_ignore_ascii_case(k)).map(|h| h.1.as_str())
    }
}

fn read_line(r: &mut dyn BufRead) -> Result<String> {
    let mut v = Vec::new();
    r.take(16384).read_until(b'\n', &mut v)?;
    if !v.ends_with(b"\n") {
        bail!("http: truncated header");
    }
    Ok(String::from_utf8_lossy(&v).trim_end().to_string())
}

fn read_head(r: &mut dyn BufRead) -> Result<Head> {
    let first = read_line(r)?;
    let mut headers = Vec::new();
    loop {
        let l = read_line(r)?;
        if l.is_empty() {
            return Ok(Head { first, headers });
        }
        if headers.len() > 200 {
            bail!("http: too many headers");
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
}

fn read_body(r: &mut dyn BufRead, h: &Head, until_close: bool) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    if h.get("Transfer-Encoding").is_some_and(|t| t.eq_ignore_ascii_case("chunked")) {
        loop {
            let l = read_line(r)?;
            let n = usize::from_str_radix(l.split(';').next().unwrap_or("").trim(), 16).map_err(|_| crate::err!("http: bad chunk size"))?;
            if v.len() + n > MAX_BODY {
                bail!("http: body too large");
            }
            if n == 0 {
                while !read_line(r)?.is_empty() {}
                break;
            }
            let s = v.len();
            v.resize(s + n, 0);
            r.read_exact(&mut v[s..])?;
            read_line(r)?;
        }
    } else if let Some(n) = h.get("Content-Length") {
        let n: usize = n.parse().map_err(|_| crate::err!("http: bad content length"))?;
        if n > MAX_BODY {
            bail!("http: body too large");
        }
        r.take(n as u64).read_to_end(&mut v)?;
        if v.len() != n {
            bail!("http: truncated body");
        }
    } else if until_close {
        r.read_to_end(&mut v)?;
    }
    if h.get("Content-Encoding").is_some_and(|e| e.contains("gzip")) {
        v = zlib::inflate::gunzip(&v, MAX_BODY)?;
    }
    Ok(v)
}

/// One request to a loopback server; returns the response body.
pub fn request(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Vec<u8>> {
    let Some(rest) = url.strip_prefix("http://") else { bail!("unsupported url '{}'", url) };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let addr = if host.contains(':') { host.to_string() } else { format!("{}:80", host) };
    let a = addr.to_socket_addrs().map_err(|e| crate::err!("cannot resolve {}: {}", host, e))?.find(|a| a.ip().is_loopback());
    let Some(a) = a else { bail!("refusing to contact '{}': only loopback HTTP is supported", host) };
    let mut s = TcpStream::connect(a).map_err(|e| crate::err!("unable to access '{}': {}", url, e))?;
    let mut q = format!("{} /{} HTTP/1.1\r\nHost: {}\r\nUser-Agent: cairn/{}\r\nConnection: close\r\n", method, path, host, env!("CARGO_PKG_VERSION"));
    for (k, v) in headers {
        q.push_str(&format!("{}: {}\r\n", k, v));
    }
    if method == "POST" {
        q.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    q.push_str("\r\n");
    s.write_all(q.as_bytes())?;
    s.write_all(body)?;
    let mut r = BufReader::new(s);
    let mut h = read_head(&mut r)?;
    while h.first.contains(" 100 ") {
        h = read_head(&mut r)?;
    }
    let code = h.first.split(' ').nth(1).unwrap_or("").to_string();
    let b = read_body(&mut r, &h, true)?;
    if code != "200" {
        bail!("unable to access '{}': The requested URL returned error: {}", url, code);
    }
    Ok(b)
}

/// Serve repositories below `root` on a loopback port.
pub struct Server {
    listener: TcpListener,
    root: PathBuf,
    allow_push: bool,
}

impl Server {
    pub fn bind(root: &Path, port: u16, allow_push: bool) -> Result<Server> {
        let listener = TcpListener::bind(("127.0.0.1", port)).map_err(|e| crate::err!("cannot listen on port {}: {}", port, e))?;
        Ok(Server { listener, root: root.canonicalize()?, allow_push })
    }
    pub fn port(&self) -> Result<u16> {
        Ok(self.listener.local_addr()?.port())
    }
    /// Accept connections forever, or `max` of them.
    pub fn run(&self, max: Option<usize>) -> Result<()> {
        for (i, s) in self.listener.incoming().enumerate() {
            let Ok(s) = s else { continue };
            let (root, push) = (self.root.clone(), self.allow_push);
            let t = std::thread::spawn(move || {
                let _ = handle(s, &root, push);
            });
            if max.is_some_and(|m| i + 1 >= m) {
                let _ = t.join();
                break;
            }
        }
        Ok(())
    }
}

fn reply(s: &mut TcpStream, code: &str, ctype: &str, body: &[u8]) -> Result<()> {
    let h = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        code, ctype, body.len()
    );
    s.write_all(h.as_bytes())?;
    s.write_all(body)?;
    s.flush()?;
    Ok(())
}

fn handle(mut s: TcpStream, root: &Path, allow_push: bool) -> Result<()> {
    s.set_read_timeout(Some(std::time::Duration::from_secs(60)))?;
    let mut r = BufReader::new(s.try_clone()?);
    let h = read_head(&mut r)?;
    let mut it = h.first.split(' ');
    let (method, target) = (it.next().unwrap_or("").to_string(), it.next().unwrap_or("").to_string());
    if h.get("Expect").is_some() {
        s.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let body = match read_body(&mut r, &h, false) {
        Ok(b) => b,
        Err(_) => return reply(&mut s, "400 Bad Request", "text/plain", b"bad request\n"),
    };
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let v2 = h.get("Git-Protocol").is_some_and(|p| p.contains("version=2"));
    match route(root, &method, path, query, v2, allow_push, &body) {
        Ok((ctype, out)) => reply(&mut s, "200 OK", &ctype, &out),
        Err(e) => {
            let code = match e.code {
                403 => "403 Forbidden",
                404 => "404 Not Found",
                _ => "500 Internal Server Error",
            };
            reply(&mut s, code, "text/plain", format!("{}\n", e.msg).as_bytes())
        }
    }
}

fn route(root: &Path, method: &str, path: &str, query: &str, v2: bool, push: bool, body: &[u8]) -> Result<(String, Vec<u8>)> {
    let missing = || Error::with_code(404, "not found");
    let (repo_path, op) = ["/info/refs", "/git-upload-pack", "/git-receive-pack"]
        .iter()
        .find_map(|op| path.strip_suffix(op).map(|p| (p.trim_matches('/').to_string(), *op)))
        .ok_or_else(missing)?;
    let full = root.join(&repo_path).canonicalize().map_err(|_| missing())?;
    if !full.starts_with(root) {
        return Err(missing());
    }
    let repo = Repo::open(&full, &vec![]).map_err(|_| missing())?;
    let deny = || Error::with_code(403, "pushing is not enabled on this server");
    let mut out = Vec::new();
    match (method, op, query) {
        ("GET", "/info/refs", "service=git-upload-pack") => {
            if !v2 {
                return Err(Error::with_code(403, "protocol version 2 is required"));
            }
            super::upload::advertise(&repo, &mut out)?;
            Ok(("application/x-git-upload-pack-advertisement".into(), out))
        }
        ("GET", "/info/refs", "service=git-receive-pack") => {
            if !push {
                return Err(deny());
            }
            super::pkt::line(&mut out, "# service=git-receive-pack")?;
            super::pkt::flush(&mut out)?;
            super::receive::advertise(&repo, &mut out)?;
            Ok(("application/x-git-receive-pack-advertisement".into(), out))
        }
        ("POST", "/git-upload-pack", _) => {
            // Protocol errors were already reported to the client in-band.
            let _ = super::upload::serve(&repo, &mut &body[..], &mut out, true);
            Ok(("application/x-git-upload-pack-result".into(), out))
        }
        ("POST", "/git-receive-pack", _) => {
            if !push {
                return Err(deny());
            }
            super::receive::serve(&repo, &mut &body[..], &mut out)?;
            Ok(("application/x-git-receive-pack-result".into(), out))
        }
        _ => Err(missing()),
    }
}
