//! Glob matching with git's wildmatch semantics.

pub const PATHNAME: u32 = 1;
pub const CASEFOLD: u32 = 2;

#[derive(PartialEq, Clone, Copy)]
enum R {
    Match,
    No,
    Abort,
    AbortStarStar,
}

pub fn wildmatch(pat: &[u8], text: &[u8], flags: u32) -> bool {
    dowild(pat, 0, text, 0, flags) == R::Match
}

/// Whether a pattern contains glob specials.
pub fn has_glob(p: &[u8]) -> bool {
    p.iter().any(|c| matches!(c, b'*' | b'?' | b'[' | b'\\'))
}

fn class(name: &[u8], c: u8, fold: bool) -> Option<bool> {
    Some(match name {
        b"alnum" => c.is_ascii_alphanumeric(),
        b"alpha" => c.is_ascii_alphabetic(),
        b"blank" => c == b' ' || c == b'\t',
        b"cntrl" => c.is_ascii_control(),
        b"digit" => c.is_ascii_digit(),
        b"graph" => c.is_ascii_graphic(),
        b"lower" => c.is_ascii_lowercase(),
        b"print" => c.is_ascii_graphic() || c == b' ',
        b"punct" => c.is_ascii_punctuation(),
        b"space" => matches!(c, b' ' | 9..=13),
        b"upper" => c.is_ascii_uppercase() || (fold && c.is_ascii_lowercase()),
        b"xdigit" => c.is_ascii_hexdigit(),
        _ => return None,
    })
}

