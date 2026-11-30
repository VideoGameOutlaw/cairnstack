//! Histogram diff: recursively split on the longest run containing the rarest
//! common lines, with git's fallback to Myers when everything is too common.

use super::myers;
use std::collections::HashMap;

const MAX_CHAIN: u32 = 64;

struct Rec {
    /// First occurrence in A (1-based) and how many there are.
    ptr: usize,
    cnt: u32,
}

struct Index {
    recs: Vec<Rec>,
    by_line: HashMap<u32, usize>,
    /// Next occurrence of the same line, 0 at the end; indexed from line1.
    next: Vec<usize>,
    line_rec: Vec<usize>,
    line1: usize,
    cnt: u32,
    common: bool,
}

#[derive(Default, Clone, Copy)]
struct Lcs {
    b1: usize,
    e1: usize,
    b2: usize,
    e2: usize,
}

struct Ctx<'a> {
    a: &'a [u32],
    b: &'a [u32],
    ca: &'a mut [bool],
    cb: &'a mut [bool],
}

pub fn run(a: &[u32], b: &[u32], ca: &mut [bool], cb: &mut [bool]) {
    let (n1, n2) = (a.len(), b.len());
    Ctx { a, b, ca, cb }.go(1, n1, 1, n2);
}

impl Ctx<'_> {
    fn go(&mut self, mut l1: usize, mut n1: usize, mut l2: usize, mut n2: usize) {
        loop {
            if n1 == 0 && n2 == 0 {
                return;
            }
            if n1 == 0 || n2 == 0 {
                self.ca[l1 - 1..l1 - 1 + n1].fill(true);
                self.cb[l2 - 1..l2 - 1 + n2].fill(true);
                return;
            }
            let Some(lcs) = self.find(l1, n1, l2, n2) else {
                let (x, y) = (l1 - 1..l1 - 1 + n1, l2 - 1..l2 - 1 + n2);
                myers::run(&self.a[x.clone()], &self.b[y.clone()], &mut self.ca[x], &mut self.cb[y], false);
                return;
            };
            if lcs.b1 == 0 && lcs.b2 == 0 {
                self.ca[l1 - 1..l1 - 1 + n1].fill(true);
                self.cb[l2 - 1..l2 - 1 + n2].fill(true);
                return;
            }
            self.go(l1, lcs.b1 - l1, l2, lcs.b2 - l2);
            n1 = l1 + n1 - 1 - lcs.e1;
            l1 = lcs.e1 + 1;
            n2 = l2 + n2 - 1 - lcs.e2;
            l2 = lcs.e2 + 1;
        }
    }

    /// None asks for the classic fallback.
    fn find(&self, l1: usize, n1: usize, l2: usize, n2: usize) -> Option<Lcs> {
        let mut ix = Index {
            recs: vec![],
            by_line: HashMap::with_capacity(n1),
            next: vec![0; n1],
            line_rec: vec![0; n1],
            line1: l1,
            cnt: MAX_CHAIN + 1,
            common: false,
        };
        for p in (l1..l1 + n1).rev() {
            let id = self.a[p - 1];
            let k = *ix.by_line.entry(id).or_insert_with(|| {
                ix.recs.push(Rec { ptr: 0, cnt: 0 });
                ix.recs.len() - 1
            });
            let r = &mut ix.recs[k];
            ix.next[p - l1] = r.ptr;
            r.ptr = p;
            r.cnt += 1;
            ix.line_rec[p - l1] = k;
        }
        let mut lcs = Lcs::default();
        let mut b = l2;
        while b < l2 + n2 {
            b = self.try_at(&mut ix, &mut lcs, b, l1, l1 + n1 - 1, l2, l2 + n2 - 1);
        }
        if ix.common && MAX_CHAIN < ix.cnt {
            return None;
        }
        Some(lcs)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_at(&self, ix: &mut Index, lcs: &mut Lcs, b: usize, l1: usize, end1: usize, l2: usize, end2: usize) -> usize {
        let mut b_next = b + 1;
        let Some(&k) = ix.by_line.get(&self.b[b - 1]) else { return b_next };
        let (ptr, cnt) = (ix.recs[k].ptr, ix.recs[k].cnt);
        ix.common = true;
        if cnt > ix.cnt {
            return b_next;
        }
        let same = |i: usize, j: usize| self.a[i - 1] == self.b[j - 1];
        let count = |ix: &Index, i: usize| ix.recs[ix.line_rec[i - ix.line1]].cnt;
        let mut as_ = ptr;
        loop {
            let mut np = ix.next[as_ - ix.line1];
            let (mut s1, mut s2, mut e1, mut e2) = (as_, b, as_, b);
            let mut rc = cnt;
            while l1 < s1 && l2 < s2 && same(s1 - 1, s2 - 1) {
                s1 -= 1;
                s2 -= 1;
                if rc > 1 {
                    rc = rc.min(count(ix, s1));
                }
            }
            while e1 < end1 && e2 < end2 && same(e1 + 1, e2 + 1) {
                e1 += 1;
                e2 += 1;
                if rc > 1 {
                    rc = rc.min(count(ix, e1));
                }
            }
            b_next = b_next.max(e2 + 1);
            if lcs.e1 - lcs.b1 < e1 - s1 || rc < ix.cnt {
                *lcs = Lcs { b1: s1, e1, b2: s2, e2 };
                ix.cnt = rc;
            }
            while np != 0 && np <= e1 {
                np = ix.next[np - ix.line1];
            }
            if np == 0 {
                return b_next;
            }
            as_ = np;
        }
    }
}
