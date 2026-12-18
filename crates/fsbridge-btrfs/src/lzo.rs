//! Safe LZO1X decompressor (translation of Linux `lzo1x_decompress_safe`,
//! original LZO1X bitstream only; the lzo-rle variant is refused).
//! Every input read and back-reference is bounds-checked, and the output is
//! capped at `max_out` bytes.

pub type LzoResult<T> = std::result::Result<T, &'static str>;

struct In<'a> {
    src: &'a [u8],
    ip: usize,
}

impl In<'_> {
    fn byte(&mut self) -> LzoResult<usize> {
        let b = *self.src.get(self.ip).ok_or("input overrun")?;
        self.ip += 1;
        Ok(usize::from(b))
    }
    fn le16(&mut self) -> LzoResult<usize> {
        let lo = self.byte()?;
        let hi = self.byte()?;
        Ok(lo | (hi << 8))
    }
    /// Run of zero bytes followed by a non-zero byte: 255 * zeros + byte.
    fn zero_run(&mut self) -> LzoResult<usize> {
        let mut zeros = 0usize;
        while *self.src.get(self.ip).ok_or("input overrun")? == 0 {
            zeros += 1;
            self.ip += 1;
        }
        let b = self.byte()?;
        zeros
            .checked_mul(255)
            .and_then(|z| z.checked_add(b))
            .ok_or("length overflow")
    }
    fn literals(&mut self, n: usize, out: &mut Vec<u8>, max_out: usize) -> LzoResult<()> {
        let end = self.ip.checked_add(n).ok_or("length overflow")?;
        let s = self.src.get(self.ip..end).ok_or("input overrun")?;
        if out.len() + n > max_out {
            return Err("output overrun");
        }
        out.extend_from_slice(s);
        self.ip = end;
        Ok(())
    }
}

fn copy_match(out: &mut Vec<u8>, dist: usize, len: usize, max_out: usize) -> LzoResult<()> {
    if dist == 0 || dist > out.len() {
        return Err("lookbehind overrun");
    }
    if out.len().checked_add(len).is_none_or(|e| e > max_out) {
        return Err("output overrun");
    }
    let start = out.len() - dist;
    for i in 0..len {
        let b = out[start + i];
        out.push(b);
    }
    Ok(())
}

/// Decompress one LZO1X block. The input must be consumed exactly.
pub fn decompress(src: &[u8], max_out: usize) -> LzoResult<Vec<u8>> {
    let mut out = Vec::with_capacity(max_out.min(1 << 17));
    if src.len() < 3 {
        return Err("input too short");
    }
    let mut r = In { src, ip: 0 };
    let mut state;
    match src[0] {
        17 => return Err("lzo-rle bitstream is not supported"),
        b if b > 17 => {
            r.ip = 1;
            let t = usize::from(b) - 17;
            r.literals(t, &mut out, max_out)?;
            state = t.min(4);
        }
        _ => state = 0,
    }
    loop {
        let t = r.byte()?;
        let (dist, len, next);
        if t < 16 {
            if state == 0 {
                let n = if t == 0 { 15 + r.zero_run()? } else { t };
                r.literals(n + 3, &mut out, max_out)?;
                state = 4;
                continue;
            } else if state != 4 {
                next = t & 3;
                dist = 1 + (t >> 2) + (r.byte()? << 2);
                len = 2;
            } else {
                next = t & 3;
                dist = 1 + 0x800 + (t >> 2) + (r.byte()? << 2);
                len = 3;
            }
        } else if t >= 64 {
            next = t & 3;
            dist = 1 + ((t >> 2) & 7) + (r.byte()? << 3);
            len = (t >> 5) + 1;
        } else if t >= 32 {
            let mut l = (t & 31) + 2;
            if l == 2 {
                l += 31 + r.zero_run()?;
            }
            let v = r.le16()?;
            dist = 1 + (v >> 2);
            next = v & 3;
            len = l;
        } else {
            let mut l = (t & 7) + 2;
            if l == 2 {
                l += 7 + r.zero_run()?;
            }
            let v = r.le16()?;
            let d = ((t & 8) << 11) + (v >> 2);
            next = v & 3;
            if d == 0 {
                // End-of-stream marker.
                if l != 3 {
                    return Err("bad end marker");
                }
                if r.ip != src.len() {
                    return Err("input not consumed");
                }
                return Ok(out);
            }
            dist = d + 0x4000;
            len = l;
        }
        copy_match(&mut out, dist, len, max_out)?;
        state = next;
        r.literals(next, &mut out, max_out)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn literal_only_stream() {
        // 3 literals ("abc") then the end marker.
        let s = [17 + 3, b'a', b'b', b'c', 0x11, 0, 0];
        assert_eq!(decompress(&s, 100).unwrap(), b"abc");
    }

    #[test]
    fn match_stream() {
        // "abcd" literal run (state 0, t=1 -> 4 literals), then a 64+ match
        // copying 4 bytes at distance 4: t = ((len-1) << 5) | ((dist-1)&7)<<2, next byte (dist-1)>>3.
        let t = (((4 - 1) << 5) | (((4 - 1) & 7) << 2)) as u8;
        let s = [1u8, b'a', b'b', b'c', b'd', t, 0, 0x11, 0, 0];
        assert_eq!(decompress(&s, 100).unwrap(), b"abcdabcd");
    }

    proptest! {
        #[test]
        fn garbage_never_panics(d in proptest::collection::vec(any::<u8>(), 0..4096)) {
            let _ = decompress(&d, 8192);
        }
    }
}
