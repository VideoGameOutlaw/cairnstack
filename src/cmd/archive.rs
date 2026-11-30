//! archive: tar, tar.gz and zip of a tree.

use super::{Cx, Opts, Pathspec};
use crate::bail;
use crate::error::Result;
use crate::hash::crc::crc32;
use crate::object::{Kind, MODE_EXEC, MODE_GITLINK, MODE_LINK};
use crate::wt::attr::{Attrs, Eol, Value};
use crate::zlib;

struct File {
    path: Vec<u8>,
    mode: u32,
    data: Vec<u8>,
}

pub fn archive(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["format=", "prefix=", "o|output=", "l|list", "v"])?;
    if o.has("l") {
        cx.print("tar\ntgz\ntar.gz\nzip\n")?;
        return Ok(0);
    }
    let repo = cx.repo()?;
    let Some(t) = o.args.first() else { bail!("must specify tree-ish") };
    let id = crate::rev::parse(repo, t)?;
    let commit = crate::rev::peel(repo, &id, Some(Kind::Commit)).ok();
    let time = match commit {
        Some(c) => repo.odb.commit(&c)?.commit_time(),
        None => crate::date::now(),
    };
    let tree = crate::rev::peel(repo, &id, Some(Kind::Tree))?;
    let mut paths = o.args[1..].to_vec();
    paths.extend(o.rest.clone().unwrap_or_default());
    let spec = Pathspec::parse(repo, &paths)?;
    let attrs = Attrs::from_tree(repo, tree)?;
    let pre = o.get("prefix").unwrap_or("").as_bytes().to_vec();
    let mut files: Vec<File> = Vec::new();
    let mut dirs = std::collections::BTreeSet::new();
    if pre.ends_with(b"/") {
        dirs.insert(pre.clone());
        files.push(File { path: pre.clone(), mode: 0o40000, data: vec![] });
    }
    for (p, mode, oid) in crate::index::flatten(&repo.odb, &tree)? {
        let mut skip = attrs.get(&p, "export-ignore") == Value::Set;
        for (i, &c) in p.iter().enumerate() {
            skip |= c == b'/' && attrs.get(&p[..i], "export-ignore") == Value::Set;
        }
        if skip || !spec.matches(&p) {
            continue;
        }
        for (i, &c) in p.iter().enumerate() {
            if c == b'/' {
                let d = [&pre[..], &p[..=i]].concat();
                if dirs.insert(d.clone()) {
                    files.push(File { path: d, mode: 0o40000, data: vec![] });
                }
            }
        }
        let data = match mode {
            MODE_GITLINK => vec![],
            MODE_LINK => repo.odb.blob(&oid)?.to_vec(),
            _ => Eol::of(&attrs, &p).smudge(&repo.odb.blob(&oid)?),
        };
        let mode = if mode == MODE_GITLINK { 0o40000 } else { mode };
        let mut path = [&pre[..], &p[..]].concat();
        if mode == 0o40000 {
            path.push(b'/');
        }
        files.push(File { path, mode, data });
    }
    let fmt = match (o.get("format"), o.get("o")) {
        (Some(f), _) => f.to_string(),
        (None, Some(p)) if p.ends_with(".zip") => "zip".into(),
        (None, Some(p)) if p.ends_with(".tgz") || p.ends_with(".tar.gz") => "tgz".into(),
        _ => "tar".into(),
    };
    let out = match fmt.as_str() {
        "tar" => tar(&files, time, commit.map(|c| c.hex())),
        "tgz" | "tar.gz" => zlib::gzip(&tar(&files, time, commit.map(|c| c.hex())), 6),
        "zip" => zip(&files, time, commit.map(|c| c.hex())),
        f => bail!("Unknown archive format '{}'", f),
    };
    match o.get("o") {
        Some(p) => crate::fsx::write_file(std::path::Path::new(p), &out)?,
        None => cx.write(&out)?,
    }
    Ok(0)
}

fn octal(h: &mut [u8], v: u64) {
    let n = h.len() - 1;
    let s = format!("{:0n$o}", v);
    h[..n].copy_from_slice(&s.as_bytes()[s.len() - n..]);
}

fn header(out: &mut Vec<u8>, name: &[u8], prefix: &[u8], mode: u64, size: u64, time: i64, ty: u8, link: &[u8]) {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name);
    octal(&mut h[100..108], mode);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], size);
    octal(&mut h[136..148], time.max(0) as u64);
    h[148..156].fill(b' ');
    h[156] = ty;
    h[157..157 + link.len()].copy_from_slice(link);
    h[257..265].copy_from_slice(b"ustar\x0000");
    h[265..269].copy_from_slice(b"root");
    h[297..301].copy_from_slice(b"root");
    octal(&mut h[329..337], 0);
    octal(&mut h[337..345], 0);
    h[345..345 + prefix.len()].copy_from_slice(prefix);
    let sum: u64 = h.iter().map(|&b| b as u64).sum();
    octal(&mut h[148..156], sum);
    h[155] = 0;
    out.extend_from_slice(&h);
}

