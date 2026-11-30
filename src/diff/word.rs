//! Word diff: each hunk's removed and added text is tokenized and diffed again.

use super::unified::Colors;
use super::{diff, split_lines, Opts};
use crate::regex::Regex;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Style {
    /// [-removed-]{+added+}
    Plain,
    Color,
    Porcelain,
}

/// Word spans of a text.
fn words(t: &[u8], re: Option<&Regex>) -> Vec<(usize, usize)> {
    let mut v = Vec::new();
    let mut i = 0;
    if let Some(re) = re {
        while let Some((s, e)) = re.find_at(t, i) {
            if e == s {
                i = s + 1;
            } else {
                // A match never spans lines.
                let e = t[s..e].iter().position(|&c| c == b'\n').map_or(e, |k| s + k);
                if e > s {
                    v.push((s, e));
                }
                i = e.max(s + 1);
            }
            if i > t.len() {
                break;
            }
        }
        return v;
    }
    let sp = |c: u8| matches!(c, b' ' | 9..=13);
    while i < t.len() {
        if sp(t[i]) {
            i += 1;
            continue;
        }
        let s = i;
        while i < t.len() && !sp(t[i]) {
            i += 1;
        }
        v.push((s, i));
    }
    v
}

fn emit(out: &mut Vec<u8>, t: &[u8], style: Style, kind: u8, c: &Colors) {
    for part in t.split_inclusive(|&x| x == b'\n') {
        let (body, nl) = match part.strip_suffix(b"\n") {
            Some(b) => (b, true),
            None => (part, false),
        };
        match style {
            Style::Porcelain => {
                if !body.is_empty() {
                    out.push(kind);
                    out.extend_from_slice(body);
                    out.push(b'\n');
                }
                if nl {
                    out.extend_from_slice(b"~\n");
                }
                continue;
            }
            _ if body.is_empty() || kind == b' ' => out.extend_from_slice(body),
            Style::Plain => {
                let (l, r) = if kind == b'-' { ("[-", "-]") } else { ("{+", "+}") };
                let col = if kind == b'-' { c.old } else { c.new };
                for s in [col.as_bytes(), l.as_bytes(), body, r.as_bytes(), c.reset.as_bytes()] {
                    out.extend_from_slice(s);
                }
            }
            Style::Color => {
                let col = if kind == b'-' { c.old } else { c.new };
                for s in [col.as_bytes(), body, c.reset.as_bytes()] {
                    out.extend_from_slice(s);
                }
            }
        }
        if nl {
            out.push(b'\n');
        }
    }
}

/// Render hunks in word-diff form.
pub fn word_diff(a: &[u8], b: &[u8], o: Opts, ctx: usize, style: Style, re: Option<&Regex>, c: &Colors) -> Vec<u8> {
    let (la, lb) = (split_lines(a), split_lines(b));
    let ch = diff(&la, &lb, o);
    let mut out = Vec::new();
    let mut heads = super::unified::Headings::new();
    for h in super::unified::hunks(&ch, ctx) {
        let (f, l) = (h[0], h[h.len() - 1]);
        let pre = ctx.min(f.a0).min(f.b0);
        let post = ctx.min(la.len() - l.a1).min(lb.len() - l.b1);
        let (s1, s2, e1, e2) = (f.a0 - pre, f.b0 - pre, l.a1 + post, l.b1 + post);
        heads.put(&mut out, &la, (s1, e1), (s2, e2), c);
        let mut j = s2;
        let context = |out: &mut Vec<u8>, ls: &[&[u8]]| {
            for l in ls {
                if style == Style::Porcelain {
                    // Whole context lines appear even when blank.
                    out.push(b' ');
                    out.extend_from_slice(l.strip_suffix(b"\n").unwrap_or(l));
                    out.extend_from_slice(b"\n~\n");
                    continue;
                }
                emit(out, l, style, b' ', c);
                if !l.ends_with(b"\n") {
                    out.push(b'\n');
                }
            }
        };
        for x in h {
            context(&mut out, &lb[j..x.b0]);
            block(&mut out, &la[x.a0..x.a1].concat(), &lb[x.b0..x.b1].concat(), style, re, c);
            j = x.b1;
        }
        context(&mut out, &lb[j..e2]);
    }
    out
}

fn block(out: &mut Vec<u8>, a: &[u8], b: &[u8], style: Style, re: Option<&Regex>, c: &Colors) {
    if b.is_empty() {
        // A pure removal shows its whitespace too.
        emit(out, a, style, b'-', c);
        if !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        return;
    }
    let (wa, wb) = (words(a, re), words(b, re));
    let ta: Vec<&[u8]> = wa.iter().map(|&(s, e)| &a[s..e]).collect();
    let tb: Vec<&[u8]> = wb.iter().map(|&(s, e)| &b[s..e]).collect();
    let mut pos = 0;
    for x in diff(&ta, &tb, Opts { indent: false, ..Default::default() }) {
        // Text between words comes from the new side.
        let (bs, be) = if x.b0 < x.b1 {
            (wb[x.b0].0, wb[x.b1 - 1].1)
        } else {
            let p = if x.b0 == 0 { 0 } else { wb[x.b0 - 1].1 };
            (p, p)
        };
        emit(out, &b[pos..bs], style, b' ', c);
        if x.a0 < x.a1 {
            emit(out, &a[wa[x.a0].0..wa[x.a1 - 1].1], style, b'-', c);
        }
        if bs < be {
            emit(out, &b[bs..be], style, b'+', c);
        }
        pos = be;
    }
    emit(out, &b[pos..], style, b' ', c);
    if !out.ends_with(b"\n") {
        out.push(b'\n');
        if style == Style::Porcelain {
            out.extend_from_slice(b"~\n");
        }
    }
}
