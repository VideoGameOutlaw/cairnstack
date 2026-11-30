//! pkt-line framing.

use crate::bail;
use crate::error::Result;
use std::io::{Read, Write};

#[derive(Debug, PartialEq)]
pub enum Pkt {
    Data(Vec<u8>),
    Flush,
    Delim,
    End,
    Eof,
}

impl Pkt {
    /// Payload as text without the trailing newline.
    pub fn text(&self) -> Option<String> {
        match self {
            Pkt::Data(d) => Some(String::from_utf8_lossy(d).trim_end_matches('\n').to_string()),
            _ => None,
        }
    }
}

pub fn read(r: &mut dyn Read) -> Result<Pkt> {
    let mut h = [0u8; 4];
    let mut n = 0;
    while n < 4 {
        match r.read(&mut h[n..])? {
            0 if n == 0 => return Ok(Pkt::Eof),
            0 => bail!("the remote end hung up unexpectedly"),
            k => n += k,
        }
    }
    let len = match std::str::from_utf8(&h).ok().filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit())).and_then(|s| usize::from_str_radix(s, 16).ok()) {
        Some(l) => l,
        None => bail!("protocol error: bad line length character: {}", String::from_utf8_lossy(&h)),
    };
    match len {
        0 => Ok(Pkt::Flush),
        1 => Ok(Pkt::Delim),
        2 => Ok(Pkt::End),
        3 => bail!("protocol error: bad line length 3"),
        l => {
            let mut v = vec![0; l - 4];
            r.read_exact(&mut v).map_err(|_| crate::err!("the remote end hung up unexpectedly"))?;
            if v.starts_with(b"ERR ") {
                bail!("remote error: {}", String::from_utf8_lossy(&v[4..]).trim_end());
            }
            Ok(Pkt::Data(v))
        }
    }
}

pub fn write(w: &mut dyn Write, d: &[u8]) -> Result<()> {
    w.write_all(format!("{:04x}", d.len() + 4).as_bytes())?;
    w.write_all(d)?;
    Ok(())
}
pub fn line(w: &mut dyn Write, s: &str) -> Result<()> {
    write(w, format!("{}\n", s).as_bytes())
}
pub fn flush(w: &mut dyn Write) -> Result<()> {
    w.write_all(b"0000")?;
    w.flush()?;
    Ok(())
}
pub fn delim(w: &mut dyn Write) -> Result<()> {
    Ok(w.write_all(b"0001")?)
}

/// Send bytes on a side band.
pub fn band(w: &mut dyn Write, n: u8, d: &[u8]) -> Result<()> {
    for c in d.chunks(65515) {
        let mut v = vec![n];
        v.extend_from_slice(c);
        write(w, &v)?;
    }
    Ok(())
}

/// Collect band 1 until flush; band 2 is progress, band 3 an error.
pub fn demux(r: &mut dyn Read) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        match read(r)? {
            Pkt::Data(d) => match d.first() {
                Some(1) => out.extend_from_slice(&d[1..]),
                Some(2) => {}
                Some(3) => bail!("remote error: {}", String::from_utf8_lossy(&d[1..]).trim_end()),
                _ => bail!("protocol error: bad band"),
            },
            Pkt::Flush | Pkt::End => return Ok(out),
            Pkt::Delim => bail!("protocol error: unexpected delimiter"),
            Pkt::Eof => bail!("the remote end hung up unexpectedly"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn framing() {
        let mut v = Vec::new();
        line(&mut v, "hello").unwrap();
        flush(&mut v).unwrap();
        assert_eq!(v, b"000ahello\n0000");
        let mut r = &v[..];
        assert_eq!(read(&mut r).unwrap().text().as_deref(), Some("hello"));
        assert_eq!(read(&mut r).unwrap(), Pkt::Flush);
        assert_eq!(read(&mut r).unwrap(), Pkt::Eof);
        for bad in [&b"zzzz"[..], b"0003", b"00", b"0009abc", b"+123"] {
            assert!(read(&mut &bad[..]).is_err());
        }
    }
}
