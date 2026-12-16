//! Buffer files: raw binary, Intel HEX and Motorola S-records, picked by the
//! file extension, plus the buffer checksums shown after reads and loads.
//!
//! HEX and S-record files are loaded into a flat buffer at their absolute
//! addresses; gaps read as `0xFF`. Saving skips lines that are all `0xFF`, so
//! sparse buffers (PIC18 configuration at 0x300000, EEPROM at 0xF00000) give
//! files in the layout MPLAB and other tools use.

use std::path::Path;

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Binary,
    IntelHex,
    SRecord,
}

impl Format {
    pub fn from_path(path: &Path) -> Format {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        match ext.as_str() {
            "hex" | "ihx" | "ihex" | "h86" | "a43" => Format::IntelHex,
            "s19" | "s28" | "s37" | "srec" | "mot" | "s" | "sx" => Format::SRecord,
            _ => Format::Binary,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Format::Binary => "binary",
            Format::IntelHex => "Intel HEX",
            Format::SRecord => "S-record",
        }
    }
}

/// Load a buffer file in the format its extension names.
pub fn load(path: &Path) -> Result<Vec<u8>> {
    let raw = std::fs::read(path)?;
    match Format::from_path(path) {
        Format::Binary => Ok(raw),
        f => parse(&String::from_utf8_lossy(&raw), f),
    }
}

/// Save a buffer in the format the extension names.
pub fn save(path: &Path, data: &[u8]) -> Result<()> {
    let out = match Format::from_path(path) {
        Format::Binary => data.to_vec(),
        Format::IntelHex => to_intel_hex(data).into_bytes(),
        Format::SRecord => to_srecord(data).into_bytes(),
    };
    std::fs::write(path, out)?;
    Ok(())
}

/// Parse HEX or S-record text into a flat buffer starting at address 0.
pub fn parse(text: &str, format: Format) -> Result<Vec<u8>> {
    let mut chunks: Vec<(u32, Vec<u8>)> = Vec::new();
    match format {
        Format::Binary => return Ok(text.as_bytes().to_vec()),
        Format::IntelHex => parse_intel_hex(text, &mut chunks)?,
        Format::SRecord => parse_srecord(text, &mut chunks)?,
    }
    let end = chunks
        .iter()
        .map(|(a, d)| u64::from(*a) + d.len() as u64)
        .max()
        .unwrap_or(0);
    if end > 256 << 20 {
        return Err(Error::Chip(format!(
            "file data ends at 0x{end:X}, beyond 256 MiB"
        )));
    }
    let mut buf = vec![0xFF; end as usize];
    for (a, d) in chunks {
        buf[a as usize..a as usize + d.len()].copy_from_slice(&d);
    }
    Ok(buf)
}

fn bad(line: usize, what: &str) -> Error {
    Error::Chip(format!("line {line}: {what}"))
}

fn hex_bytes(s: &str, line: usize) -> Result<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad(line, "not a hex record"));
    }
    Ok((0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect())
}

fn parse_intel_hex(text: &str, out: &mut Vec<(u32, Vec<u8>)>) -> Result<()> {
    let mut base: u32 = 0;
    for (i, l) in text.lines().enumerate() {
        let n = i + 1;
        let l = l.trim();
        if l.is_empty() {
            continue;
        }
        let rec = l.strip_prefix(':').ok_or_else(|| bad(n, "missing ':'"))?;
        let b = hex_bytes(rec, n)?;
        if b.len() < 5 || b.len() != b[0] as usize + 5 {
            return Err(bad(n, "wrong record length"));
        }
        if b.iter().fold(0u8, |s, x| s.wrapping_add(*x)) != 0 {
            return Err(bad(n, "checksum error"));
        }
        let addr = u16::from_be_bytes([b[1], b[2]]) as u32;
        let data = &b[4..b.len() - 1];
        match b[3] {
            0x00 => out.push((base.wrapping_add(addr), data.to_vec())),
            0x01 => break,
            0x02 if data.len() == 2 => base = (u16::from_be_bytes([data[0], data[1]]) as u32) << 4,
            0x04 if data.len() == 2 => base = (u16::from_be_bytes([data[0], data[1]]) as u32) << 16,
            0x03 | 0x05 => {} // start address
            _ => return Err(bad(n, "unknown record type")),
        }
    }
    Ok(())
}

fn parse_srecord(text: &str, out: &mut Vec<(u32, Vec<u8>)>) -> Result<()> {
    for (i, l) in text.lines().enumerate() {
        let n = i + 1;
        let l = l.trim();
        if l.is_empty() {
            continue;
        }
        let mut c = l.chars();
        if c.next() != Some('S') {
            return Err(bad(n, "missing 'S'"));
        }
        let kind = c.next().ok_or_else(|| bad(n, "short record"))?;
        let b = hex_bytes(&l[2..], n)?;
        if b.is_empty() || b.len() != b[0] as usize + 1 {
            return Err(bad(n, "wrong record length"));
        }
        if b.iter().fold(0u8, |s, x| s.wrapping_add(*x)) != 0xFF {
            return Err(bad(n, "checksum error"));
        }
        let alen = match kind {
            '1' => 2,
            '2' => 3,
            '3' => 4,
            '0' | '5' | '6' | '7' | '8' | '9' => continue,
            _ => return Err(bad(n, "unknown record type")),
        };
        if b.len() < alen + 2 {
            return Err(bad(n, "short record"));
        }
        let addr = b[1..1 + alen]
            .iter()
            .fold(0u32, |a, x| a << 8 | u32::from(*x));
        out.push((addr, b[1 + alen..b.len() - 1].to_vec()));
    }
    Ok(())
}

