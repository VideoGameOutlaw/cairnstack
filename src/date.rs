//! Dates: civil calendar conversion, parsing and the formats `log` prints.

/// Days since 1970-01-01 to (year, month, day).
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// Inverse of `civil`.
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

const MON: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAY: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

pub fn format_tz(tz: i32) -> String {
    let a = tz.abs();
    format!("{}{:02}{:02}", if tz < 0 { '-' } else { '+' }, a / 60, a % 60)
}

/// Format a timestamp. Modes: default, iso, iso-strict, short, rfc, raw, unix, relative.
pub fn format(time: i64, tz: i32, mode: &str) -> String {
    let local = time + tz as i64 * 60;
    let days = local.div_euclid(86400);
    let s = local.rem_euclid(86400);
    let (y, m, d) = civil(days);
    let (hh, mm, ss) = (s / 3600, s / 60 % 60, s % 60);
    let wd = DAY[(days + 4).rem_euclid(7) as usize];
    let mon = MON[m as usize - 1];
    let z = format_tz(tz);
    match mode {
        "iso" | "iso8601" => format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} {z}"),
        "iso-strict" | "iso8601-strict" => {
            let zz = if tz == 0 { "Z".to_string() } else { format!("{}:{}", &z[..3], &z[3..]) };
            format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}{zz}")
        }
        "short" => format!("{y:04}-{m:02}-{d:02}"),
        "rfc" | "rfc2822" => format!("{wd}, {d} {mon} {y:04} {hh:02}:{mm:02}:{ss:02} {z}"),
        "raw" => format!("{time} {z}"),
        "unix" => time.to_string(),
        "relative" => relative(now() - time),
        _ => format!("{wd} {mon} {d} {hh:02}:{mm:02}:{ss:02} {y:04} {z}"),
    }
}

fn relative(d: i64) -> String {
    let p = |n: i64, u: &str| format!("{} {}{} ago", n, u, if n == 1 { "" } else { "s" });
    match d {
        i64::MIN..=-1 => "in the future".into(),
        0..=89 => p(d, "second"),
        90..=5399 => p((d + 30) / 60, "minute"),
        5400..=129_599 => p((d + 1800) / 3600, "hour"),
        129_600..=1_209_599 => p((d + 43200) / 86400, "day"),
        1_209_600..=6_047_999 => p((d + 302_400) / 604_800, "week"),
        6_048_000..=31_535_999 => p((d + 1_296_000) / 2_592_000, "month"),
        _ => p((d + 15_768_000) / 31_536_000, "year"),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Parse a date: `@secs tz`, `secs tz`, or `YYYY-MM-DD[ T]HH:MM[:SS][ tz]`.
pub fn parse(s: &str) -> Option<(i64, i32)> {
    let s = s.trim();
    if s == "now" {
        return Some((now(), 0));
    }
    let raw = s.strip_prefix('@').unwrap_or(s);
    let mut it = raw.split_whitespace();
    if let Some(t) = it.next().and_then(|x| x.parse::<i64>().ok()) {
        let tz = it.next().map(crate::object::parse_tz).unwrap_or(0);
        return Some((t, tz));
    }
    let b: Vec<&str> = s.split(['T', ' ']).filter(|x| !x.is_empty()).collect();
    let mut ymd = b.first()?.split(['-', '/']).map(|x| x.parse::<i64>().ok());
    let (y, m, d) = (ymd.next()??, ymd.next()??, ymd.next()??);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let mut secs = 0i64;
    let mut tz = 0;
    if let Some(t) = b.get(1) {
        let mut t = t.trim_end_matches('Z').to_string();
        if let Some(i) = t.find(['+', '-']) {
            tz = crate::object::parse_tz(&t[i..].replace(':', ""));
            t.truncate(i);
        }
        let mut it = t.split(':').map(|x| x.parse::<i64>().unwrap_or(0));
        secs = it.next().unwrap_or(0) * 3600 + it.next().unwrap_or(0) * 60 + it.next().unwrap_or(0);
    }
    if let Some(z) = b.get(2) {
        tz = crate::object::parse_tz(&z.replace(':', ""));
    }
    Some((days_from_civil(y, m as u32, d as u32) * 86400 + secs - tz as i64 * 60, tz))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_dates() {
        assert_eq!(format(0, 0, "default"), "Thu Jan 1 00:00:00 1970 +0000");
        assert_eq!(format(1_700_000_000, -300, "iso"), "2023-11-14 17:13:20 -0500");
        assert_eq!(parse("2023-11-14 17:13:20 -0500"), Some((1_700_000_000, -300)));
        assert_eq!(parse("2023-11-14T22:13:20Z"), Some((1_700_000_000, 0)));
        for d in [-719468i64, -1, 0, 59, 11016, 19000] {
            let (y, m, dd) = civil(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
    }
}
