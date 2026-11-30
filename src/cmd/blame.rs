//! blame: attribute each line to the commit that last changed it, following
//! renames and passing lines to every parent that has them.

use super::{Cx, Opts};
use crate::bail;
use crate::diff::rename::detect;
use crate::diff::tree::{diff_trees, Side};
use crate::diff::{diff, split_lines, Opts as DOpts};
use crate::error::Result;
use crate::hash::Oid;
use crate::object::Ident;
use crate::repo::Repo;
use crate::walk::History;
use std::collections::{BinaryHeap, HashMap};

/// Lines still unattributed at one (commit, path): final line and line there.
type Pending = HashMap<(Oid, Vec<u8>), Vec<(usize, usize)>>;

/// Origin of one final line.
#[derive(Clone, Debug)]
pub struct Origin {
    pub commit: Oid,
    pub path: Vec<u8>,
    pub line: usize,
    pub boundary: bool,
    /// The first parent that has the file, and its name there.
    pub previous: Option<(Oid, Vec<u8>)>,
}

pub fn run(repo: &Repo, tip: Oid, path: &[u8], opts: DOpts) -> Result<(Vec<Origin>, Vec<u8>)> {
    let h = History::new(repo);
    let Some(e) = crate::rev::tree_path(repo, &h.info(&tip)?.tree, path)? else {
        bail!("no such path '{}' in {}", String::from_utf8_lossy(path), tip)
    };
    let text = repo.odb.blob(&e.oid)?;
    let n = split_lines(&text).len();
    let mut res: Vec<Option<Origin>> = vec![None; n];
    let mut pend = Pending::new();
    pend.insert((tip, path.to_vec()), (0..n).map(|i| (i, i)).collect());
    let mut q = BinaryHeap::new();
    q.push((h.info(&tip)?.time, tip, path.to_vec()));
    while let Some((_, c, p)) = q.pop() {
        let Some(mut lines) = pend.remove(&(c, p.clone())) else { continue };
        let i = h.info(&c)?;
        let Some(me) = crate::rev::tree_path(repo, &i.tree, &p)? else { continue };
        // Parents and the name the file has there.
        let mut par: Vec<(Oid, Vec<u8>, Oid)> = Vec::new();
        for pc in &i.parents {
            let pt = h.info(pc)?.tree;
            match crate::rev::tree_path(repo, &pt, &p)? {
                Some(x) => par.push((*pc, p.clone(), x.oid)),
                None => {
                    let d = diff_trees(&repo.odb, Some(&pt), Some(&i.tree), &crate::diff::tree::all)?;
                    let load = |s: &Side| repo.odb.blob(&s.oid);
                    if let Some(f) = detect(d, &Default::default(), &load)?.into_iter().find(|f| f.path() == p && f.score.is_some()) {
                        if let Some(o) = f.old {
                            par.push((*pc, o.path, o.oid));
                        }
                    }
                }
            }
        }
        let pass = |pend: &mut Pending, q: &mut BinaryHeap<_>, c: Oid, p: &[u8], mut v: Vec<(usize, usize)>| -> Result<()> {
            if !v.is_empty() {
                pend.entry((c, p.to_vec())).or_default().append(&mut v);
                q.push((h.info(&c)?.time, c, p.to_vec()));
            }
            Ok(())
        };
        if let Some((pc, pp, _)) = par.iter().find(|x| x.2 == me.oid) {
            pass(&mut pend, &mut q, *pc, pp, lines)?;
            continue;
        }
        let mine = repo.odb.blob(&me.oid)?;
        let lb = split_lines(&mine);
        for (pc, pp, po) in &par {
            if lines.is_empty() {
                break;
            }
            let theirs = repo.odb.blob(po)?;
            let la = split_lines(&theirs);
            let ch = diff(&la, &lb, opts);
            let (mut go, mut stay) = (Vec::new(), Vec::new());
            for (f, l) in lines {
                let k = ch.partition_point(|c| c.b1 <= l);
                match ch.get(k) {
                    Some(c) if c.b0 <= l => stay.push((f, l)),
                    _ => {
                        let (a, b) = if k == 0 { (0, 0) } else { (ch[k - 1].a1, ch[k - 1].b1) };
                        go.push((f, a + (l - b)));
                    }
                }
            }
            pass(&mut pend, &mut q, *pc, pp, go)?;
            lines = stay;
        }
        for (f, l) in lines {
            res[f] = Some(Origin { commit: c, path: p.clone(), line: l, boundary: i.parents.is_empty(), previous: par.first().map(|x| (x.0, x.1.clone())) });
        }
    }
    let out: Option<Vec<Origin>> = res.into_iter().collect();
    match out {
        Some(o) => Ok((o, text.to_vec())),
        None => bail!("blame left lines without an origin"),
    }
}

