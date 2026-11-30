//! Line diffs compatible with git's output.

pub mod compact;
pub mod histogram;
pub mod myers;
pub mod patience;
pub mod rename;
pub mod tree;
pub mod unified;
pub mod word;

use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Algorithm {
    #[default]
    Myers,
    Minimal,
    Patience,
    Histogram,
}

impl Algorithm {
    pub fn parse(s: &str) -> Option<Algorithm> {
        Some(match s {
            "myers" | "default" => Algorithm::Myers,
            "minimal" => Algorithm::Minimal,
            "patience" => Algorithm::Patience,
            "histogram" => Algorithm::Histogram,
            _ => return None,
        })
    }
}

/// Whitespace handling when comparing lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Ws {
    #[default]
    Exact,
    /// -b
    Change,
    /// -w
    All,
    /// --ignore-space-at-eol
    Eol,
}

#[derive(Clone, Copy, Debug)]
pub struct Opts {
    pub algo: Algorithm,
    pub indent: bool,
    pub ws: Ws,
}

impl Default for Opts {
    fn default() -> Opts {
        Opts { algo: Algorithm::Myers, indent: true, ws: Ws::Exact }
    }
}

/// Lines a0..a1 of the old file are replaced by b0..b1 of the new one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub a0: usize,
    pub a1: usize,
    pub b0: usize,
    pub b1: usize,
}

/// Split into lines, each keeping its newline.
pub fn split_lines(d: &[u8]) -> Vec<&[u8]> {
    d.split_inclusive(|&c| c == b'\n').collect()
}

fn ws_key(l: &[u8], ws: Ws) -> Vec<u8> {
    let sp = |c: u8| matches!(c, b' ' | 9..=13);
    let end = l.iter().rposition(|&c| !sp(c)).map_or(0, |i| i + 1);
    let t = &l[..end];
    match ws {
        Ws::Exact => l.to_vec(),
        Ws::Eol => t.to_vec(),
        Ws::All => t.iter().copied().filter(|&c| !sp(c)).collect(),
        Ws::Change => {
            let mut v = Vec::with_capacity(t.len());
            let mut in_sp = false;
            for &c in t {
                if sp(c) {
                    in_sp = true;
                    continue;
                }
                if in_sp {
                    v.push(b' ');
                    in_sp = false;
                }
                v.push(c);
            }
            v
        }
    }
}

/// Map equal lines to equal integers.
fn intern<'x>(a: &[&'x [u8]], b: &[&'x [u8]], ws: Ws) -> (Vec<u32>, Vec<u32>) {
    if ws == Ws::Exact {
        let mut m: HashMap<&'x [u8], u32> = HashMap::with_capacity(a.len());
        let mut go = |l: &&'x [u8]| -> u32 {
            let n = m.len() as u32;
            *m.entry(*l).or_insert(n)
        };
        let x = a.iter().map(&mut go).collect();
        let y = b.iter().map(&mut go).collect();
        return (x, y);
    }
    let mut m: HashMap<Vec<u8>, u32> = HashMap::new();
    let mut go = |l: &&[u8]| -> u32 {
        let n = m.len() as u32;
        *m.entry(ws_key(l, ws)).or_insert(n)
    };
    let x = a.iter().map(&mut go).collect();
    let y = b.iter().map(&mut go).collect();
    (x, y)
}

/// Diff two line sequences.
pub fn diff(a: &[&[u8]], b: &[&[u8]], o: Opts) -> Vec<Change> {
    let (ia, ib) = intern(a, b, o.ws);
    let (mut ca, mut cb) = (vec![false; ia.len()], vec![false; ib.len()]);
    match o.algo {
        Algorithm::Myers => myers::run(&ia, &ib, &mut ca, &mut cb, false),
        Algorithm::Minimal => myers::run(&ia, &ib, &mut ca, &mut cb, true),
        Algorithm::Histogram => histogram::run(&ia, &ib, &mut ca, &mut cb),
        Algorithm::Patience => patience::run(&ia, &ib, &mut ca, &mut cb),
    }
    compact::compact(&ia, a, &mut ca, &mut cb, o.indent);
    compact::compact(&ib, b, &mut cb, &mut ca, o.indent);
    script(&ca, &cb)
}

/// Turn change flags into a script.
fn script(ca: &[bool], cb: &[bool]) -> Vec<Change> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < ca.len() || j < cb.len() {
        let (i0, j0) = (i, j);
        while i < ca.len() && ca[i] {
            i += 1;
        }
        while j < cb.len() && cb[j] {
            j += 1;
        }
        if i > i0 || j > j0 {
            out.push(Change { a0: i0, a1: i, b0: j0, b1: j });
        }
        i += 1;
        j += 1;
    }
    out
}

/// Git's binary test: a NUL in the first 8000 bytes.
pub fn is_binary(d: &[u8]) -> bool {
    d[..d.len().min(8000)].contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Applying the script to `a` must give `b`, for every algorithm.
    #[test]
    fn scripts_reconstruct_the_target() {
        let mut x = 42u32;
        let mut r = |n: u32| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            (x >> 10) % n
        };
        for round in 0..400 {
            let alpha = 2 + r(12);
            let a: Vec<Vec<u8>> = (0..r(60)).map(|_| format!("{}{}\n", " ".repeat(r(3) as usize), r(alpha)).into_bytes()).collect();
            let mut b = a.clone();
            for _ in 0..r(10) {
                let p = r(b.len() as u32 + 1) as usize;
                if r(2) == 0 && p < b.len() {
                    b.remove(p);
                } else {
                    b.insert(p, format!("{}\n", r(alpha)).into_bytes());
                }
            }
            let ra: Vec<&[u8]> = a.iter().map(|v| v.as_slice()).collect();
            let rb: Vec<&[u8]> = b.iter().map(|v| v.as_slice()).collect();
            for algo in [Algorithm::Myers, Algorithm::Minimal, Algorithm::Patience, Algorithm::Histogram] {
                let s = diff(&ra, &rb, Opts { algo, ..Default::default() });
                let mut out: Vec<&[u8]> = Vec::new();
                let mut i = 0;
                for c in &s {
                    out.extend(&ra[i..c.a0]);
                    out.extend(&rb[c.b0..c.b1]);
                    i = c.a1;
                }
                out.extend(&ra[i..]);
                assert_eq!(out, rb, "round {round} {algo:?}");
            }
        }
    }
}
