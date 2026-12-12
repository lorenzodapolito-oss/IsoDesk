//! ISO 9660 (con Joliet ed El Torito): lettura e scrittura.
//!
//! Basato sulla specifica pubblica ECMA-119 e sulle specifiche Joliet ed El Torito.

pub mod names;
pub mod read;
pub mod udf;
pub mod write;

pub const SECTOR: u64 = 2048;

pub(crate) fn sectors_for(bytes: u64) -> u64 {
    bytes.div_ceil(SECTOR)
}

/// Scrive `v` in formato «both-endian» a 32 bit (little poi big endian).
pub(crate) fn put32_both(buf: &mut [u8], at: usize, v: u32) {
    if let Some(s) = buf.get_mut(at..at + 8) {
        s[..4].copy_from_slice(&v.to_le_bytes());
        s[4..].copy_from_slice(&v.to_be_bytes());
    }
}

pub(crate) fn put16_both(buf: &mut [u8], at: usize, v: u16) {
    if let Some(s) = buf.get_mut(at..at + 4) {
        s[..2].copy_from_slice(&v.to_le_bytes());
        s[2..].copy_from_slice(&v.to_be_bytes());
    }
}

pub(crate) fn put_bytes(buf: &mut [u8], at: usize, data: &[u8]) {
    if let Some(s) = buf.get_mut(at..at.saturating_add(data.len())) {
        s.copy_from_slice(data);
    }
}

pub(crate) fn le32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub(crate) fn le16(b: &[u8], at: usize) -> Option<u16> {
    let s = b.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

/// (anno, mese, giorno, ora, minuto, secondo) in UTC da secondi Unix.
pub fn civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let m = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    let y = if m <= 2 { y + 1 } else { y };
    let r = u32::try_from(rem).unwrap_or(0);
    (y, m, d, r / 3600, (r % 3600) / 60, r % 60)
}

/// Secondi Unix da data civile UTC (inverso di `civil`).
pub fn from_civil(y: i64, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = i64::from(if m > 2 { m - 3 } else { m + 9 });
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + i64::from(hh) * 3600 + i64::from(mm) * 60 + i64::from(ss)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_roundtrips_across_eras() {
        for secs in [
            0i64,
            86_399,
            951_782_400,
            1_700_000_000,
            -86_400,
            4_102_444_800,
        ] {
            let (y, m, d, hh, mm, ss) = civil(secs);
            assert_eq!(from_civil(y, m, d, hh, mm, ss), secs);
        }
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(951_782_400).0, 2000);
        assert_eq!(civil(951_782_400).1, 2);
        assert_eq!(civil(951_782_400).2, 29);
    }

    #[test]
    fn both_endian_helpers_are_safe_at_the_edges() {
        let mut b = [0u8; 8];
        put32_both(&mut b, 0, 0x0102_0304);
        assert_eq!(b, [4, 3, 2, 1, 1, 2, 3, 4]);
        put32_both(&mut b, 5, 1); // fuori limite: niente
        put16_both(&mut b, 100, 1);
        assert_eq!(le32(&b, 0), Some(0x0102_0304));
        assert_eq!(le32(&b, 6), None);
        assert_eq!(le32(&b, usize::MAX), None);
        assert_eq!(le16(&b, 7), None);
    }
}
