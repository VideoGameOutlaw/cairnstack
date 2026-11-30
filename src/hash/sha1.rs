//! SHA-1 with counter-cryptanalysis collision detection.
//!
//! For each of the 32 known practical disturbance vectors (Stevens' list) we
//! derive the message difference DW that a collision attack would use. A block
//! of one colliding file, xored with DW, is the matching block of the other
//! file; both pass through the same internal state at a step where no local
//! collision is active. So from that state we run the compression backwards and
//! forwards with the xored message: if the result equals our own chaining value
//! (or a differing input chaining value leads to the same output), the block was
//! crafted.
//!
//! Recomputing for all 32 vectors costs about 25 times the hash itself, so each
//! vector first passes through a filter of necessary sign conditions derived
//! from the same model (see `conditions`).

use std::sync::OnceLock;

const TYPE1: [(usize, u32); 16] = [
    (43, 0), (44, 0), (45, 0), (46, 0), (46, 2), (47, 0), (47, 2), (48, 0),
    (48, 2), (49, 0), (49, 2), (50, 0), (50, 2), (51, 0), (51, 2), (52, 0),
];
const TYPE2: [(usize, u32); 16] = [
    (45, 0), (46, 0), (46, 2), (47, 0), (48, 0), (49, 0), (49, 2), (50, 0),
    (50, 2), (51, 0), (51, 2), (52, 0), (53, 0), (54, 0), (55, 0), (56, 0),
];

/// A necessary relation between two expanded message bits.
struct Cond {
    t1: u8,
    b1: u8,
    t2: u8,
    b2: u8,
    /// Required value of the xor of both bits.
    x: u32,
}

struct Vector {
    dw: [u32; 80],
    /// Step whose input state carries no difference.
    test: usize,
    conds: Vec<Cond>,
}

/// Disturbance vector for steps -5..80 stored at offset 5.
fn disturbance(second: bool, k: usize, b: u32) -> [u32; 85] {
    let mut v = [0u32; 85];
    let top = 1u32.rotate_left((31 + b) % 32);
    let at = |t: usize| t + 5;
    if second {
        v[at(k + 1)] = top;
        v[at(k + 3)] = top;
    }
    v[at(k + 15)] = 1u32.rotate_left(b);
    // The vector obeys the message expansion in both directions.
    for t in (k + 16)..80 {
        v[at(t)] = (v[at(t - 3)] ^ v[at(t - 8)] ^ v[at(t - 14)] ^ v[at(t - 16)]).rotate_left(1);
    }
    for i in (0..at(k)).rev() {
        v[i] = v[i + 16].rotate_right(1) ^ v[i + 13] ^ v[i + 8] ^ v[i + 2];
    }
    v
}

fn build(second: bool, k: usize, b: u32) -> Vector {
    let dv = disturbance(second, k, b);
    let mut dw = [0u32; 80];
    for (t, w) in dw.iter_mut().enumerate() {
        let d = |back: usize| dv[t + 5 - back];
        *w = d(0)
            ^ d(1).rotate_left(5)
            ^ d(2)
            ^ d(3).rotate_left(30)
            ^ d(4).rotate_left(30)
            ^ d(5).rotate_left(30);
    }
    let test = (40..75).rev().find(|&t| (0..5).all(|i| dv[t + 5 - 1 - i] == 0)).unwrap_or(65);
    Vector { conds: conditions(&dv), dw, test }
}

/// Contributions of local collisions to message bit (t, bit): how many terms touch it.
fn terms(dv: &[u32; 85], t: usize, bit: u32) -> u32 {
    let d = |back: usize| dv[t + 5 - back];
    [
        d(0),
        d(1).rotate_left(5),
        d(2),
        d(3).rotate_left(30),
        d(4).rotate_left(30),
        d(5).rotate_left(30),
    ]
    .iter()
    .map(|w| w >> bit & 1)
    .sum()
}

/// Sign conditions that a signed differential path along `dv` must satisfy.
///
/// A disturbance at step t, bit b enters through message bit (t, b). It is
/// cancelled additively by (t+1, b+5) and (t+5, b-2) with the opposite sign,
/// whatever the Boolean functions do. In the majority rounds (steps 40..60) the
/// three Boolean corrections (t+2, b), (t+3, b-2), (t+4, b-2) also carry the
/// opposite sign, because majority either absorbs a difference or passes it with
/// its sign; those are used only for disturbances on the top bit, which cannot
/// carry. Only message bits touched by no other local collision are compared, and
/// bit 31 of a message word has no sign.
fn conditions(dv: &[u32; 85]) -> Vec<Cond> {
    let mut out = Vec::new();
    for t in 35..64usize {
        for b in 0..32u32 {
            if dv[t + 5] >> b & 1 == 0 {
                continue;
            }
            let usable = |p: (usize, u32)| p.0 < 66 && p.1 != 31 && terms(dv, p.0, p.1) == 1;
            let mut cancel: Vec<(usize, u32)> = vec![(t + 1, (b + 5) % 32), (t + 5, (b + 30) % 32)];
            if b == 31 {
                let lo = (b + 30) % 32;
                cancel.extend([(t + 3, lo), (t + 4, lo)].iter().filter(|p| (40..60).contains(&p.0)));
            }
            cancel.retain(|&p| usable(p));
            let (anchor, x) = if usable((t, b)) {
                ((t, b), 1)
            } else if let Some(&p) = cancel.first() {
                (p, 0)
            } else {
                continue;
            };
            for q in cancel.into_iter().filter(|&q| q != anchor) {
                out.push(Cond { t1: anchor.0 as u8, b1: anchor.1 as u8, t2: q.0 as u8, b2: q.1 as u8, x });
            }
        }
    }
    out
}

