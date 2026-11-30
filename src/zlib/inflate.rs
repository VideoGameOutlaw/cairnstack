//! Inflate. Table driven Huffman decoding with strict validation.

use crate::bail;
use crate::error::Result;
use crate::hash::crc::adler32;

const FAST: u32 = 10;

struct Huff {
    /// symbol << 4 | length for codes up to FAST bits; 0 means use the slow path.
    fast: Vec<u16>,
    count: [u16; 16],
    syms: Vec<u16>,
}

impl Huff {
    fn new(lens: &[u8]) -> Result<Huff> {
        let mut count = [0u16; 16];
        for &l in lens {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let mut left: i32 = 1;
        let mut max = 0;
        for (l, &c) in count.iter().enumerate().skip(1) {
            left = (left << 1) - c as i32;
            if left < 0 {
                bail!("inflate: over-subscribed Huffman code");
            }
            if c > 0 {
                max = l;
            }
        }
        // Incomplete codes are only legal for a single one-bit code.
        if left > 0 && max > 1 {
            bail!("inflate: incomplete Huffman code");
        }
        let mut offs = [0u16; 16];
        for l in 1..15 {
            offs[l + 1] = offs[l] + count[l];
        }
        let mut syms = vec![0u16; lens.len()];
        let mut next = offs;
        for (s, &l) in lens.iter().enumerate() {
            if l > 0 {
                syms[next[l as usize] as usize] = s as u16;
                next[l as usize] += 1;
            }
        }
        let mut fast = vec![0u16; 1 << FAST];
        let mut code = 0u32;
        for l in 1..=FAST {
            for i in 0..count[l as usize] as u32 {
                let s = syms[offs[l as usize] as usize + i as usize];
                let rev = (code + i).reverse_bits() >> (32 - l);
                let mut k = rev;
                while k < 1 << FAST {
                    fast[k as usize] = s << 4 | l as u16;
                    k += 1 << l;
                }
            }
            code = (code + count[l as usize] as u32) << 1;
        }
        Ok(Huff { fast, count, syms })
    }
}

/// The fixed codes, built once.
fn fixed() -> Result<&'static (Huff, Huff)> {
    static F: std::sync::OnceLock<(Huff, Huff)> = std::sync::OnceLock::new();
    if let Some(f) = F.get() {
        return Ok(f);
    }
    let mut l = [8u8; 288];
    l[144..256].fill(9);
    l[256..280].fill(7);
    let f = (Huff::new(&l)?, Huff::new(&[5u8; 32])?);
    Ok(F.get_or_init(|| f))
}

struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    acc: u64,
    n: u32,
}

impl Bits<'_> {
    #[inline(always)]
    fn refill(&mut self) {
        while self.n <= 56 && self.pos < self.d.len() {
            self.acc |= (self.d[self.pos] as u64) << self.n;
            self.pos += 1;
            self.n += 8;
        }
    }
    #[inline(always)]
    fn take(&mut self, k: u32) -> Result<u32> {
        if self.n < k {
            self.refill();
            if self.n < k {
                bail!("inflate: unexpected end of stream");
            }
        }
        let v = (self.acc & ((1u64 << k) - 1)) as u32;
        self.acc >>= k;
        self.n -= k;
        Ok(v)
    }
    #[inline(always)]
    fn sym(&mut self, h: &Huff) -> Result<u16> {
        if self.n < 15 {
            self.refill();
        }
        let e = h.fast[(self.acc & ((1 << FAST) - 1)) as usize];
        if e != 0 {
            let l = (e & 15) as u32;
            if l > self.n {
                bail!("inflate: unexpected end of stream");
            }
            self.acc >>= l;
            self.n -= l;
            return Ok(e >> 4);
        }
        let (mut code, mut first, mut idx) = (0i32, 0i32, 0i32);
        for l in 1..16 {
            code |= self.take(1)? as i32;
            let c = h.count[l] as i32;
            if code - c < first {
                return Ok(h.syms[(idx + code - first) as usize]);
            }
            idx += c;
            first = (first + c) << 1;
            code <<= 1;
        }
        bail!("inflate: invalid code")
    }
}

const LBASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
];
const LEXT: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
const DBASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];
const DEXT: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// Inflate, optionally with zlib framing. Returns output and bytes consumed. With
/// `stop`, decoding ends early once that many bytes exist.
fn inflate_inner(d: &[u8], limit: usize, hint: usize, zlib: bool, stop: Option<usize>) -> Result<(Vec<u8>, usize)> {
    let start = if zlib {
        if d.len() < 2 {
            bail!("inflate: truncated zlib header");
        }
        let h = (d[0] as u32) << 8 | d[1] as u32;
        if d[0] & 15 != 8 || d[0] >> 4 > 7 || !h.is_multiple_of(31) || d[1] & 0x20 != 0 {
            bail!("inflate: bad zlib header");
        }
        2
    } else {
        0
    };
    let mut b = Bits { d, pos: start, acc: 0, n: 0 };
    let mut out: Vec<u8> = Vec::with_capacity(hint.min(1 << 26));
    loop {
        let last = b.take(1)?;
        match b.take(2)? {
            0 => {
                let drop = b.n % 8;
                b.take(drop)?;
                let len = b.take(16)?;
                let nlen = b.take(16)?;
                if len != !nlen & 0xffff {
                    bail!("inflate: stored block length mismatch");
                }
                // Return whole bytes still in the accumulator to the input.
                b.pos -= (b.n / 8) as usize;
                b.n = 0;
                b.acc = 0;
                let end = b.pos + len as usize;
                if end > d.len() {
                    bail!("inflate: unexpected end of stream");
                }
                if out.len() + len as usize > limit {
                    bail!("inflate: output exceeds expected size");
                }
                out.extend_from_slice(&d[b.pos..end]);
                b.pos = end;
            }
            1 => {
                let (l, dist) = fixed()?;
                block(&mut b, &mut out, l, dist, limit, stop)?;
            }
            2 => {
                let nl = b.take(5)? as usize + 257;
                let nd = b.take(5)? as usize + 1;
                let nc = b.take(4)? as usize + 4;
                if nl > 286 || nd > 30 {
                    bail!("inflate: too many symbols");
                }
                let mut cl = [0u8; 19];
                for &o in ORDER.iter().take(nc) {
                    cl[o] = b.take(3)? as u8;
                }
                let ch = Huff::new(&cl)?;
                let mut lens = [0u8; 320];
                let mut i = 0;
                while i < nl + nd {
                    let s = b.sym(&ch)?;
                    let (v, rep) = match s {
                        0..=15 => (s as u8, 1),
                        16 => {
                            if i == 0 {
                                bail!("inflate: repeat with no previous length");
                            }
                            (lens[i - 1], 3 + b.take(2)? as usize)
                        }
                        17 => (0, 3 + b.take(3)? as usize),
                        _ => (0, 11 + b.take(7)? as usize),
                    };
                    if i + rep > nl + nd {
                        bail!("inflate: too many code lengths");
                    }
                    lens[i..i + rep].fill(v);
                    i += rep;
                }
                if lens[256] == 0 {
                    bail!("inflate: missing end of block code");
                }
                let lh = Huff::new(&lens[..nl])?;
                let dh = Huff::new(&lens[nl..nl + nd])?;
                block(&mut b, &mut out, &lh, &dh, limit, stop)?;
            }
            _ => bail!("inflate: invalid block type"),
        }
        if stop.is_some_and(|w| out.len() >= w) {
            return Ok((out, 0));
        }
        if last == 1 {
            break;
        }
    }
    b.pos -= (b.n / 8) as usize;
    let mut used = b.pos;
    if zlib {
        if used + 4 > d.len() {
            bail!("inflate: truncated checksum");
        }
        let want = u32::from_be_bytes([d[used], d[used + 1], d[used + 2], d[used + 3]]);
        if want != adler32(&out) {
            bail!("inflate: checksum mismatch");
        }
        used += 4;
    }
    Ok((out, used))
}

