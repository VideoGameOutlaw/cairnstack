//! Patience diff: align lines unique to both sides, recurse between them.

use super::myers;
use std::collections::HashMap;

pub fn run(a: &[u32], b: &[u32], ca: &mut [bool], cb: &mut [bool]) {
    go(a, b, ca, cb);
}

fn go(a: &[u32], b: &[u32], ca: &mut [bool], cb: &mut [bool]) {
    if a.is_empty() || b.is_empty() {
        ca.fill(true);
        cb.fill(true);
        return;
    }
    // Occurrence counts; position in B for lines seen there.
    let mut m: HashMap<u32, (u32, u32, usize)> = HashMap::new();
    for &x in a {
        m.entry(x).or_default().0 += 1;
    }
    let mut any = false;
    for (j, &x) in b.iter().enumerate() {
        if let Some(e) = m.get_mut(&x) {
            any = true;
            e.1 += 1;
            e.2 = j;
        }
    }
    if !any {
        ca.fill(true);
        cb.fill(true);
        return;
    }
    let uniq: Vec<(usize, usize)> = a
        .iter()
        .enumerate()
        .filter_map(|(i, x)| m.get(x).filter(|e| e.0 == 1 && e.1 == 1).map(|e| (i, e.2)))
        .collect();
    if uniq.is_empty() {
        myers::run(a, b, ca, cb, false);
        return;
    }
    // Longest increasing subsequence over B positions.
    let mut tails: Vec<usize> = Vec::new();
    let mut prev = vec![usize::MAX; uniq.len()];
    for (k, &(_, j)) in uniq.iter().enumerate() {
        let p = tails.partition_point(|&t| uniq[t].1 < j);
        if p > 0 {
            prev[k] = tails[p - 1];
        }
        if p == tails.len() {
            tails.push(k);
        } else {
            tails[p] = k;
        }
    }
    let mut seq = Vec::new();
    let mut k = tails.last().copied().unwrap_or(usize::MAX);
    while k != usize::MAX {
        seq.push(uniq[k]);
        k = prev[k];
    }
    seq.reverse();
    let (mut i, mut j) = (0, 0);
    let mut n = 0;
    loop {
        let (mut ni, mut nj) = seq.get(n).copied().unwrap_or((a.len(), b.len()));
        if n < seq.len() {
            while ni > i && nj > j && a[ni - 1] == b[nj - 1] {
                ni -= 1;
                nj -= 1;
            }
        }
        while i < ni && j < nj && a[i] == b[j] {
            i += 1;
            j += 1;
        }
        if ni > i || nj > j {
            go(&a[i..ni], &b[j..nj], &mut ca[i..ni], &mut cb[j..nj]);
        }
        if n >= seq.len() {
            return;
        }
        while n + 1 < seq.len() && seq[n + 1] == (seq[n].0 + 1, seq[n].1 + 1) {
            n += 1;
        }
        (i, j) = (seq[n].0 + 1, seq[n].1 + 1);
        n += 1;
    }
}
