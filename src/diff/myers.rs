//! Myers' O(ND) diff with divide and conquer, following xdiff's heuristics so
//! that results match git line for line.

const SNAKE: i64 = 20;
const HEUR_MIN: i64 = 256;
const K_HEUR: i64 = 4;
const MAX_COST_MIN: i64 = 256;
const LINE_MAX: i64 = i64::MAX >> 2;

/// xdiff's cheap square root estimate.
fn bogosqrt(mut n: usize) -> usize {
    let mut i = 1;
    while n > 0 {
        i <<= 1;
        n >>= 2;
    }
    i
}

/// Mark changed lines of both sides.
pub fn run(a: &[u32], b: &[u32], ca: &mut [bool], cb: &mut [bool], minimal: bool) {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let room = a.len().min(b.len()) - pre;
    let suf = a.iter().rev().zip(b.iter().rev()).take(room).take_while(|(x, y)| x == y).count();
    let (da, db) = (a.len() - suf, b.len() - suf);
    let max = a.iter().chain(b).max().map_or(0, |m| *m as usize + 1);
    let count = |s: &[u32]| {
        let mut v = vec![0usize; max];
        for &x in s {
            v[x as usize] += 1;
        }
        v
    };
    let (na, nb) = (count(a), count(b));
    let ka = cleanup(a, pre, da, &nb, ca, minimal);
    let kb = cleanup(b, pre, db, &na, cb, minimal);
    let ha: Vec<u32> = ka.iter().map(|&i| a[i]).collect();
    let hb: Vec<u32> = kb.iter().map(|&i| b[i]).collect();
    let nd = ha.len() + hb.len() + 3;
    let mut e = Env {
        ha: &ha,
        hb: &hb,
        ka: &ka,
        kb: &kb,
        ca,
        cb,
        f: vec![0; nd + 2],
        b: vec![0; nd + 2],
        off: hb.len() as i64 + 1,
        mxcost: (bogosqrt(nd) as i64).max(MAX_COST_MIN),
    };
    e.compare(0, ha.len() as i64, 0, hb.len() as i64, minimal);
}

/// Discard lines that cannot match well; returns the indices kept.
fn cleanup(s: &[u32], start: usize, end: usize, other: &[usize], ch: &mut [bool], minimal: bool) -> Vec<usize> {
    let lim = bogosqrt(s.len()).min(1024);
    let dis: Vec<u8> = s[start..end]
        .iter()
        .map(|&x| match other[x as usize] {
            0 => 0,
            n if n >= lim && !minimal => 2,
            _ => 1,
        })
        .collect();
    let mut keep = Vec::new();
    for i in 0..dis.len() {
        if dis[i] == 1 || (dis[i] == 2 && !discard(&dis, i)) {
            keep.push(start + i);
        } else {
            ch[start + i] = true;
        }
    }
    keep
}

fn discard(dis: &[u8], i: usize) -> bool {
    let scan = |it: &mut dyn Iterator<Item = usize>| {
        let (mut d0, mut p0) = (0, 1);
        for k in it.take(100) {
            match dis[k] {
                0 => d0 += 1,
                2 => p0 += 1,
                _ => break,
            }
        }
        (d0, p0)
    };
    let (a0, a1) = scan(&mut (0..i).rev());
    if a0 == 0 {
        return false;
    }
    let (b0, b1) = scan(&mut (i + 1..dis.len()));
    if b0 == 0 {
        return false;
    }
    (a1 + b1) * 4 < (a1 + b1) + (a0 + b0)
}

struct Env<'a> {
    ha: &'a [u32],
    hb: &'a [u32],
    ka: &'a [usize],
    kb: &'a [usize],
    ca: &'a mut [bool],
    cb: &'a mut [bool],
    f: Vec<i64>,
    b: Vec<i64>,
    off: i64,
    mxcost: i64,
}

struct Split {
    i1: i64,
    i2: i64,
    lo: bool,
    hi: bool,
}

