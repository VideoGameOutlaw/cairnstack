//! Unified diff output.

use super::{diff, split_lines, Change, Opts};

/// ANSI colors used by diff output; empty strings when color is off.
#[derive(Clone, Copy)]
pub struct Colors {
    pub meta: &'static str,
    pub frag: &'static str,
    pub old: &'static str,
    pub new: &'static str,
    pub commit: &'static str,
    pub reset: &'static str,
}

pub const PLAIN: Colors = Colors { meta: "", frag: "", old: "", new: "", commit: "", reset: "" };
pub const ANSI: Colors = Colors {
    meta: "\x1b[1m",
    frag: "\x1b[36m",
    old: "\x1b[31m",
    new: "\x1b[32m",
    commit: "\x1b[33m",
    reset: "\x1b[m",
};

/// Group changes into hunks that share context.
pub fn hunks(ch: &[Change], ctx: usize) -> Vec<&[Change]> {
    let mut out = Vec::new();
    let mut s = 0;
    for i in 1..=ch.len() {
        if i == ch.len() || ch[i].a0 - ch[i - 1].a1 > 2 * ctx {
            out.push(&ch[s..i]);
            s = i;
        }
    }
    out
}

/// Git's default hunk heading: a line starting with a letter, '_' or '$'.
fn func_line(l: &[u8]) -> Option<&[u8]> {
    let c = *l.first()?;
    if !(c.is_ascii_alphabetic() || c == b'_' || c == b'$') {
        return None;
    }
    let mut n = l.len().min(80);
    while n > 0 && matches!(l[n - 1], b' ' | 9..=13) {
        n -= 1;
    }
    Some(&l[..n])
}

fn range(start: usize, n: usize) -> String {
    let s = if n == 0 { start } else { start + 1 };
    if n == 1 {
        s.to_string()
    } else {
        format!("{},{}", s, n)
    }
}

fn line(out: &mut Vec<u8>, color: &str, reset: &str, mark: u8, l: &[u8]) {
    let (body, nl) = match l.strip_suffix(b"\n") {
        Some(b) => (b, true),
        None => (l, false),
    };
    out.extend_from_slice(color.as_bytes());
    out.push(mark);
    out.extend_from_slice(body);
    out.extend_from_slice(reset.as_bytes());
    out.push(b'\n');
    if !nl {
        out.extend_from_slice(b"\\ No newline at end of file\n");
    }
}

/// Writes hunk headers, tracking the nearest heading above each hunk. The heading
/// carries over when a later hunk has none nearer.
pub struct Headings<'a> {
    last: &'a [u8],
    scanned: usize,
}

impl<'a> Headings<'a> {
    pub fn new() -> Headings<'a> {
        Headings { last: b"", scanned: 0 }
    }
    /// Header for old lines s1..e1 and new lines s2..e2.
    pub fn put(&mut self, out: &mut Vec<u8>, la: &[&'a [u8]], old: (usize, usize), new: (usize, usize), c: &Colors) {
        if let Some(t) = (self.scanned..old.0).rev().find_map(|i| func_line(la[i])) {
            self.last = t;
        }
        self.scanned = self.scanned.max(old.0);
        out.extend_from_slice(
            format!("{}@@ -{} +{} @@{}", c.frag, range(old.0, old.1 - old.0), range(new.0, new.1 - new.0), c.reset).as_bytes(),
        );
        if !self.last.is_empty() {
            out.push(b' ');
            out.extend_from_slice(self.last);
        }
        out.push(b'\n');
    }
}

impl Default for Headings<'_> {
    fn default() -> Self {
        Self::new()
    }
}

/// Hunk bodies for two blobs; empty when equal under the options.
pub fn unified(a: &[u8], b: &[u8], o: Opts, ctx: usize, c: &Colors) -> Vec<u8> {
    let (la, lb) = (split_lines(a), split_lines(b));
    let ch = diff(&la, &lb, o);
    let mut out = Vec::new();
    let mut heads = Headings::new();
    for h in hunks(&ch, ctx) {
        let (f, l) = (h[0], h[h.len() - 1]);
        let pre = ctx.min(f.a0).min(f.b0);
        let (s1, s2) = (f.a0 - pre, f.b0 - pre);
        let post = ctx.min(la.len() - l.a1).min(lb.len() - l.b1);
        let (e1, e2) = (l.a1 + post, l.b1 + post);
        heads.put(&mut out, &la, (s1, e1), (s2, e2), c);
        // Context shows the new side, as git does when whitespace is ignored.
        let mut j = s2;
        for x in h {
            for l in &lb[j..x.b0] {
                line(&mut out, "", "", b' ', l);
            }
            for l in &la[x.a0..x.a1] {
                line(&mut out, c.old, c.reset, b'-', l);
            }
            for l in &lb[x.b0..x.b1] {
                line(&mut out, c.new, c.reset, b'+', l);
            }
            j = x.b1;
        }
        for l in &lb[j..e2] {
            line(&mut out, "", "", b' ', l);
        }
    }
    out
}

/// (added, deleted) line counts.
pub fn stat(a: &[u8], b: &[u8], o: Opts) -> (usize, usize) {
    let (la, lb) = (split_lines(a), split_lines(b));
    diff(&la, &lb, o).iter().fold((0, 0), |s, c| (s.0 + c.b1 - c.b0, s.1 + c.a1 - c.a0))
}
