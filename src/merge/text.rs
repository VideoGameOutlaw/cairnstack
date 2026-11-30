//! Three-way text merge with git's conflict refinement and marker styles.

use crate::diff::{diff, split_lines, Algorithm, Change, Opts};

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Style {
    #[default]
    Merge,
    Diff3,
    Zdiff3,
}

impl Style {
    pub fn parse(s: &str) -> Option<Style> {
        Some(match s {
            "merge" => Style::Merge,
            "diff3" => Style::Diff3,
            "zdiff3" => Style::Zdiff3,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Favor {
    #[default]
    None,
    Ours,
    Theirs,
    Union,
}

#[derive(Clone, Debug)]
pub struct MergeOpts<'a> {
    pub style: Style,
    pub favor: Favor,
    pub marker: usize,
    pub ours: &'a str,
    pub base: &'a str,
    pub theirs: &'a str,
    pub algo: Algorithm,
}

/// A merged region. Mode 0 is a conflict, 1 takes ours, 2 takes theirs, 3 both,
/// 4 is a conflict that turned out identical.
#[derive(Clone, Copy, Debug)]
struct Region {
    mode: u8,
    i0: usize,
    n0: usize,
    i1: usize,
    n1: usize,
    i2: usize,
    n2: usize,
}

fn push(v: &mut Vec<Region>, r: Region) {
    if let Some(m) = v.last_mut() {
        if r.i1 <= m.i1 + m.n1 || r.i2 <= m.i2 + m.n2 {
            if r.mode != m.mode {
                m.mode = 0;
            }
            m.n0 = r.i0 + r.n0 - m.i0;
            m.n1 = r.i1 + r.n1 - m.i1;
            m.n2 = r.i2 + r.n2 - m.i2;
            return;
        }
    }
    v.push(r);
}

/// Merge; returns the text and the number of conflicts.
pub fn merge(base: &[u8], ours: &[u8], theirs: &[u8], o: &MergeOpts) -> (Vec<u8>, usize) {
    let (l0, l1, l2) = (split_lines(base), split_lines(ours), split_lines(theirs));
    let dopt = Opts { algo: o.algo, indent: false, ..Default::default() };
    let (s1, s2) = (diff(&l0, &l1, dopt), diff(&l0, &l2, dopt));
    if s1.is_empty() {
        return (theirs.to_vec(), 0);
    }
    if s2.is_empty() {
        return (ours.to_vec(), 0);
    }
    let mut v = regions(&s1, &s2, &l0, &l1, &l2);
    match o.style {
        Style::Merge => {
            v = refine(v, &l1, &l2, dopt);
            v = simplify(v);
        }
        Style::Zdiff3 => trim(&mut v, &l1, &l2),
        Style::Diff3 => {}
    }
    render(&v, &l0, &l1, &l2, o)
}

fn regions(s1: &[Change], s2: &[Change], l0: &[&[u8]], l1: &[&[u8]], l2: &[&[u8]]) -> Vec<Region> {
    let mut v = Vec::new();
    let (mut i, mut j) = (0, 0);
    let ours = |c: &Change, i2: usize| Region {
        mode: 1,
        i0: c.a0,
        n0: c.a1 - c.a0,
        i1: c.b0,
        n1: c.b1 - c.b0,
        i2,
        n2: c.a1 - c.a0,
    };
    let theirs = |c: &Change, i1: usize| Region {
        mode: 2,
        i0: c.a0,
        n0: c.a1 - c.a0,
        i1,
        n1: c.a1 - c.a0,
        i2: c.b0,
        n2: c.b1 - c.b0,
    };
    while i < s1.len() && j < s2.len() {
        let (a, b) = (&s1[i], &s2[j]);
        if a.a1 < b.a0 {
            push(&mut v, ours(a, b.b0 + a.a0 - b.a0));
            i += 1;
            continue;
        }
        if b.a1 < a.a0 {
            push(&mut v, theirs(b, a.b0 + b.a0 - a.a0));
            j += 1;
            continue;
        }
        let same = a.a0 == b.a0 && a.a1 == b.a1 && l1[a.b0..a.b1] == l2[b.b0..b.b1];
        if !same {
            let off = a.a0 as i64 - b.a0 as i64;
            let ffo = off + (a.a1 - a.a0) as i64 - (b.a1 - b.a0) as i64;
            let (mut i0, mut i1, mut i2) = (a.a0 as i64, a.b0 as i64, b.b0 as i64);
            if off > 0 {
                i0 -= off;
                i1 -= off;
            } else {
                i2 += off;
            }
            let mut n0 = a.a1 as i64 - i0;
            let mut n1 = a.b1 as i64 - i1;
            let mut n2 = b.b1 as i64 - i2;
            if ffo < 0 {
                n0 -= ffo;
                n1 -= ffo;
            } else {
                n2 += ffo;
            }
            let u = |x: i64| x.max(0) as usize;
            push(&mut v, Region { mode: 0, i0: u(i0), n0: u(n0), i1: u(i1), n1: u(n1), i2: u(i2), n2: u(n2) });
        }
        let (e1, e2) = (a.a1, b.a1);
        if e1 >= e2 {
            j += 1;
        }
        if e2 >= e1 {
            i += 1;
        }
    }
    for c in &s1[i..] {
        push(&mut v, ours(c, (c.a0 + l2.len()).saturating_sub(l0.len())));
    }
    for c in &s2[j..] {
        push(&mut v, theirs(c, (c.a0 + l1.len()).saturating_sub(l0.len())));
    }
    v
}

/// Diff both sides of each conflict against each other and keep only differences.
fn refine(v: Vec<Region>, l1: &[&[u8]], l2: &[&[u8]], o: Opts) -> Vec<Region> {
    let mut out = Vec::new();
    for m in v {
        if m.mode != 0 || m.n1 == 0 || m.n2 == 0 {
            out.push(m);
            continue;
        }
        let d = diff(&l1[m.i1..m.i1 + m.n1], &l2[m.i2..m.i2 + m.n2], o);
        if d.is_empty() {
            out.push(Region { mode: 4, ..m });
        }
        for c in d {
            out.push(Region { i1: m.i1 + c.a0, n1: c.a1 - c.a0, i2: m.i2 + c.b0, n2: c.b1 - c.b0, ..m });
        }
    }
    out
}

/// Join conflicts separated by three or fewer lines.
fn simplify(v: Vec<Region>) -> Vec<Region> {
    let mut out: Vec<Region> = Vec::new();
    for r in v {
        if let Some(m) = out.last_mut() {
            if m.mode == 0 && r.mode == 0 && r.i1 as i64 - (m.i1 + m.n1) as i64 <= 3 {
                m.n1 = r.i1 + r.n1 - m.i1;
                m.n2 = r.i2 + r.n2 - m.i2;
                continue;
            }
        }
        out.push(r);
    }
    out
}

/// zdiff3: move lines common to both sides out of the conflict.
fn trim(v: &mut [Region], l1: &[&[u8]], l2: &[&[u8]]) {
    for m in v.iter_mut().filter(|m| m.mode == 0) {
        while m.n1 > 0 && m.n2 > 0 && l1[m.i1] == l2[m.i2] {
            m.i1 += 1;
            m.i2 += 1;
            m.n1 -= 1;
            m.n2 -= 1;
        }
        while m.n1 > 0 && m.n2 > 0 && l1[m.i1 + m.n1 - 1] == l2[m.i2 + m.n2 - 1] {
            m.n1 -= 1;
            m.n2 -= 1;
        }
    }
}

fn crlf(l: &[&[u8]], i: usize) -> Option<bool> {
    let ends = |s: &[u8]| s.len() > 1 && s[s.len() - 2] == b'\r';
    if l.is_empty() {
        return None;
    }
    let s = l[i.min(l.len() - 1)];
    if s.ends_with(b"\n") {
        return Some(ends(s));
    }
    if i == 0 {
        return None;
    }
    Some(ends(l[i - 1]))
}

fn render(v: &[Region], l0: &[&[u8]], l1: &[&[u8]], l2: &[&[u8]], o: &MergeOpts) -> (Vec<u8>, usize) {
    let mut out = Vec::new();
    let mut conflicts = 0;
    let mut i = 0;
    let copy = |out: &mut Vec<u8>, ls: &[&[u8]], cr: bool, nl: bool| {
        for l in ls {
            out.extend_from_slice(l);
        }
        if nl && ls.last().is_some_and(|l| !l.ends_with(b"\n")) {
            out.extend_from_slice(if cr { b"\r\n" } else { b"\n" });
        }
    };
    for m in v {
        let mode = match (m.mode, o.favor) {
            (0, Favor::Ours) => 1,
            (0, Favor::Theirs) => 2,
            (0, Favor::Union) => 3,
            (x, _) => x,
        };
        let eol = |l: &[&[u8]], i: usize| crlf(l, i.saturating_sub(1)) != Some(false);
        let cr = crlf(l1, m.i1.saturating_sub(1)).is_some()
            && eol(l1, m.i1)
            && eol(l2, m.i2)
            && crlf(l0, 0) == Some(true);
        match mode {
            0 => {
                conflicts += 1;
                copy(&mut out, &l1[i..m.i1], false, false);
                let mark = |out: &mut Vec<u8>, c: char, label: &str| {
                    if out.last().is_some_and(|&b| b != b'\n') {
                        out.push(b'\n');
                    }
                    out.extend(std::iter::repeat_n(c as u8, o.marker));
                    if !label.is_empty() {
                        out.push(b' ');
                        out.extend_from_slice(label.as_bytes());
                    }
                    out.extend_from_slice(if cr { b"\r\n" } else { b"\n" });
                };
                mark(&mut out, '<', o.ours);
                copy(&mut out, &l1[m.i1..m.i1 + m.n1], cr, true);
                if o.style != Style::Merge {
                    mark(&mut out, '|', o.base);
                    copy(&mut out, &l0[m.i0..m.i0 + m.n0], cr, true);
                }
                mark(&mut out, '=', "");
                copy(&mut out, &l2[m.i2..m.i2 + m.n2], cr, true);
                mark(&mut out, '>', o.theirs);
            }
            1..=3 => {
                copy(&mut out, &l1[i..m.i1], false, false);
                if mode & 1 != 0 {
                    copy(&mut out, &l1[m.i1..m.i1 + m.n1], cr, mode & 2 != 0);
                }
                if mode & 2 != 0 {
                    copy(&mut out, &l2[m.i2..m.i2 + m.n2], cr, false);
                }
            }
            _ => continue,
        }
        i = m.i1 + m.n1;
    }
    copy(&mut out, &l1[i..], false, false);
    (out, conflicts)
}