fn block(b: &mut Bits, out: &mut Vec<u8>, lh: &Huff, dh: &Huff, limit: usize, stop: Option<usize>) -> Result<()> {
    let stop = stop.unwrap_or(usize::MAX);
    loop {
        if out.len() >= stop {
            return Ok(());
        }
        let s = b.sym(lh)? as usize;
        if s < 256 {
            if out.len() >= limit {
                bail!("inflate: output exceeds expected size");
            }
            out.push(s as u8);
            continue;
        }
        if s == 256 {
            return Ok(());
        }
        if s > 285 {
            bail!("inflate: invalid length symbol");
        }
        let len = LBASE[s - 257] as usize + b.take(LEXT[s - 257] as u32)? as usize;
        let ds = b.sym(dh)? as usize;
        if ds > 29 {
            bail!("inflate: invalid distance symbol");
        }
        let dist = DBASE[ds] as usize + b.take(DEXT[ds] as u32)? as usize;
        if dist > out.len() {
            bail!("inflate: distance too far back");
        }
        if out.len() + len > limit {
            bail!("inflate: output exceeds expected size");
        }
        let from = out.len() - dist;
        if dist >= len {
            out.extend_from_within(from..from + len);
        } else {
            for i in 0..len {
                let c = out[from + i];
                out.push(c);
            }
        }
    }
}

/// Inflate a complete zlib stream; `limit` bounds the output. Returns bytes used.
pub fn inflate_zlib(d: &[u8], limit: usize) -> Result<(Vec<u8>, usize)> {
    inflate_inner(d, limit, limit.min(d.len().saturating_mul(4)), true, None)
}

/// Inflate up to `want` bytes from the start of a zlib stream (for object
/// headers). Data past the prefix is neither decoded nor verified.
pub fn inflate_prefix(d: &[u8], want: usize) -> Result<Vec<u8>> {
    let (mut v, _) = inflate_inner(d, usize::MAX >> 1, want, true, Some(want.max(1)))?;
    v.truncate(want);
    Ok(v)
}

/// Decode a gzip member.
pub fn gunzip(d: &[u8], limit: usize) -> Result<Vec<u8>> {
    if d.len() < 18 || d[..3] != [0x1f, 0x8b, 8] {
        bail!("gzip: bad header");
    }
    let mut p = 10;
    let flags = d[3];
    if flags & 4 != 0 {
        p += 2 + (d[10] as usize | (d[11] as usize) << 8);
    }
    for bit in [8, 16] {
        if flags & bit != 0 {
            let Some(z) = d.get(p..).and_then(|s| s.iter().position(|&c| c == 0)) else { bail!("gzip: bad header") };
            p += z + 1;
        }
    }
    if flags & 2 != 0 {
        p += 2;
    }
    if p + 8 > d.len() {
        bail!("gzip: truncated");
    }
    let (out, used) = inflate_inner(&d[p..], limit, d.len().saturating_mul(3), false, None)?;
    let Some(t) = d.get(p + used..p + used + 8) else { bail!("gzip: truncated") };
    if u32::from_le_bytes([t[0], t[1], t[2], t[3]]) != crate::hash::crc::crc32(&out) {
        bail!("gzip: checksum mismatch");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zlib::compress;

    #[test]
    fn prefix_and_round_trip() {
        let mut x = 12345u32;
        for n in [0usize, 1, 5, 300, 70_000, 200_000] {
            for mode in 0..3 {
                let data: Vec<u8> = (0..n)
                    .map(|i| {
                        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                        match mode {
                            0 => (x >> 24) as u8,
                            1 => (x >> 30) as u8 + b'a',
                            _ => (i / 7 % 50) as u8 + b'0',
                        }
                    })
                    .collect();
                for level in [0, 1, 6, 9] {
                    let c = compress(&data, level);
                    let (r, used) = inflate_zlib(&c, n).unwrap();
                    assert!(r == data && used == c.len());
                    let k = n.min(32);
                    assert_eq!(inflate_prefix(&c, k).unwrap(), &data[..k]);
                    if n > 0 {
                        assert!(inflate_zlib(&c, n - 1).is_err());
                        assert!(inflate_zlib(&c[..c.len() - 1], n).is_err());
                    }
                }
            }
        }
    }

    #[test]
    fn mutated_streams_never_panic() {
        let data: Vec<u8> = (0..4000u32).map(|i| (i * i >> 5) as u8).collect();
        let c = compress(&data, 6);
        let mut x = 7u32;
        for _ in 0..20_000 {
            let mut m = c.clone();
            for _ in 0..3 {
                x = x.wrapping_mul(1664525).wrapping_add(1013904223);
                let i = (x >> 8) as usize % m.len();
                m[i] ^= 1 << (x >> 29);
            }
            let _ = inflate_zlib(&m, 1 << 16);
        }
    }
}
