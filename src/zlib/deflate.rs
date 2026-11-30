//! Deflate: hash-chain LZ77 with lazy matching and per-block choice between
//! stored, fixed and dynamic Huffman coding.

use crate::hash::crc::{adler32, crc32};

const WINDOW: usize = 32768;
const MIN: usize = 3;
const MAX: usize = 258;
const BLOCK_SYMS: usize = 16384;

struct Out {
    v: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Out {
    #[inline(always)]
    fn put(&mut self, bits: u32, k: u32) {
        self.acc |= (bits as u64) << self.n;
        self.n += k;
        while self.n >= 8 {
            self.v.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    fn align(&mut self) {
        if self.n > 0 {
            self.v.push(self.acc as u8);
            self.acc = 0;
            self.n = 0;
        }
    }
}

const fn len_table() -> [(u8, u8, u16); 259] {
    let mut t = [(0u8, 0u8, 0u16); 259];
    let mut code = 0u8;
    let mut base = 3usize;
    while code < 28 {
        let ext = if code < 8 { 0 } else { (code - 4) / 4 };
        let mut i = 0;
        while i < 1 << ext {
            if base + i < 259 {
                t[base + i] = (code, ext, i as u16);
            }
            i += 1;
        }
        base += 1 << ext;
        code += 1;
    }
    t[258] = (28, 0, 0);
    t
}
static LENS: [(u8, u8, u16); 259] = len_table();

#[inline(always)]
fn dist_code(d: usize) -> (usize, u32, u32) {
    let x = (d - 1) as u32;
    if x < 4 {
        return (x as usize, 0, 0);
    }
    let hb = 31 - x.leading_zeros();
    let ext = hb - 1;
    let code = (hb * 2 + (x >> ext & 1)) as usize;
    (code, ext, x & ((1 << ext) - 1))
}

/// Length-limited Huffman code lengths.
fn code_lengths(freq: &[u32], max: u32) -> Vec<u8> {
    let mut lens = vec![0u8; freq.len()];
    let mut live: Vec<(u32, usize)> = freq.iter().enumerate().filter(|x| *x.1 > 0).map(|(i, &f)| (f, i)).collect();
    if live.len() <= 1 {
        if let Some(&(_, i)) = live.first() {
            lens[i] = 1;
        }
        return lens;
    }
    live.sort_unstable();
    // Two-queue Huffman construction, then Kraft repair for the length limit.
    let n = live.len();
    let mut weight: Vec<u64> = live.iter().map(|x| x.0 as u64).collect();
    let mut parent = vec![0usize; 2 * n - 1];
    let (mut leaf, mut node) = (0usize, n);
    for k in n..2 * n - 1 {
        let mut sum = 0;
        for _ in 0..2 {
            let pick = if leaf < n && (node >= k || weight[leaf] <= weight[node]) {
                leaf += 1;
                leaf - 1
            } else {
                node += 1;
                node - 1
            };
            sum += weight[pick];
            parent[pick] = k;
        }
        weight.push(sum);
    }
    let mut depth = vec![0u32; 2 * n - 1];
    for k in (0..2 * n - 2).rev() {
        depth[k] = depth[parent[k]] + 1;
    }
    let mut d: Vec<u32> = depth[..n].iter().map(|&x| x.min(max)).collect();
    let mut kraft: i64 = d.iter().map(|&x| 1i64 << (max - x)).sum();
    let full = 1i64 << max;
    let mut i = 0;
    while kraft > full {
        // Lengthen the least frequent code that still can be lengthened.
        while d[i] >= max {
            i += 1;
        }
        kraft -= 1i64 << (max - d[i] - 1);
        d[i] += 1;
    }
    for j in (0..n).rev() {
        while d[j] > 1 && kraft + (1i64 << (max - d[j])) <= full {
            kraft += 1i64 << (max - d[j]);
            d[j] -= 1;
        }
    }
    for (j, &(_, s)) in live.iter().enumerate() {
        lens[s] = d[j] as u8;
    }
    lens
}

/// Canonical codes, bit-reversed for LSB-first output.
fn codes(lens: &[u8]) -> Vec<u32> {
    let mut count = [0u32; 17];
    for &l in lens {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u32; 17];
    for l in 1..17 {
        next[l] = (next[l - 1] + count[l - 1]) << 1;
    }
    lens.iter()
        .map(|&l| {
            if l == 0 {
                return 0;
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            c.reverse_bits() >> (32 - l as u32)
        })
        .collect()
}

/// Run-length encoded code lengths: (symbol, extra bits value, extra bit count).
fn rle(lens: &[u8]) -> Vec<(u8, u32, u32)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lens.len() {
        let v = lens[i];
        let mut run = 1;
        while i + run < lens.len() && lens[i + run] == v {
            run += 1;
        }
        let mut left = run;
        if v == 0 {
            while left >= 3 {
                let k = left.min(138);
                out.push(if k <= 10 { (17, k as u32 - 3, 3) } else { (18, k as u32 - 11, 7) });
                left -= k;
            }
        } else {
            out.push((v, 0, 0));
            left -= 1;
            while left >= 3 {
                let k = left.min(6);
                out.push((16, k as u32 - 3, 2));
                left -= k;
            }
        }
        for _ in 0..left {
            out.push((v, 0, 0));
        }
        i += run;
    }
    out
}

/// A symbol: literal when dist is 0, else a match.
type Sym = (u16, u16);

fn emit_block(o: &mut Out, syms: &[Sym], raw: &[u8], last: bool) {
    let mut lf = vec![0u32; 286];
    let mut df = vec![0u32; 30];
    lf[256] = 1;
    let mut extra = 0u64;
    for &(a, d) in syms {
        if d == 0 {
            lf[a as usize] += 1;
        } else {
            let (c, e, _) = LENS[a as usize];
            lf[257 + c as usize] += 1;
            let (dc, de, _) = dist_code(d as usize);
            df[dc] += 1;
            extra += e as u64 + de as u64;
        }
    }
    let ll = code_lengths(&lf, 15);
    let mut dl = code_lengths(&df, 15);
    if dl.iter().all(|&x| x == 0) {
        dl[0] = 1;
    }
    let nl = 286.min(ll.iter().rposition(|&x| x > 0).unwrap_or(256) + 1).max(257);
    let nd = dl.iter().rposition(|&x| x > 0).unwrap_or(0) + 1;
    let mut all = ll[..nl].to_vec();
    all.extend_from_slice(&dl[..nd]);
    let r = rle(&all);
    let mut cf = vec![0u32; 19];
    for x in &r {
        cf[x.0 as usize] += 1;
    }
    let cl = code_lengths(&cf, 7);
    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
    let nc = (ORDER.iter().rposition(|&i| cl[i] > 0).unwrap_or(0) + 1).max(4);
    let cost = |lf: &[u32], l: &[u8]| -> u64 { lf.iter().zip(l).map(|(&f, &l)| f as u64 * l as u64).sum() };
    let dyn_bits = 14
        + 3 * nc as u64
        + r.iter().map(|x| cl[x.0 as usize] as u64 + x.2 as u64).sum::<u64>()
        + cost(&lf, &ll)
        + cost(&df, &dl)
        + extra;
    let mut fl = vec![8u8; 288];
    fl[144..256].fill(9);
    fl[256..280].fill(7);
    let fd = vec![5u8; 30];
    let fix_bits = cost(&lf, &fl) + cost(&df, &fd) + extra;
    let stored = raw.len() as u64 * 8 + 40 * (raw.len() as u64 / 65535 + 1);
    if stored < dyn_bits.min(fix_bits) {
        emit_stored(o, raw, last);
        return;
    }
    o.put(last as u32, 1);
    let (ll, dl) = if fix_bits <= dyn_bits {
        o.put(1, 2);
        (fl, fd)
    } else {
        o.put(2, 2);
        o.put(nl as u32 - 257, 5);
        o.put(nd as u32 - 1, 5);
        o.put(nc as u32 - 4, 4);
        for &i in &ORDER[..nc] {
            o.put(cl[i] as u32, 3);
        }
        let cc = codes(&cl);
        for (s, v, k) in r {
            o.put(cc[s as usize], cl[s as usize] as u32);
            o.put(v, k);
        }
        (ll, dl)
    };
    let (lc, dc) = (codes(&ll), codes(&dl));
    for &(a, d) in syms {
        if d == 0 {
            o.put(lc[a as usize], ll[a as usize] as u32);
        } else {
            let (c, e, v) = LENS[a as usize];
            let s = 257 + c as usize;
            o.put(lc[s], ll[s] as u32);
            o.put(v as u32, e as u32);
            let (s, e, v) = dist_code(d as usize);
            o.put(dc[s], dl[s] as u32);
            o.put(v, e);
        }
    }
    o.put(lc[256], ll[256] as u32);
}

fn emit_stored(o: &mut Out, raw: &[u8], last: bool) {
    let mut it = raw.chunks(65535).peekable();
    if raw.is_empty() {
        o.put(last as u32, 3);
        o.align();
        o.v.extend_from_slice(&[0, 0, 0xff, 0xff]);
    }
    while let Some(c) = it.next() {
        o.put((last && it.peek().is_none()) as u32, 3);
        o.align();
        o.v.extend_from_slice(&(c.len() as u16).to_le_bytes());
        o.v.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        o.v.extend_from_slice(c);
    }
}

#[inline(always)]
fn match_len(d: &[u8], a: usize, b: usize) -> usize {
    let max = (d.len() - b).min(MAX);
    let (x, y) = (&d[a..a + max], &d[b..b + max]);
    let mut n = 0;
    while n + 8 <= max {
        let p = u64::from_le_bytes(x[n..n + 8].try_into().unwrap_or([0; 8]));
        let q = u64::from_le_bytes(y[n..n + 8].try_into().unwrap_or([0; 8]));
        if p != q {
            return n + ((p ^ q).trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    while n < max && x[n] == y[n] {
        n += 1;
    }
    n
}

/// Raw deflate. Level 0 stores, 1 is greedy with short chains, 9 searches deepest.
pub fn raw_deflate(d: &[u8], level: u32) -> Vec<u8> {
    let mut o = Out { v: Vec::with_capacity(d.len() / 2 + 64), acc: 0, n: 0 };
    if level == 0 {
        emit_stored(&mut o, d, true);
        return o.v;
    }
    let (chain, nice, lazy) = match level {
        1 => (4, 16, false),
        2..=3 => (8, 32, true),
        4..=5 => (16, 64, true),
        6 => (48, 128, true),
        _ => (512, 258, true),
    };
    let hbits = (usize::BITS - d.len().leading_zeros()).clamp(8, 15);
    let mut head = vec![u32::MAX; 1 << hbits];
    let mut prev = vec![u32::MAX; d.len().min(WINDOW)];
    let mask = WINDOW - 1;
    let hash = |i: usize| -> usize {
        let v = (d[i] as u32) << 16 | (d[i + 1] as u32) << 8 | d[i + 2] as u32;
        (v.wrapping_mul(0x9E37_79B1) >> (32 - hbits)) as usize
    };
    let mut syms: Vec<Sym> = Vec::with_capacity(BLOCK_SYMS.min(d.len() + 1));
    let mut start = 0;
    let mut i = 0;
    let mut pending: Option<(usize, usize)> = None;
    let insert = |i: usize, head: &mut [u32], prev: &mut [u32]| -> u32 {
        let h = hash(i);
        let p = head[h];
        prev[i & mask] = p;
        head[h] = i as u32;
        p
    };
    while i < d.len() {
        let mut best = (0usize, 0usize);
        if i + MIN <= d.len() {
            let mut p = insert(i, &mut head, &mut prev);
            let mut left = if pending.is_some_and(|m| m.0 >= nice / 2) { chain / 4 } else { chain };
            while p != u32::MAX && left > 0 {
                let q = p as usize;
                if i - q > WINDOW - 262 {
                    break;
                }
                if best.0 == 0 || (i + best.0 < d.len() && d[q + best.0] == d[i + best.0]) {
                    let l = match_len(d, q, i);
                    if l > best.0 {
                        best = (l, i - q);
                        if l >= nice {
                            break;
                        }
                    }
                }
                let np = prev[q & mask];
                if np != u32::MAX && np as usize >= q {
                    break;
                }
                p = np;
                left -= 1;
            }
            if best.0 < MIN || (best.0 == 3 && best.1 > 4096) {
                best = (0, 0);
            }
        }
        let mut advance = 1;
        match pending {
            Some(m) if m.0 >= best.0 => {
                // The match at i-1 wins; i is already inside it.
                syms.push((m.0 as u16, m.1 as u16));
                for k in i + 1..i - 1 + m.0 {
                    if k + MIN <= d.len() {
                        insert(k, &mut head, &mut prev);
                    }
                }
                advance = m.0 - 1;
                pending = None;
            }
            Some(_) => {
                syms.push((d[i - 1] as u16, 0));
                pending = Some(best);
            }
            None if best.0 > 0 && lazy && best.0 < nice => pending = Some(best),
            None if best.0 > 0 => {
                syms.push((best.0 as u16, best.1 as u16));
                for k in i + 1..i + best.0 {
                    if k + MIN <= d.len() {
                        insert(k, &mut head, &mut prev);
                    }
                }
                advance = best.0;
            }
            None => syms.push((d[i] as u16, 0)),
        }
        i += advance;
        if syms.len() >= BLOCK_SYMS && pending.is_none() {
            emit_block(&mut o, &syms, &d[start..i], i == d.len());
            if i == d.len() {
                o.align();
                return o.v;
            }
            start = i;
            syms.clear();
        }
    }
    if let Some(m) = pending {
        // Only possible when the match starts at the final byte position.
        syms.push((m.0 as u16, m.1 as u16));
    }
    emit_block(&mut o, &syms, &d[start..], true);
    o.align();
    o.v
}

/// zlib-framed deflate.
pub fn compress(d: &[u8], level: u32) -> Vec<u8> {
    let mut v = vec![0x78, if level <= 1 { 0x01 } else if level <= 5 { 0x5e } else if level == 6 { 0x9c } else { 0xda }];
    v.extend(raw_deflate(d, level));
    v.extend_from_slice(&adler32(d).to_be_bytes());
    v
}

/// gzip-framed deflate with a zero timestamp.
pub fn gzip(d: &[u8], level: u32) -> Vec<u8> {
    let mut v = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    v.extend(raw_deflate(d, level));
    v.extend_from_slice(&crc32(d).to_le_bytes());
    v.extend_from_slice(&(d.len() as u32).to_le_bytes());
    v
}