fn pad(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
}

fn record(k: &str, v: &[u8]) -> Vec<u8> {
    let body = k.len() + v.len() + 3;
    let mut n = body + 1;
    while n != body + n.to_string().len() {
        n = body + n.to_string().len();
    }
    [format!("{} {}=", n, k).as_bytes(), v, b"\n"].concat()
}

fn tar(files: &[File], time: i64, comment: Option<String>) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(c) = comment {
        let r = record("comment", c.as_bytes());
        header(&mut out, b"pax_global_header", b"", 0o666, r.len() as u64, time, b'g', b"");
        pad(&mut out, &r);
    }
    for f in files {
        let (ty, mode) = match f.mode {
            0o40000 => (b'5', 0o775),
            MODE_LINK => (b'2', 0o777),
            MODE_EXEC => (b'0', 0o775),
            _ => (b'0', 0o664),
        };
        // Long names go into the ustar prefix when they split, else a pax header.
        let (mut name, mut prefix): (&[u8], &[u8]) = (&f.path, b"");
        let mut pax = Vec::new();
        if f.path.len() > 100 {
            let cut = f.path[..f.path.len() - 1].iter().enumerate().filter(|x| *x.1 == b'/').map(|x| x.0).rfind(|&i| i <= 155);
            match cut.filter(|&i| f.path.len() - i - 1 <= 100) {
                Some(i) => {
                    prefix = &f.path[..i];
                    name = &f.path[i + 1..];
                }
                None => {
                    pax.extend(record("path", &f.path));
                    name = &f.path[..100];
                }
            }
        }
        let link: &[u8] = if ty == b'2' { &f.data } else { b"" };
        if link.len() > 100 {
            pax.extend(record("linkpath", link));
        }
        if !pax.is_empty() {
            header(&mut out, b"pax_header", b"", 0o666, pax.len() as u64, time, b'x', b"");
            pad(&mut out, &pax);
        }
        let body: &[u8] = if ty == b'0' { &f.data } else { b"" };
        header(&mut out, name, prefix, mode, body.len() as u64, time, ty, &link[..link.len().min(100)]);
        pad(&mut out, body);
    }
    out.resize((out.len() + 1024).div_ceil(10240) * 10240, 0);
    out
}

fn zip(files: &[File], time: i64, comment: Option<String>) -> Vec<u8> {
    let (y, m, d) = crate::date::civil(time.div_euclid(86400));
    let s = time.rem_euclid(86400);
    let date = ((y - 1980).max(0) as u16) << 9 | (m as u16) << 5 | d as u16;
    let tm = ((s / 3600) as u16) << 11 | ((s / 60 % 60) as u16) << 5 | (s % 60 / 2) as u16;
    let mut out = Vec::new();
    let mut dir = Vec::new();
    for f in files {
        let z = zlib::raw_deflate(&f.data, 6);
        let deflate = z.len() < f.data.len() && f.mode != MODE_LINK;
        let body = if deflate { &z } else { &f.data };
        let mut common = Vec::new();
        for v in [if deflate { 8u16 } else { 0 }, tm, date] {
            common.extend_from_slice(&v.to_le_bytes());
        }
        for v in [crc32(&f.data), body.len() as u32, f.data.len() as u32] {
            common.extend_from_slice(&v.to_le_bytes());
        }
        common.extend_from_slice(&(f.path.len() as u16).to_le_bytes());
        common.extend_from_slice(&[0, 0]);
        let off = out.len() as u32;
        // Bit 11 marks UTF-8 names.
        out.extend_from_slice(b"PK\x03\x04\x0a\0\0\x08");
        out.extend_from_slice(&common);
        out.extend_from_slice(&f.path);
        out.extend_from_slice(body);
        let attr: u32 = match f.mode {
            0o40000 => 0o40775 << 16 | 16,
            MODE_LINK => 0o120777 << 16,
            MODE_EXEC => 0o100775 << 16,
            _ => 0o100664 << 16,
        };
        dir.extend_from_slice(b"PK\x01\x02\x17\x03\x0a\0\0\x08");
        dir.extend_from_slice(&common);
        dir.extend_from_slice(&[0; 6]);
        dir.extend_from_slice(&attr.to_le_bytes());
        dir.extend_from_slice(&off.to_le_bytes());
        dir.extend_from_slice(&f.path);
    }
    let n = (files.len() as u16).to_le_bytes();
    let c = comment.unwrap_or_default();
    let (ds, dl) = (out.len() as u32, dir.len() as u32);
    out.extend(dir);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&n);
    out.extend_from_slice(&n);
    out.extend_from_slice(&dl.to_le_bytes());
    out.extend_from_slice(&ds.to_le_bytes());
    out.extend_from_slice(&(c.len() as u16).to_le_bytes());
    out.extend_from_slice(c.as_bytes());
    out
}
