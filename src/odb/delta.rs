//! Git delta format: applying. (Creation lives in `packer`.)

use crate::bail;
use crate::error::Result;

/// Read a little-endian base-128 size.
pub fn read_size(d: &[u8], pos: &mut usize) -> Result<usize> {
    let (mut v, mut shift) = (0usize, 0);
    loop {
        let Some(&b) = d.get(*pos) else { bail!("truncated delta header") };
        *pos += 1;
        if shift > 56 {
            bail!("delta size overflow");
        }
        v |= ((b & 127) as usize) << shift;
        shift += 7;
        if b & 128 == 0 {
            return Ok(v);
        }
    }
}

/// Reconstruct a target from its base.
pub fn apply(base: &[u8], d: &[u8]) -> Result<Vec<u8>> {
    let mut p = 0;
    if read_size(d, &mut p)? != base.len() {
        bail!("delta base size mismatch");
    }
    let want = read_size(d, &mut p)?;
    if want > super::MAX_OBJECT {
        bail!("delta result too large");
    }
    let mut out = Vec::with_capacity(want.min(1 << 24));
    while p < d.len() {
        let op = d[p];
        p += 1;
        if op & 128 != 0 {
            let (mut off, mut len) = (0usize, 0usize);
            for i in 0..7 {
                if op >> i & 1 != 0 {
                    let Some(&b) = d.get(p) else { bail!("truncated delta copy") };
                    p += 1;
                    if i < 4 {
                        off |= (b as usize) << (8 * i);
                    } else {
                        len |= (b as usize) << (8 * (i - 4));
                    }
                }
            }
            if len == 0 {
                len = 0x10000;
            }
            if off + len > base.len() || out.len() + len > want {
                bail!("delta copy out of range");
            }
            out.extend_from_slice(&base[off..off + len]);
        } else if op != 0 {
            let n = op as usize;
            if p + n > d.len() || out.len() + n > want {
                bail!("delta insert out of range");
            }
            out.extend_from_slice(&d[p..p + n]);
            p += n;
        } else {
            bail!("unexpected delta opcode 0");
        }
    }
    if out.len() != want {
        bail!("delta result size mismatch");
    }
    Ok(out)
}
