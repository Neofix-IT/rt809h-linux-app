//! Intel flash descriptor: the region table at the start of the SPI flash
//! of Intel chipsets (ICH8 and later). The descriptor begins with the
//! signature `0FF0A55A` at offset 0x10; FLMAP0 points to the region
//! section, whose registers give each region's first and last 4 KiB block.

/// One flash region; `limit` is the last byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    pub index: u8,
    pub base: u32,
    pub limit: u32,
}

const SIGNATURE: u32 = 0x0FF0_A55A;

/// Short names (for `--region`) and descriptions of the region slots.
const NAMES: [(&str, &str); 16] = [
    ("fd", "Flash descriptor"),
    ("bios", "BIOS"),
    ("me", "Intel ME"),
    ("gbe", "Gigabit Ethernet"),
    ("pd", "Platform data"),
    ("devexp", "Device expansion"),
    ("bios2", "Secondary BIOS"),
    ("res7", "Reserved"),
    ("ec", "Embedded controller"),
    ("devexp2", "Device expansion 2"),
    ("ie", "Innovation engine"),
    ("10gbe0", "10 GbE 0"),
    ("10gbe1", "10 GbE 1"),
    ("res13", "Reserved"),
    ("res14", "Reserved"),
    ("ptt", "PTT"),
];

impl Region {
    pub fn len(&self) -> u32 {
        self.limit - self.base + 1
    }

    pub fn is_empty(&self) -> bool {
        false
    }

    pub fn name(&self) -> &'static str {
        NAMES[self.index as usize].0
    }

    pub fn description(&self) -> &'static str {
        NAMES[self.index as usize].1
    }
}

impl std::fmt::Display for Region {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:<7} 0x{:08X}-0x{:08X} {:>6} KiB  {}",
            self.name(),
            self.base,
            self.limit,
            self.len() / 1024,
            self.description()
        )
    }
}

fn le32(d: &[u8], at: usize) -> Option<u32> {
    d.get(at..at + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Regions in use, from the first 4 KiB (or more) of a flash image. None if
/// the image has no descriptor.
pub fn parse(data: &[u8]) -> Option<Vec<Region>> {
    if le32(data, 0x10)? != SIGNATURE {
        return None;
    }
    let flmap0 = le32(data, 0x14)?;
    let flmap1 = le32(data, 0x18)?;
    let frba = (((flmap0 >> 16) & 0xFF) << 4) as usize;
    let fmba = ((flmap1 & 0xFF) << 4) as usize;
    // the region section ends where the next section starts
    let slots = if fmba > frba {
        ((fmba - frba) / 4).min(16)
    } else {
        16
    };
    if frba == 0 {
        return None;
    }
    let mut out = Vec::new();
    for i in 0..slots {
        let Some(v) = le32(data, frba + 4 * i) else {
            break;
        };
        let base = (v & 0x7FFF) << 12;
        let limit = (((v >> 16) & 0x7FFF) << 12) | 0xFFF;
        if base > limit {
            continue;
        }
        out.push(Region {
            index: i as u8,
            base,
            limit,
        });
    }
    // a valid descriptor always maps itself at the start
    out.first()
        .filter(|r| r.index == 0 && r.base == 0)
        .map(|_| out.clone())
}

/// One line naming the regions of an image with a descriptor, for logs.
pub fn summary(data: &[u8]) -> Option<String> {
    let mut regions = parse(data)?;
    regions.sort_by_key(|r| r.base);
    let parts: Vec<String> = regions
        .iter()
        .map(|r| format!("{} 0x{:X}-0x{:X}", r.name(), r.base, r.limit))
        .collect();
    Some(format!("Intel flash descriptor: {}", parts.join(", ")))
}

/// A region by short name ("bios", "me", ...) or slot number.
pub fn find<'a>(regions: &'a [Region], name: &str) -> Option<&'a Region> {
    let n = name.trim().to_ascii_lowercase();
    let n = match n.as_str() {
        "descriptor" => "fd",
        "ethernet" => "gbe",
        "csme" | "txe" => "me",
        other => other,
    };
    regions
        .iter()
        .find(|r| r.name() == n || n.parse::<u8>() == Ok(r.index))
}

/// An image with a descriptor (fd, gbe, me, bios) for tests.
#[cfg(test)]
pub(crate) fn sample(size: u32) -> Vec<u8> {
    let mut d = vec![0xFF; size as usize];
    d[0x10..0x14].copy_from_slice(&SIGNATURE.to_le_bytes());
    // FRBA = 0x40, FMBA = 0x80
    d[0x14..0x18].copy_from_slice(&0x0004_0003u32.to_le_bytes());
    d[0x18..0x1C].copy_from_slice(&0x0000_0008u32.to_le_bytes());
    let reg = |base: u32, limit: u32| ((limit >> 12) << 16) | (base >> 12);
    let regs = [
        reg(0, 0xFFF),
        reg(0x30_0000, size - 1),
        reg(0x3000, 0x2F_FFFF),
        reg(0x1000, 0x2FFF),
        0x0000_7FFF,
    ];
    for (i, r) in regs.iter().enumerate() {
        d[0x40 + 4 * i..0x44 + 4 * i].copy_from_slice(&r.to_le_bytes());
    }
    for i in regs.len()..16 {
        d[0x40 + 4 * i..0x44 + 4 * i].copy_from_slice(&0x0000_7FFFu32.to_le_bytes());
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regions_of_a_descriptor() {
        let d = sample(8 << 20);
        let r = parse(&d[..4096]).unwrap();
        let names: Vec<&str> = r.iter().map(|r| r.name()).collect();
        assert_eq!(names, ["fd", "bios", "me", "gbe"]);
        let bios = find(&r, "BIOS").unwrap();
        assert_eq!((bios.base, bios.len()), (0x30_0000, 0x50_0000));
        assert_eq!(find(&r, "2").unwrap().name(), "me");
        assert_eq!(find(&r, "descriptor").unwrap().len(), 4096);
        assert!(find(&r, "ec").is_none());
        assert!(parse(&vec![0xFF; 4096]).is_none());
        assert_eq!(
            summary(&d).unwrap(),
            "Intel flash descriptor: fd 0x0-0xFFF, gbe 0x1000-0x2FFF, me 0x3000-0x2FFFFF, \
             bios 0x300000-0x7FFFFF"
        );
    }
}