fn dowild(p: &[u8], mut pi: usize, t: &[u8], mut ti: usize, flags: u32) -> R {
    let fold = |c: u8| if flags & CASEFOLD != 0 { c.to_ascii_lowercase() } else { c };
    while pi < p.len() {
        let pc = fold(p[pi]);
        if ti >= t.len() && pc != b'*' {
            return R::Abort;
        }
        let tc = t.get(ti).map_or(0, |&c| fold(c));
        match pc {
            b'\\' => {
                pi += 1;
                let Some(&lit) = p.get(pi) else { return R::No };
                if fold(lit) != tc {
                    return R::No;
                }
            }
            b'?' => {
                if flags & PATHNAME != 0 && tc == b'/' {
                    return R::No;
                }
            }
            b'*' => {
                let mut match_slash;
                let star = pi;
                pi += 1;
                if p.get(pi) == Some(&b'*') {
                    while p.get(pi) == Some(&b'*') {
                        pi += 1;
                    }
                    if flags & PATHNAME == 0 {
                        match_slash = true;
                    } else if (star == 0 || p[star - 1] == b'/')
                        && (pi >= p.len()
                            || p[pi] == b'/'
                            || (p[pi] == b'\\' && p.get(pi + 1) == Some(&b'/')))
                    {
                        // "**/" may match zero directories.
                        if p.get(pi) == Some(&b'/') && dowild(p, pi + 1, t, ti, flags) == R::Match {
                            return R::Match;
                        }
                        match_slash = true;
                    } else {
                        match_slash = false;
                    }
                } else {
                    match_slash = flags & PATHNAME == 0;
                }
                if pi >= p.len() {
                    if !match_slash && t[ti..].contains(&b'/') {
                        return R::AbortStarStar;
                    }
                    return R::Match;
                } else if !match_slash && p[pi] == b'/' {
                    // One star followed by a slash matches exactly one component.
                    match t[ti..].iter().position(|&c| c == b'/') {
                        Some(k) => ti += k,
                        None => return R::Abort,
                    }
                    pi += 1;
                    ti += 1;
                    continue;
                }
                while ti < t.len() {
                    let r = dowild(p, pi, t, ti, flags);
                    if r != R::No {
                        if !match_slash || r != R::AbortStarStar {
                            return r;
                        }
                    } else if !match_slash && t[ti] == b'/' {
                        return R::AbortStarStar;
                    }
                    ti += 1;
                }
                // The rest may still match the empty string (e.g. trailing stars).
                if p[pi..].iter().all(|&c| c == b'*') {
                    match_slash = true;
                }
                return if match_slash && p[pi..].iter().all(|&c| c == b'*') { R::Match } else { R::Abort };
            }
            b'[' => {
                pi += 1;
                let mut neg = false;
                if matches!(p.get(pi), Some(b'!' | b'^')) {
                    neg = true;
                    pi += 1;
                }
                let mut matched = false;
                let mut prev = 0u8;
                let mut first = true;
                loop {
                    let Some(&c0) = p.get(pi) else { return R::Abort };
                    if c0 == b']' && !first {
                        break;
                    }
                    first = false;
                    let mut c = c0;
                    if c == b'\\' {
                        pi += 1;
                        let Some(&x) = p.get(pi) else { return R::Abort };
                        c = x;
                        matched |= fold(c) == tc;
                    } else if c == b'-' && prev != 0 && p.get(pi + 1).is_some_and(|&x| x != b']') {
                        pi += 1;
                        let mut hi = p[pi];
                        if hi == b'\\' {
                            pi += 1;
                            let Some(&x) = p.get(pi) else { return R::Abort };
                            hi = x;
                        }
                        let up = tc.to_ascii_uppercase();
                        matched |= (prev..=hi).contains(&tc)
                            || (flags & CASEFOLD != 0 && tc.is_ascii_lowercase() && (prev..=hi).contains(&up));
                        c = 0;
                    } else if c == b'[' && p.get(pi + 1) == Some(&b':') {
                        let s = pi + 2;
                        let Some(e) = p[s..].iter().position(|&x| x == b']') else { return R::Abort };
                        if e == 0 || p[s + e - 1] != b':' {
                            matched |= tc == b'[';
                        } else {
                            match class(&p[s..s + e - 1], tc, flags & CASEFOLD != 0) {
                                Some(m) => matched |= m,
                                None => return R::Abort,
                            }
                            pi = s + e;
                            c = 0;
                        }
                    } else {
                        matched |= fold(c) == tc;
                    }
                    prev = c;
                    pi += 1;
                }
                if matched == neg || (flags & PATHNAME != 0 && tc == b'/') {
                    return R::No;
                }
            }
            _ => {
                if tc != pc {
                    return R::No;
                }
            }
        }
        pi += 1;
        ti += 1;
    }
    if ti < t.len() {
        R::No
    } else {
        R::Match
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn git_table() {
        // (expected with PATHNAME, text, pattern) from git's t3070.
        for (m, t, p) in [
            (true, "foo", "foo"), (false, "foo", "bar"), (true, "", ""), (true, "foo", "???"),
            (false, "foo", "??"), (true, "foo", "*"), (true, "foo", "f*"), (false, "foo", "*f"),
            (true, "foobar", "*ob*a*r*"), (true, "aaaaaaabababab", "*ab"), (true, "foo*", "foo\\*"),
            (true, "ball", "*[al]?"), (false, "ten", "[ten]"), (true, "ten", "**[!te]"),
            (false, "ten", "**[!ten]"), (true, "ten", "t[a-g]n"), (false, "ten", "t[!a-g]n"),
            (true, "a]b", "a[]]b"), (true, "a-b", "a[]-]b"), (false, "foo/baz/bar", "foo*bar"),
            (false, "foo/baz/bar", "foo**bar"), (true, "foobazbar", "foo**bar"),
            (true, "foo/baz/bar", "foo/**/bar"), (true, "foo/bar", "foo/**/bar"),
            (true, "foo/b/a/z/bar", "foo/**/**/bar"), (false, "foo/bar", "foo?bar"),
            (true, "foo", "**/foo"), (true, "XXX/foo", "**/foo"), (false, "foo/bba/arr", "foo/*"),
            (true, "foo/bba/arr", "foo/**"), (false, "foo/bba/arr", "foo*"), (true, "deep/foo/bar/baz", "**/bar/*"),
            (false, "deep/foo/bar", "**/bar/*"), (true, "deep/foo/bar/", "**/bar/**"), (false, "foo/bar/baz", "**/bar*"),
            (true, "a", "[[:alpha:]]"), (true, "5", "[[:alpha:][:digit:]]"), (false, "-", "[[:xdigit:]]"),
        ] {
            assert_eq!(wildmatch(p.as_bytes(), t.as_bytes(), PATHNAME), m, "{t} {p}");
        }
        assert!(wildmatch(b"foo*bar", b"foo/baz/bar", 0));
        assert!(wildmatch(b"FOO", b"foo", CASEFOLD));
    }
}