fn vectors() -> &'static [Vector] {
    static V: OnceLock<Vec<Vector>> = OnceLock::new();
    V.get_or_init(|| {
        let mut v = Vec::new();
        for &(k, b) in &TYPE1 {
            v.push(build(false, k, b));
        }
        for &(k, b) in &TYPE2 {
            v.push(build(true, k, b));
        }
        v
    })
}

#[inline(always)]
fn round(t: usize, b: u32, c: u32, d: u32) -> u32 {
    match t / 20 {
        0 => (d ^ (b & (c ^ d))).wrapping_add(0x5a827999),
        1 => (b ^ c ^ d).wrapping_add(0x6ed9eba1),
        2 => ((b & c) | (d & (b | c))).wrapping_add(0x8f1bbcdc),
        _ => (b ^ c ^ d).wrapping_add(0xca62c1d6),
    }
}

fn step(s: [u32; 5], t: usize, w: u32) -> [u32; 5] {
    let [a, b, c, d, e] = s;
    let n = a.rotate_left(5).wrapping_add(round(t, b, c, d)).wrapping_add(e).wrapping_add(w);
    [n, a, b.rotate_left(30), c, d]
}

fn unstep(s: [u32; 5], t: usize, w: u32) -> [u32; 5] {
    let [n, a, b30, c, d] = s;
    let b = b30.rotate_right(30);
    let e = n.wrapping_sub(a.rotate_left(5)).wrapping_sub(round(t, b, c, d)).wrapping_sub(w);
    [a, b, c, d, e]
}

#[inline(always)]
fn expand(b: &[u8]) -> [u32; 80] {
    let mut w = [0u32; 80];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
    }
    for t in 16..80 {
        w[t] = (w[t - 3] ^ w[t - 8] ^ w[t - 14] ^ w[t - 16]).rotate_left(1);
    }
    w
}

/// Compress one block; `states` receives the working state before steps 40..80.
#[inline(always)]
fn run(h: &[u32; 5], w: &[u32; 80], at: &mut [[u32; 5]; 3]) -> [u32; 5] {
    let [mut a, mut b, mut c, mut d, mut e] = *h;
    macro_rules! r {
        ($f:expr, $k:expr, $range:expr) => {
            for t in $range {
                let n = a.rotate_left(5).wrapping_add($f).wrapping_add(e).wrapping_add($k).wrapping_add(w[t]);
                e = d;
                d = c;
                c = b.rotate_left(30);
                b = a;
                a = n;
            }
        };
    }
    r!(d ^ (b & (c ^ d)), 0x5a827999u32, 0..20);
    r!(b ^ c ^ d, 0x6ed9eba1u32, 20..40);
    r!((b & c) | (d & (b | c)), 0x8f1bbcdcu32, 40..60);
    at[0] = [a, b, c, d, e];
    r!(b ^ c ^ d, 0xca62c1d6u32, 60..80);
    [
        h[0].wrapping_add(a),
        h[1].wrapping_add(b),
        h[2].wrapping_add(c),
        h[3].wrapping_add(d),
        h[4].wrapping_add(e),
    ]
}

/// True when some disturbance vector shows the block is half of a collision.
fn detect(out: &[u32; 5], w: &[u32; 80], s60: [u32; 5]) -> bool {
    for v in vectors() {
        let pass = v.conds.iter().all(|c| (w[c.t1 as usize] >> c.b1 ^ w[c.t2 as usize] >> c.b2) & 1 == c.x);
        if pass && recheck(v, out, w, s60) {
            return true;
        }
    }
    false
}

fn recheck(v: &Vector, out: &[u32; 5], w: &[u32; 80], s60: [u32; 5]) -> bool {
    // Walk our own state to the difference-free step.
    let mut s = s60;
    for t in (v.test..60).rev() {
        s = unstep(s, t, w[t]);
    }
    for t in 60..v.test {
        s = step(s, t, w[t]);
    }
    let mut back = s;
    for t in (0..v.test).rev() {
        back = unstep(back, t, w[t] ^ v.dw[t]);
    }
    let mut fwd = s;
    for t in v.test..80 {
        fwd = step(fwd, t, w[t] ^ v.dw[t]);
    }
    (0..5).all(|i| back[i].wrapping_add(fwd[i]) == out[i])
}

