//! Sliding change groups to readable positions, with git's indent heuristic.

struct Group {
    start: usize,
    end: usize,
}

struct File<'a> {
    ids: &'a [u32],
    ch: &'a mut [bool],
}

impl File<'_> {
    fn changed(&self, i: usize) -> bool {
        i < self.ch.len() && self.ch[i]
    }
    fn first(&self) -> Group {
        let mut g = Group { start: 0, end: 0 };
        while self.changed(g.end) {
            g.end += 1;
        }
        g
    }
    fn next(&self, g: &mut Group) -> bool {
        if g.end == self.ch.len() {
            return false;
        }
        g.start = g.end + 1;
        g.end = g.start;
        while self.changed(g.end) {
            g.end += 1;
        }
        true
    }
    fn prev(&self, g: &mut Group) -> bool {
        if g.start == 0 {
            return false;
        }
        g.end = g.start - 1;
        g.start = g.end;
        while g.start > 0 && self.ch[g.start - 1] {
            g.start -= 1;
        }
        true
    }
    fn down(&mut self, g: &mut Group) -> bool {
        if g.end < self.ids.len() && self.ids[g.start] == self.ids[g.end] {
            self.ch[g.start] = false;
            self.ch[g.end] = true;
            g.start += 1;
            g.end += 1;
            while self.changed(g.end) {
                g.end += 1;
            }
            return true;
        }
        false
    }
    fn up(&mut self, g: &mut Group) -> bool {
        if g.start > 0 && self.ids[g.start - 1] == self.ids[g.end - 1] {
            g.start -= 1;
            g.end -= 1;
            self.ch[g.start] = true;
            self.ch[g.end] = false;
            while g.start > 0 && self.ch[g.start - 1] {
                g.start -= 1;
            }
            return true;
        }
        false
    }
}

/// Slide groups of `ch` against the other file's flags.
pub fn compact(ids: &[u32], lines: &[&[u8]], ch: &mut [bool], other: &mut [bool], indent: bool) {
    let mut f = File { ids, ch };
    let o = File { ids: &[], ch: other };
    let mut g = f.first();
    let mut go = o.first();
    loop {
        if g.end != g.start {
            let mut size;
            let mut earliest;
            let mut matching;
            loop {
                size = g.end - g.start;
                matching = None;
                while f.up(&mut g) {
                    o.prev(&mut go);
                }
                earliest = g.end;
                if go.end > go.start {
                    matching = Some(g.end);
                }
                while f.down(&mut g) {
                    o.next(&mut go);
                    if go.end > go.start {
                        matching = Some(g.end);
                    }
                }
                if size == g.end - g.start {
                    break;
                }
            }
            if g.end == earliest {
                // No freedom to slide.
            } else if matching.is_some() {
                // Align with the last group of the other file it can meet.
                while go.end == go.start {
                    f.up(&mut g);
                    o.prev(&mut go);
                }
            } else if indent {
                let best = best_shift(lines, earliest, g.end, size);
                while g.end > best {
                    f.up(&mut g);
                    o.prev(&mut go);
                }
            }
        }
        if !f.next(&mut g) {
            return;
        }
        o.next(&mut go);
    }
}

fn get_indent(l: &[u8]) -> i64 {
    let mut n = 0;
    for &c in l {
        match c {
            b' ' => n += 1,
            b'\t' => n += 8 - n % 8,
            10..=13 => {}
            _ => return n,
        }
        if n >= 200 {
            return 200;
        }
    }
    -1
}

/// (effective indent, penalty) contribution of splitting before line `at`.
fn score(lines: &[&[u8]], at: usize) -> (i64, i64) {
    let eof = at >= lines.len();
    let indent = if eof { -1 } else { get_indent(lines[at]) };
    let scan = |it: &mut dyn Iterator<Item = usize>| {
        let (mut blank, mut ind) = (0, -1);
        for i in it {
            ind = get_indent(lines[i]);
            if ind != -1 {
                break;
            }
            blank += 1;
            if blank == 20 {
                ind = 0;
                break;
            }
        }
        (blank, ind)
    };
    let (pre_blank, pre_indent) = scan(&mut (0..at.min(lines.len())).rev());
    let (post, post_indent) = scan(&mut (at + 1..lines.len()));
    let mut pen = 0;
    if pre_indent == -1 && pre_blank == 0 {
        pen += 1;
    }
    if eof {
        pen += 21;
    }
    let post_blank = if indent == -1 { 1 + post } else { 0 };
    let total = pre_blank + post_blank;
    pen += -30 * total + 6 * post_blank;
    let ind = if indent != -1 { indent } else { post_indent };
    let blanks = total != 0;
    if ind != -1 && pre_indent != -1 {
        if ind > pre_indent {
            pen += if blanks { 10 } else { -4 };
        } else if ind < pre_indent {
            pen += match (post_indent != -1 && post_indent > ind, blanks) {
                (true, true) => 17,
                (true, false) => 24,
                (false, true) => 17,
                (false, false) => 23,
            };
        }
    }
    (ind, pen)
}

fn best_shift(lines: &[&[u8]], earliest: usize, end: usize, size: usize) -> usize {
    let mut shift = earliest.max(end.saturating_sub(size + 1)).max(end.saturating_sub(100));
    let mut best: Option<((i64, i64), usize)> = None;
    while shift <= end {
        let (a, b) = (score(lines, shift), score(lines, shift - size));
        let s = (a.0 + b.0, a.1 + b.1);
        let better = match best {
            None => true,
            Some((t, _)) => 60 * ((s.0 > t.0) as i64 - (s.0 < t.0) as i64) + (s.1 - t.1) <= 0,
        };
        if better {
            best = Some((s, shift));
        }
        shift += 1;
    }
    best.map_or(end, |b| b.1)
}
