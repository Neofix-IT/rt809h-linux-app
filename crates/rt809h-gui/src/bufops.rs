//! Buffer edits behind the buffer tools: patch bytes, fill a range, find a
//! byte string. Addresses and bytes are typed in hex.

/// A hex address, with or without `0x`.
pub fn parse_addr(s: &str) -> Result<usize, String> {
    let t = s.trim();
    let t = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    usize::from_str_radix(t, 16).map_err(|_| format!("\"{}\" is not a hex address", s.trim()))
}

/// Hex bytes ("DE AD BE EF", "deadbeef", "0xDE,0xAD") or, in double quotes,
/// text ("\"hello\"").
pub fn parse_bytes(s: &str) -> Result<Vec<u8>, String> {
    let t = s.trim();
    if let Some(text) = t.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        if text.is_empty() {
            return Err("empty text".into());
        }
        return Ok(text.as_bytes().to_vec());
    }
    let digits: String = t
        .split([' ', ',', ';', '\t'])
        .map(|w| w.trim_start_matches("0x").trim_start_matches("0X"))
        .collect();
    if digits.is_empty()
        || !digits.len().is_multiple_of(2)
        || !digits.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(format!("\"{t}\" is not a list of hex bytes"));
    }
    Ok((0..digits.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&digits[i..i + 2], 16).unwrap())
        .collect())
}

/// Write `bytes` at `addr`; the buffer grows (with `FF`) if they run past
/// its end, up to `limit` bytes.
pub fn patch(data: &mut Vec<u8>, addr: usize, bytes: &[u8], limit: usize) -> Result<(), String> {
    let end = addr + bytes.len();
    if end > limit {
        return Err(format!(
            "0x{addr:X}..0x{end:X} is beyond the chip (0x{limit:X})"
        ));
    }
    if end > data.len() {
        data.resize(end, 0xFF);
    }
    data[addr..end].copy_from_slice(bytes);
    Ok(())
}

/// Fill `from..=to` with `value` (the end address is included).
pub fn fill(data: &mut [u8], from: usize, to: usize, value: u8) -> Result<usize, String> {
    if from > to || to >= data.len() {
        return Err(format!(
            "0x{from:X}..0x{to:X} is not inside the buffer (0..0x{:X})",
            data.len().saturating_sub(1)
        ));
    }
    data[from..=to].fill(value);
    Ok(to - from + 1)
}

/// Next occurrence of `needle` at or after `from`, wrapping around once.
pub fn find(data: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || needle.len() > data.len() {
        return None;
    }
    let last = data.len() - needle.len();
    let hit = |range: std::ops::RangeInclusive<usize>| {
        range
            .into_iter()
            .find(|&i| &data[i..i + needle.len()] == needle)
    };
    let from = from.min(last + 1);
    hit(from..=last).or_else(|| {
        if from > 0 {
            hit(0..=(from - 1).min(last))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsing() {
        assert_eq!(parse_addr("0x1F00"), Ok(0x1F00));
        assert_eq!(parse_addr(" 1f00 "), Ok(0x1F00));
        assert!(parse_addr("zz").is_err());
        assert_eq!(parse_bytes("DE AD be ef"), Ok(vec![0xDE, 0xAD, 0xBE, 0xEF]));
        assert_eq!(parse_bytes("0x01,0x02"), Ok(vec![1, 2]));
        assert_eq!(parse_bytes("\"OK\""), Ok(b"OK".to_vec()));
        assert!(parse_bytes("ABC").is_err());
    }

    #[test]
    fn edits() {
        let mut d = vec![0u8; 16];
        patch(&mut d, 14, &[1, 2, 3], 32).unwrap();
        assert_eq!(d.len(), 17);
        assert_eq!(&d[14..], &[1, 2, 3]);
        assert!(patch(&mut d, 31, &[1, 2], 32).is_err());
        assert_eq!(fill(&mut d, 0, 3, 0xAA), Ok(4));
        assert_eq!(&d[..5], &[0xAA, 0xAA, 0xAA, 0xAA, 0]);
        assert!(fill(&mut d, 5, 40, 0).is_err());
        assert_eq!(find(&d, &[1, 2], 0), Some(14));
        assert_eq!(find(&d, &[0xAA], 2), Some(2));
        assert_eq!(find(&d, &[0xAA], 4), Some(0));
        assert_eq!(find(&d, &[9], 0), None);
    }
}