/// Intel HEX text: 16-byte data records, extended linear address records
/// where the upper 16 address bits change, all-`FF` lines left out.
pub fn to_intel_hex(data: &[u8]) -> String {
    let mut s = String::new();
    let mut upper = 0u32;
    let rec = |s: &mut String, kind: u8, addr: u16, d: &[u8]| {
        let mut b = vec![d.len() as u8, (addr >> 8) as u8, addr as u8, kind];
        b.extend_from_slice(d);
        let sum = b.iter().fold(0u8, |a, x| a.wrapping_add(*x));
        b.push(sum.wrapping_neg());
        s.push(':');
        for x in b {
            s.push_str(&format!("{x:02X}"));
        }
        s.push('\n');
    };
    for (i, chunk) in data.chunks(16).enumerate() {
        if chunk.iter().all(|&b| b == 0xFF) {
            continue;
        }
        let addr = (i * 16) as u32;
        if addr >> 16 != upper {
            upper = addr >> 16;
            rec(&mut s, 0x04, 0, &(upper as u16).to_be_bytes());
        }
        rec(&mut s, 0x00, addr as u16, chunk);
    }
    rec(&mut s, 0x01, 0, &[]);
    s
}

/// S-record text: S3 (32-bit address) records of 16 bytes, S7 terminator.
pub fn to_srecord(data: &[u8]) -> String {
    let mut s = String::new();
    let rec = |s: &mut String, kind: char, addr: u32, d: &[u8]| {
        let mut b = vec![(d.len() + 5) as u8];
        b.extend_from_slice(&addr.to_be_bytes());
        b.extend_from_slice(d);
        let sum = b.iter().fold(0u8, |a, x| a.wrapping_add(*x));
        b.push(!sum);
        s.push('S');
        s.push(kind);
        for x in b {
            s.push_str(&format!("{x:02X}"));
        }
        s.push('\n');
    };
    for (i, chunk) in data.chunks(16).enumerate() {
        if chunk.iter().all(|&b| b == 0xFF) {
            continue;
        }
        rec(&mut s, '3', (i * 16) as u32, chunk);
    }
    rec(&mut s, '7', 0, &[]);
    s
}

/// Buffer checksums: byte sums truncated to 16 and 32 bits (the values the
/// vendor software prints) and the CRC-32 of zip/PNG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checksums {
    pub sum16: u16,
    pub sum32: u32,
    pub crc32: u32,
}

impl std::fmt::Display for Checksums {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "sum16 0x{:04X}, sum32 0x{:08X}, CRC-32 0x{:08X}",
            self.sum16, self.sum32, self.crc32
        )
    }
}

pub fn checksums(data: &[u8]) -> Checksums {
    let sum = data.iter().fold(0u32, |a, &b| a.wrapping_add(u32::from(b)));
    Checksums {
        sum16: sum as u16,
        sum32: sum,
        crc32: crc32(data),
    }
}

pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, t) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *t = c;
    }
    !data.iter().fold(!0u32, |c, &b| {
        table[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intel_hex_round_trip() {
        let mut d = vec![0xFF; 0x20010];
        d[0..4].copy_from_slice(&[1, 2, 3, 4]);
        d[0x20000..0x20003].copy_from_slice(&[9, 8, 7]);
        let text = to_intel_hex(&d);
        assert!(text.starts_with(":10000000010203"));
        assert!(text.contains(":020000040002F8"));
        assert!(text.ends_with(":00000001FF\n"));
        assert_eq!(parse(&text, Format::IntelHex).unwrap(), d);
    }

    #[test]
    fn intel_hex_known_file() {
        // segment address record, then data at 0x10000 + 0x0010
        let text = ":020000021000EC\n:0400100001020304E2\n:00000001FF\n";
        let b = parse(text, Format::IntelHex).unwrap();
        assert_eq!(b.len(), 0x10014);
        assert_eq!(&b[0x10010..], &[1, 2, 3, 4]);
        assert!(parse(":0400100001020304E3\n", Format::IntelHex).is_err());
    }

    #[test]
    fn srecord_round_trip() {
        let mut d = vec![0xFF; 64];
        d[16..20].copy_from_slice(b"ABCD");
        let text = to_srecord(&d);
        assert_eq!(parse(&text, Format::SRecord).unwrap()[..20], d[..20]);
        // S1 record from a 16-bit toolchain
        let s1 = "S1070000AABBCCDDEA\nS9030000FC\n";
        assert_eq!(
            parse(s1, Format::SRecord).unwrap(),
            vec![0xAA, 0xBB, 0xCC, 0xDD]
        );
    }

    #[test]
    fn sums() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let c = checksums(&[0xFF; 0x101]);
        assert_eq!((c.sum16, c.sum32), (0xFFFF, 0xFFFF));
    }

    #[test]
    fn formats_by_extension() {
        assert_eq!(Format::from_path(Path::new("a.HEX")), Format::IntelHex);
        assert_eq!(Format::from_path(Path::new("a.s19")), Format::SRecord);
        assert_eq!(Format::from_path(Path::new("a.bin")), Format::Binary);
    }
}