pub fn blame(cx: &mut Cx, argv: &[String]) -> Result<i32> {
    let o = Opts::parse(argv, &["p|porcelain", "line-porcelain", "w", "L=", "s", "l", "e|show-email", "f|show-name", "root", "date=", "histogram", "t"])?;
    let repo = cx.repo()?;
    let mut args = o.args.clone();
    let path = match (&o.rest, args.pop()) {
        (Some(r), last) => {
            args.extend(last);
            r.first().cloned()
        }
        (None, p) => p,
    };
    let Some(path) = path else { bail!("usage: cairn blame [<rev>] <file>") };
    let p = super::path_arg(repo, &path);
    let tip = crate::rev::parse_commit(repo, args.first().map_or("HEAD", String::as_str))?;
    let ws = if o.has("w") { crate::diff::Ws::All } else { crate::diff::Ws::Exact };
    let (org, text) = run(repo, tip, &p, DOpts { ws, ..Default::default() })?;
    let lines = split_lines(&text);
    let (mut lo, mut hi) = (0, lines.len());
    if let Some((a, b)) = o.get("L").and_then(|l| l.split_once(',')) {
        lo = a.parse::<usize>().unwrap_or(1).max(1) - 1;
        hi = match b.strip_prefix('+') {
            Some(n) => lo + n.parse::<usize>().unwrap_or(0),
            None => b.parse().unwrap_or(hi),
        }
        .min(lines.len());
        if lo >= lines.len() {
            bail!("file {} has only {} lines", path, lines.len());
        }
    }
    let mut out = Vec::new();
    let mut info = HashMap::new();
    for x in &org[lo..hi] {
        if let std::collections::hash_map::Entry::Vacant(e) = info.entry(x.commit) {
            e.insert(repo.odb.commit(&x.commit)?);
        }
    }
    if o.has("p") || o.has("line-porcelain") {
        let mut seen = std::collections::HashSet::new();
        let mut i = lo;
        while i < hi {
            let mut n = 1;
            while i + n < hi && org[i + n].commit == org[i].commit && org[i + n].path == org[i].path && org[i + n].line == org[i].line + n {
                n += 1;
            }
            for k in 0..n {
                let x = &org[i + k];
                let cnt = if k == 0 { format!(" {}", n) } else { String::new() };
                out.extend_from_slice(format!("{} {} {}{}\n", x.commit, x.line + 1, i + k + 1, cnt).as_bytes());
                if o.has("line-porcelain") || (k == 0 && seen.insert((x.commit, x.path.clone()))) {
                    let c = &info[&x.commit];
                    for (w, raw) in [("author", &c.author), ("committer", &c.committer)] {
                        let id = Ident::parse(raw);
                        out.extend_from_slice(
                            format!("{w} {}\n{w}-mail <{}>\n{w}-time {}\n{w}-tz {}\n", id.name, id.mail, id.time, crate::date::format_tz(id.tz)).as_bytes(),
                        );
                    }
                    out.extend_from_slice(format!("summary {}\n", c.subject()).as_bytes());
                    if x.boundary {
                        out.extend_from_slice(b"boundary\n");
                    }
                    if let Some((c, p)) = &x.previous {
                        out.extend_from_slice(format!("previous {} {}\n", c, super::quote_path(p)).as_bytes());
                    }
                    out.extend_from_slice(format!("filename {}\n", super::quote_path(&x.path)).as_bytes());
                }
                out.push(b'\t');
                out.extend_from_slice(lines[i + k]);
                if !lines[i + k].ends_with(b"\n") {
                    out.push(b'\n');
                }
            }
            i += n;
        }
        cx.write(&out)?;
        return Ok(0);
    }
    let alen = if o.has("l") { repo.algo.hex_len() } else { repo.abbrev_len() + 1 };
    let name = |x: &Origin| {
        let id = Ident::parse(&info[&x.commit].author);
        if o.has("e") { format!("<{}>", id.mail) } else { id.name }
    };
    let wn = org[lo..hi].iter().map(|x| name(x).chars().count()).max().unwrap_or(0);
    let wf = org[lo..hi].iter().map(|x| x.path.len()).max().unwrap_or(0);
    let show_file = o.has("f") || org.iter().any(|x| x.path != p);
    let wl = hi.to_string().len();
    for (k, x) in org[lo..hi].iter().enumerate() {
        let id = Ident::parse(&info[&x.commit].author);
        let h = if x.boundary && !o.has("root") { format!("^{}", x.commit.short(alen - 1)) } else { x.commit.short(alen) };
        let f = if show_file { format!(" {:wf$}", String::from_utf8_lossy(&x.path)) } else { String::new() };
        let meta = if o.has("s") {
            format!(" {:>wl$}) ", lo + k + 1)
        } else {
            let n = name(x);
            let pad = " ".repeat(wn - n.chars().count());
            format!(" ({}{} {} {:>wl$}) ", n, pad, crate::date::format(id.time, id.tz, o.get("date").unwrap_or("iso")), lo + k + 1)
        };
        out.extend_from_slice(format!("{}{}{}", h, f, meta).as_bytes());
        let l = lines[lo + k];
        out.extend_from_slice(l);
        if !l.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
    cx.write(&out)?;
    Ok(0)
}