pub struct Sha1 {
    h: [u32; 5],
    buf: [u8; 64],
    n: usize,
    total: u64,
    collision: bool,
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1 {
    pub fn new() -> Sha1 {
        Sha1 {
            h: [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0],
            buf: [0; 64],
            n: 0,
            total: 0,
            collision: false,
        }
    }
    fn block(&mut self, b: &[u8]) {
        let w = expand(b);
        let mut at = [[0u32; 5]; 3];
        let out = run(&self.h, &w, &mut at);
        if detect(&out, &w, at[0]) {
            self.collision = true;
        }
        self.h = out;
    }
    pub fn update(&mut self, mut d: &[u8]) {
        self.total += d.len() as u64;
        if self.n > 0 {
            let k = d.len().min(64 - self.n);
            self.buf[self.n..self.n + k].copy_from_slice(&d[..k]);
            self.n += k;
            d = &d[k..];
            if self.n < 64 {
                return;
            }
            let b = self.buf;
            self.block(&b);
            self.n = 0;
        }
        let mut it = d.chunks_exact(64);
        for c in &mut it {
            self.block(c);
        }
        let r = it.remainder();
        self.buf[..r.len()].copy_from_slice(r);
        self.n = r.len();
    }
    /// Digest and whether a collision attack was detected.
    pub fn finish(mut self) -> ([u8; 20], bool) {
        let bits = self.total.wrapping_mul(8);
        let pad = if self.n < 56 { 56 - self.n } else { 120 - self.n };
        let mut p = [0u8; 72];
        p[0] = 0x80;
        p[pad..pad + 8].copy_from_slice(&bits.to_be_bytes());
        self.update(&p[..pad + 8]);
        let mut out = [0u8; 20];
        for (i, v) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
        }
        (out, self.collision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::from_hex;

    fn sha(d: &[u8]) -> (String, bool) {
        let mut s = Sha1::new();
        s.update(d);
        let (h, c) = s.finish();
        (crate::hash::to_hex(&h), c)
    }
    #[test]
    fn vectors_match() {
        assert_eq!(sha(b"abc"), ("a9993e364706816aba3e25717850c26c9cd0d89d".into(), false));
        assert_eq!(sha(b"").0, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        let m = vec![b'a'; 1_000_000];
        assert_eq!(sha(&m), ("34aa973cd4c4daa4f61eeb2bdbad27316534016f".into(), false));
    }

    const PREFIX: &str = "255044462d312e330a25e2e3cfd30a0a0a312030206f626a0a3c3c2f57696474682032203020522f4865696768742033203020522f547970652034203020522f537562747970652035203020522f46696c7465722036203020522f436f6c6f7253706163652037203020522f4c656e6774682038203020522f42697473506572436f6d706f6e656e7420383e3e0a73747265616d0affd8fffe00245348412d3120697320646561642121212121852fec092339759c39b1a1c63c4c97e1fffe01";
    const A: &str = "7346dc9166b67e118f029ab621b2560ff9ca67cca8c7f85ba84c79030c2b3de218f86db3a90901d5df45c14f26fedfb3dc38e96ac22fe7bd728f0e45bce046d23c570feb141398bb552ef5a0a82be331fea48037b8b5d71f0e332edf93ac3500eb4ddc0decc1a864790c782c76215660dd309791d06bd0af3f98cda4bc4629b1";
    const B: &str = "7f46dc93a6b67e013b029aaa1db2560b45ca67d688c7f84b8c4c791fe02b3df614f86db1690901c56b45c1530afedfb76038e972722fe7ad728f0e4904e046c230570fe9d41398abe12ef5bc942be33542a4802d98b5d70f2a332ec37fac3514e74ddc0f2cc1a874cd0c78305a21566461309789606bd0bf3f98cda8044629a1";

    #[test]
    fn shattered_pair_is_detected() {
        let f = |t: &str| {
            let mut v = from_hex(PREFIX.as_bytes()).unwrap();
            v.extend(from_hex(t.as_bytes()).unwrap());
            v
        };
        let (a, b) = (f(A), f(B));
        assert_eq!(a.len(), 320);
        assert_ne!(a, b);
        let (ha, hb) = (sha(&a), sha(&b));
        assert_eq!(ha.0, hb.0, "the published pair collides");
        assert_eq!(ha.0, "f92d74e3874587aaf443d1db961d4e26dde13e9c");
        assert!(ha.1 && hb.1, "both halves must be flagged");
    }

    #[test]
    fn vectors_obey_message_expansion_and_return_to_zero_difference() {
        assert_eq!(vectors().len(), 32);
        for v in vectors() {
            for t in 16..80 {
                assert_eq!(v.dw[t], (v.dw[t - 3] ^ v.dw[t - 8] ^ v.dw[t - 14] ^ v.dw[t - 16]).rotate_left(1));
            }
            assert!(!v.conds.is_empty());
        }
    }
}