impl Env<'_> {
    fn eq(&self, i: i64, j: i64) -> bool {
        self.ha[i as usize] == self.hb[j as usize]
    }

    fn compare(&mut self, mut o1: i64, mut l1: i64, mut o2: i64, mut l2: i64, min: bool) {
        while o1 < l1 && o2 < l2 && self.eq(o1, o2) {
            o1 += 1;
            o2 += 1;
        }
        while o1 < l1 && o2 < l2 && self.eq(l1 - 1, l2 - 1) {
            l1 -= 1;
            l2 -= 1;
        }
        if o1 == l1 {
            for j in o2..l2 {
                self.cb[self.kb[j as usize]] = true;
            }
        } else if o2 == l2 {
            for i in o1..l1 {
                self.ca[self.ka[i as usize]] = true;
            }
        } else {
            let s = self.split(o1, l1, o2, l2, min);
            self.compare(o1, s.i1, o2, s.i2, s.lo);
            self.compare(s.i1, l1, s.i2, l2, s.hi);
        }
    }

    fn split(&mut self, o1: i64, l1: i64, o2: i64, l2: i64, min: bool) -> Split {
        let off = self.off;
        let (dmin, dmax) = (o1 - l2, l1 - o2);
        let (fmid, bmid) = (o1 - o2, l1 - l2);
        let odd = (fmid - bmid) & 1 != 0;
        let (mut fmin, mut fmax, mut bmin, mut bmax) = (fmid, fmid, bmid, bmid);
        macro_rules! f {
            ($d:expr) => {
                self.f[($d + off) as usize]
            };
        }
        macro_rules! b {
            ($d:expr) => {
                self.b[($d + off) as usize]
            };
        }
        f!(fmid) = o1;
        b!(bmid) = l1;
        let mut ec = 0;
        loop {
            ec += 1;
            let mut snake = false;
            if fmin > dmin {
                fmin -= 1;
                f!(fmin - 1) = -1;
            } else {
                fmin += 1;
            }
            if fmax < dmax {
                fmax += 1;
                f!(fmax + 1) = -1;
            } else {
                fmax -= 1;
            }
            let mut d = fmax;
            while d >= fmin {
                let mut i1 = if f!(d - 1) >= f!(d + 1) { f!(d - 1) + 1 } else { f!(d + 1) };
                let prev = i1;
                let mut i2 = i1 - d;
                while i1 < l1 && i2 < l2 && self.eq(i1, i2) {
                    i1 += 1;
                    i2 += 1;
                }
                snake |= i1 - prev > SNAKE;
                f!(d) = i1;
                if odd && bmin <= d && d <= bmax && b!(d) <= i1 {
                    return Split { i1, i2, lo: true, hi: true };
                }
                d -= 2;
            }
            if bmin > dmin {
                bmin -= 1;
                b!(bmin - 1) = LINE_MAX;
            } else {
                bmin += 1;
            }
            if bmax < dmax {
                bmax += 1;
                b!(bmax + 1) = LINE_MAX;
            } else {
                bmax -= 1;
            }
            let mut d = bmax;
            while d >= bmin {
                let mut i1 = if b!(d - 1) < b!(d + 1) { b!(d - 1) } else { b!(d + 1) - 1 };
                let prev = i1;
                let mut i2 = i1 - d;
                while i1 > o1 && i2 > o2 && self.eq(i1 - 1, i2 - 1) {
                    i1 -= 1;
                    i2 -= 1;
                }
                snake |= prev - i1 > SNAKE;
                b!(d) = i1;
                if !odd && fmin <= d && d <= fmax && i1 <= f!(d) {
                    return Split { i1, i2, lo: true, hi: true };
                }
                d -= 2;
            }
            if min {
                continue;
            }
            if snake && ec > HEUR_MIN {
                if let Some(s) = self.heuristic(ec, (o1, l1, o2, l2), (fmin, fmax, fmid), (bmin, bmax, bmid)) {
                    return s;
                }
            }
            if ec >= self.mxcost {
                let (mut fb, mut fb1) = (-1, -1);
                let mut d = fmax;
                while d >= fmin {
                    let mut i1 = f!(d).min(l1);
                    let mut i2 = i1 - d;
                    if l2 < i2 {
                        i1 = l2 + d;
                        i2 = l2;
                    }
                    if fb < i1 + i2 {
                        fb = i1 + i2;
                        fb1 = i1;
                    }
                    d -= 2;
                }
                let (mut bb, mut bb1) = (LINE_MAX, LINE_MAX);
                let mut d = bmax;
                while d >= bmin {
                    let mut i1 = b!(d).max(o1);
                    let mut i2 = i1 - d;
                    if i2 < o2 {
                        i1 = o2 + d;
                        i2 = o2;
                    }
                    if i1 + i2 < bb {
                        bb = i1 + i2;
                        bb1 = i1;
                    }
                    d -= 2;
                }
                return if (l1 + l2) - bb < fb - (o1 + o2) {
                    Split { i1: fb1, i2: fb - fb1, lo: true, hi: false }
                } else {
                    Split { i1: bb1, i2: bb - bb1, lo: false, hi: true }
                };
            }
        }
    }

    fn heuristic(
        &self,
        ec: i64,
        (o1, l1, o2, l2): (i64, i64, i64, i64),
        (fmin, fmax, fmid): (i64, i64, i64),
        (bmin, bmax, bmid): (i64, i64, i64),
    ) -> Option<Split> {
        let mut best = 0;
        let mut res = None;
        let mut d = fmax;
        while d >= fmin {
            let i1 = self.f[(d + self.off) as usize];
            let i2 = i1 - d;
            let v = (i1 - o1) + (i2 - o2) - (d - fmid).abs();
            if v > K_HEUR * ec && v > best && o1 + SNAKE <= i1 && i1 < l1 && o2 + SNAKE <= i2 && i2 < l2 {
                let run = (1..=SNAKE).take_while(|&k| self.eq(i1 - k, i2 - k)).count() as i64;
                if run == SNAKE {
                    best = v;
                    res = Some(Split { i1, i2, lo: true, hi: false });
                }
            }
            d -= 2;
        }
        if res.is_some() {
            return res;
        }
        let mut d = bmax;
        while d >= bmin {
            let i1 = self.b[(d + self.off) as usize];
            let i2 = i1 - d;
            let v = (l1 - i1) + (l2 - i2) - (d - bmid).abs();
            if v > K_HEUR * ec && v > best && o1 < i1 && i1 <= l1 - SNAKE && o2 < i2 && i2 <= l2 - SNAKE {
                let run = (0..SNAKE).take_while(|&k| self.eq(i1 + k, i2 + k)).count() as i64;
                if run == SNAKE {
                    best = v;
                    res = Some(Split { i1, i2, lo: false, hi: true });
                }
            }
            d -= 2;
        }
        res
    }
}
