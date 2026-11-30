//! A small backtracking regular expression engine for grep, log --grep and
//! word-diff: POSIX basic and extended syntax over bytes.

use crate::bail;
use crate::error::Result;

#[derive(Debug, Clone)]
enum Node {
    Byte(u8),
    Any,
    Set(Box<[bool; 256]>),
    Start,
    End,
    WordB,
    NotWordB,
    WordStart,
    WordEnd,
    Group(Vec<Vec<Rep>>, Option<usize>),
    Back(usize),
}

#[derive(Debug, Clone)]
struct Rep {
    node: Node,
    min: u32,
    max: u32,
}

pub struct Regex {
    alts: Vec<Vec<Rep>>,
    icase: bool,
    groups: usize,
    /// Set when the whole pattern is a case-sensitive literal.
    plain: Option<Vec<u8>>,
}

struct Parser<'a> {
    p: &'a [u8],
    i: usize,
    ext: bool,
    groups: usize,
}

/// Bounds work and recursion of one search; pathological patterns give up.
const STEP_LIMIT: usize = 500_000;

fn is_word(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

impl Parser<'_> {
    fn special(&self, c: u8) -> bool {
        // The operator `c` at the cursor, spelled bare in extended and escaped in basic syntax.
        if self.ext {
            self.p.get(self.i) == Some(&c)
        } else {
            self.p.get(self.i) == Some(&b'\\') && self.p.get(self.i + 1) == Some(&c)
        }
    }
    fn eat(&mut self, c: u8) -> bool {
        if self.special(c) {
            self.i += if self.ext { 1 } else { 2 };
            return true;
        }
        false
    }
    fn alts(&mut self, depth: usize) -> Result<Vec<Vec<Rep>>> {
        let mut v = vec![self.seq(depth)?];
        while self.eat(b'|') {
            v.push(self.seq(depth)?);
        }
        Ok(v)
    }
    fn seq(&mut self, depth: usize) -> Result<Vec<Rep>> {
        let mut out: Vec<Rep> = Vec::new();
        if depth > 100 {
            bail!("regex nested too deeply");
        }
        while self.i < self.p.len() {
            if self.special(b'|') || (depth > 0 && self.special(b')')) {
                break;
            }
            let start = out.is_empty();
            let node = self.atom(start, depth)?;
            let (mut min, mut max) = (1, 1);
            loop {
                let c = self.p.get(self.i).copied();
                let plain_start = !self.ext && start && matches!(node, Node::Start);
                if c == Some(b'*') && !plain_start {
                    self.i += 1;
                    (min, max) = (0, u32::MAX);
                } else if self.eat(b'+') {
                    (min, max) = (min.min(1), u32::MAX);
                } else if self.eat(b'?') {
                    min = 0;
                } else if self.special(b'{') {
                    let save = self.i;
                    self.eat(b'{');
                    match self.bounds() {
                        Some((a, b)) => (min, max) = (a, b),
                        None if self.ext => {
                            self.i = save;
                            break;
                        }
                        None => bail!("invalid repetition in regex"),
                    }
                } else {
                    break;
                }
            }
            out.push(Rep { node, min, max });
        }
        Ok(out)
    }
    fn num(&mut self) -> Option<u32> {
        let s = self.i;
        while self.p.get(self.i).is_some_and(u8::is_ascii_digit) {
            self.i += 1;
        }
        std::str::from_utf8(&self.p[s..self.i]).ok()?.parse().ok().filter(|&n: &u32| n <= 1000)
    }
    fn bounds(&mut self) -> Option<(u32, u32)> {
        let a = self.num()?;
        let mut b = a;
        if self.p.get(self.i) == Some(&b',') {
            self.i += 1;
            b = if self.special(b'}') { u32::MAX } else { self.num()? };
        }
        (self.eat(b'}') && a <= b).then_some((a, b))
    }
    fn atom(&mut self, start: bool, depth: usize) -> Result<Node> {
        if self.eat(b'(') {
            self.groups += 1;
            let g = self.groups;
            let a = self.alts(depth + 1)?;
            if !self.eat(b')') {
                bail!("unmatched ( in regex");
            }
            return Ok(Node::Group(a, Some(g)));
        }
        let c = self.p[self.i];
        self.i += 1;
        Ok(match c {
            b'.' => Node::Any,
            b'^' if self.ext || start => Node::Start,
            b'$' if self.ext || self.i >= self.p.len() || self.special(b')') || self.special(b'|') => Node::End,
            b'[' => self.set()?,
            b'\\' => {
                let Some(&e) = self.p.get(self.i) else { bail!("trailing backslash in regex") };
                self.i += 1;
                match e {
                    b'b' => Node::WordB,
                    b'B' => Node::NotWordB,
                    b'<' => Node::WordStart,
                    b'>' => Node::WordEnd,
                    b'w' | b'W' | b's' | b'S' | b'd' | b'D' => {
                        let mut s = [false; 256];
                        for (i, x) in s.iter_mut().enumerate() {
                            let b = i as u8;
                            let m = match e.to_ascii_lowercase() {
                                b'w' => is_word(b),
                                b's' => matches!(b, b' ' | 9..=13),
                                _ => b.is_ascii_digit(),
                            };
                            *x = m != e.is_ascii_uppercase();
                        }
                        Node::Set(Box::new(s))
                    }
                    b'1'..=b'9' => Node::Back((e - b'0') as usize),
                    b'n' => Node::Byte(b'\n'),
                    b't' => Node::Byte(b'\t'),
                    e => Node::Byte(e),
                }
            }
            c => Node::Byte(c),
        })
    }
    fn set(&mut self) -> Result<Node> {
        let mut s = [false; 256];
        let neg = self.p.get(self.i) == Some(&b'^');
        if neg {
            self.i += 1;
        }
        let first = self.i;
        loop {
            let Some(&c) = self.p.get(self.i) else { bail!("unmatched [ in regex") };
            if c == b']' && self.i > first {
                self.i += 1;
                break;
            }
            if c == b'[' && self.p.get(self.i + 1) == Some(&b':') {
                let st = self.i + 2;
                let Some(e) = self.p[st..].windows(2).position(|w| w == b":]") else { bail!("bad class in regex") };
                for b in 0..=255u8 {
                    let m = match &self.p[st..st + e] {
                        b"alpha" => b.is_ascii_alphabetic(),
                        b"digit" => b.is_ascii_digit(),
                        b"alnum" => b.is_ascii_alphanumeric(),
                        b"space" => matches!(b, b' ' | 9..=13),
                        b"upper" => b.is_ascii_uppercase(),
                        b"lower" => b.is_ascii_lowercase(),
                        b"punct" => b.is_ascii_punctuation(),
                        b"xdigit" => b.is_ascii_hexdigit(),
                        b"blank" => b == b' ' || b == b'\t',
                        b"print" => b.is_ascii_graphic() || b == b' ',
                        b"graph" => b.is_ascii_graphic(),
                        b"cntrl" => b.is_ascii_control(),
                        _ => bail!("unknown character class in regex"),
                    };
                    s[b as usize] |= m;
                }
                self.i = st + e + 2;
                continue;
            }
            self.i += 1;
            if self.p.get(self.i) == Some(&b'-') && self.p.get(self.i + 1).is_some_and(|&x| x != b']') {
                let hi = self.p[self.i + 1];
                self.i += 2;
                if hi < c {
                    bail!("invalid range in regex");
                }
                s[c as usize..=hi as usize].fill(true);
            } else {
                s[c as usize] = true;
            }
        }
        if neg {
            for x in s.iter_mut() {
                *x = !*x;
            }
            s[b'\n' as usize] = false;
        }
        Ok(Node::Set(Box::new(s)))
    }
}

struct Matcher<'a> {
    t: &'a [u8],
    icase: bool,
    caps: Vec<Option<(usize, usize)>>,
    steps: usize,
    limit: usize,
}

type Cont<'c> = &'c mut dyn FnMut(&mut Matcher, usize) -> bool;

impl Matcher<'_> {
    fn one(&self, n: &Node, i: usize) -> Option<usize> {
        let c = self.t.get(i).copied();
        let before = i > 0 && is_word(self.t[i - 1]);
        let after = c.is_some_and(is_word);
        let ok = match n {
            Node::Byte(b) => return (c? == *b || (self.icase && c?.eq_ignore_ascii_case(b))).then_some(i + 1),
            Node::Any => return (c? != b'\n').then_some(i + 1),
            Node::Set(s) => {
                let c = c?;
                let hit = s[c as usize]
                    || (self.icase
                        && (s[c.to_ascii_lowercase() as usize] || s[c.to_ascii_uppercase() as usize]));
                return hit.then_some(i + 1);
            }
            Node::Start => i == 0 || self.t[i - 1] == b'\n',
            Node::End => i == self.t.len() || c == Some(b'\n'),
            Node::WordB => before != after,
            Node::NotWordB => before == after,
            Node::WordStart => !before && after,
            Node::WordEnd => before && !after,
            Node::Back(g) => {
                let (a, b) = (*self.caps.get(*g)?)?;
                let s = &self.t[a..b];
                return self.t[i..].starts_with(s).then_some(i + b - a);
            }
            Node::Group(..) => false,
        };
        ok.then_some(i)
    }
    fn seq(&mut self, s: &[Rep], i: usize, k: Cont) -> bool {
        self.steps += 1;
        if self.steps > self.limit {
            return false;
        }
        match s.split_first() {
            None => k(self, i),
            Some((r, rest)) => self.rep(r, 0, i, rest, k),
        }
    }
    fn rep(&mut self, r: &Rep, n: u32, i: usize, rest: &[Rep], k: Cont) -> bool {
        self.steps += 1;
        if self.steps > self.limit {
            return false;
        }
        if let Node::Group(alts, g) = &r.node {
            if n < r.max {
                for a in alts {
                    let save = self.caps.clone();
                    let hit = self.seq(a, i, &mut |m, j| {
                        if j == i && n >= r.min {
                            return false;
                        }
                        if let Some(g) = g {
                            m.caps[*g] = Some((i, j));
                        }
                        m.rep(r, n + 1, j, rest, k)
                    });
                    if hit {
                        return true;
                    }
                    self.caps = save;
                }
            }
            return n >= r.min && self.seq(rest, i, k);
        }
        // Single-byte nodes: count greedily, then back off without recursion.
        let mut ends = vec![i];
        let mut at = i;
        let mut count = 0;
        while count < r.max {
            match self.one(&r.node, at) {
                Some(j) => {
                    count += 1;
                    ends.push(j);
                    if j == at {
                        // Zero-width: repeating changes nothing.
                        count = count.max(r.min);
                        break;
                    }
                    at = j;
                }
                None => break,
            }
        }
        let min = r.min as usize;
        if (count as usize) < min {
            return false;
        }
        let lo = min.min(ends.len() - 1);
        for e in (lo..ends.len()).rev() {
            if self.seq(rest, ends[e], k) {
                return true;
            }
        }
        false
    }
}

fn plain(alts: &[Vec<Rep>], icase: bool) -> Option<Vec<u8>> {
    let [seq] = alts else { return None };
    if icase || seq.is_empty() {
        return None;
    }
    seq.iter()
        .map(|r| match (&r.node, r.min, r.max) {
            (Node::Byte(b), 1, 1) => Some(*b),
            _ => None,
        })
        .collect()
}

impl Regex {
    pub fn new(pat: &str, extended: bool) -> Result<Regex> {
        Regex::with(pat.as_bytes(), extended, false)
    }
    pub fn with(pat: &[u8], extended: bool, icase: bool) -> Result<Regex> {
        let mut p = Parser { p: pat, i: 0, ext: extended, groups: 0 };
        let alts = p.alts(0)?;
        if p.i < pat.len() {
            bail!("unmatched ) in regex");
        }
        let plain = plain(&alts, icase);
        Ok(Regex { alts, icase, groups: p.groups, plain })
    }
    /// A regex that matches a literal string.
    pub fn literal(s: &[u8], icase: bool) -> Regex {
        let alts = vec![s.iter().map(|&b| Rep { node: Node::Byte(b), min: 1, max: 1 }).collect()];
        let plain = plain(&alts, icase);
        Regex { alts, icase, groups: 0, plain }
    }
    /// Leftmost match at or after `from`; the longest among the alternatives tried.
    pub fn find_at(&self, t: &[u8], from: usize) -> Option<(usize, usize)> {
        if let Some(p) = &self.plain {
            let rest = t.get(from..)?;
            let mut i = 0;
            while i + p.len() <= rest.len() {
                i += rest[i..].iter().position(|&c| c == p[0])?;
                if rest[i..].starts_with(p) {
                    return Some((from + i, from + i + p.len()));
                }
                i += 1;
            }
            return None;
        }
        let mut m = Matcher { t, icase: self.icase, caps: vec![None; self.groups + 1], steps: 0, limit: STEP_LIMIT + 16 * (t.len() - from.min(t.len())) };
        for s in from..=t.len() {
            let mut best: Option<usize> = None;
            m.caps.fill(None);
            if m.steps > m.limit {
                return None;
            }
            for a in &self.alts {
                m.seq(a, s, &mut |_, j| {
                    best = Some(best.map_or(j, |b| b.max(j)));
                    true
                });
            }
            if let Some(e) = best {
                return Some((s, e));
            }
        }
        None
    }
    pub fn is_match(&self, t: &[u8]) -> bool {
        self.find_at(t, 0).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_like_grep() {
        let t = |p: &str, ext: bool, s: &str, want: Option<(usize, usize)>| {
            assert_eq!(Regex::new(p, ext).unwrap().find_at(s.as_bytes(), 0), want, "{p} on {s}");
        };
        t("a.c", true, "xabc", Some((1, 4)));
        t("(ab)+c", true, "ababc", Some((0, 5)));
        t("a|bcd", true, "xbcd", Some((1, 4)));
        t("a\\|b", false, "b", Some((0, 1)));
        t("a+", false, "aa+", Some((1, 3)));
        t("^[[:digit:]]{2,3}$", true, "1234", None);
        t("^[[:digit:]]{2,3}$", true, "123", Some((0, 3)));
        t("\\bfoo\\b", true, "a foo b", Some((2, 5)));
        t("(a*)*b", true, "aaaaaaaaaaaaaaaaaaaaaaaac", None);
        t("\\(.\\)\\1", false, "abccd", Some((2, 4)));
        assert!(Regex::new("(", true).is_err() && Regex::new("[a", true).is_err());
    }
}
