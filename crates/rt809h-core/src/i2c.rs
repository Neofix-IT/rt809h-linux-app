//! I2C serial EEPROMs (24xx family), bit-banged through the FTDI MPSSE
//! engine.
//!
//! Pins: ADBUS0 = SCL, ADBUS1 = SDA out, ADBUS2 = SDA in. SDA is released by
//! switching ADBUS1 to an input; the socket has pull-ups. Bus speed 100 kHz.

use crate::ftdi::Ftdi;
use crate::spi::Progress;
use crate::{Error, Result};

const DIR_DRIVE: u8 = 0x13;
const DIR_RELEASE: u8 = 0x11;
const DIR_IDLE: u8 = 0x10;
/// 12 MHz / ((1 + 0x3B) * 2) = 100 kHz
const DIVISOR: [u8; 3] = [0x86, 0x3B, 0x00];

/// How the memory beyond the first 256 bytes is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// block bits in the device address byte (24xx)
    Standard,
    /// JEDEC EE1004 (DDR4 SPD): two 256-byte pages at the same device
    /// address, chosen with the SPA0 / SPA1 commands
    Ee1004,
    /// Microchip EERAM: SRAM with an EEPROM shadow; a write ends with a
    /// software STORE through the control registers
    Eeram,
}

/// Size-dependent addressing of a 24xx part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EepromGeometry {
    pub size: u32,
    /// word address bytes after the device address (1 or 2)
    pub addr_bytes: u8,
    pub page: u32,
    /// address bits covered by the word address; higher bits select a block
    pub span: u8,
    /// device address bit that takes the lowest block bit (1 = A0, 3 = A2)
    pub block_shift: u8,
    /// device address (write) of the first block
    pub dev: u8,
    pub kind: Kind,
}

impl EepromGeometry {
    pub fn for_size(size: u32) -> Self {
        let (addr_bytes, page) = match size {
            0..=256 => (1, 8),
            257..=2048 => (1, 16),
            2049..=8192 => (2, 32),
            8193..=32768 => (2, 64),
            32769..=65536 => (2, 128),
            _ => (2, 256),
        };
        EepromGeometry {
            size,
            addr_bytes,
            page,
            span: if addr_bytes == 1 { 8 } else { 16 },
            block_shift: 1,
            dev: 0xA0,
            kind: Kind::Standard,
        }
    }

    /// Geometry of a part by its name: 24xx numbers and the memories in
    /// [`special`].
    pub fn from_name(name: &str) -> Option<Self> {
        special(name).or_else(|| size_from_name(name).map(|n| Self::for_part(name, n)))
    }

    /// Geometry of a named part: Microchip's 24xx1025 and 24xx515 take the
    /// block bit in the A2 position (the 515 has 32 KiB blocks).
    pub fn for_part(name: &str, size: u32) -> Self {
        let mut g = Self::for_size(size);
        let base = name
            .split(['@', '('])
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        let microchip = ["24AA", "24LC", "24FC"].iter().any(|p| base.starts_with(p));
        if microchip && base[4..].starts_with("1025") {
            g.block_shift = 3;
        } else if microchip && base[4..].starts_with("515") {
            g.block_shift = 3;
            g.span = 15;
        }
        g
    }

    /// Device address byte (write) for a memory address: upper address bits
    /// that do not fit the word address go into the block bits.
    fn device(&self, addr: u32) -> u8 {
        match self.kind {
            Kind::Ee1004 | Kind::Eeram => self.dev,
            Kind::Standard => {
                self.dev | ((((addr >> self.span) & 7) as u8) << self.block_shift) & 0x0E
            }
        }
    }

    fn word(&self, addr: u32) -> Vec<u8> {
        if self.addr_bytes == 1 {
            vec![addr as u8]
        } else {
            vec![(addr >> 8) as u8, addr as u8]
        }
    }

    /// Largest block that can be read without crossing a device address
    /// boundary.
    fn read_block(&self) -> u32 {
        1 << self.span
    }
}

/// MPSSE command builder for bit-banged I2C.
#[derive(Default)]
struct Cmd(Vec<u8>);

impl Cmd {
    fn pins(&mut self, scl: bool, sda: bool, dir: u8, repeat: usize) {
        let v = scl as u8 | (sda as u8) << 1;
        for _ in 0..repeat {
            self.0.extend_from_slice(&[0x80, v, dir]);
        }
    }

    fn start(&mut self) {
        self.pins(true, true, DIR_DRIVE, 4);
        self.pins(true, false, DIR_DRIVE, 8);
        self.pins(false, false, DIR_DRIVE, 4);
    }

    fn stop(&mut self) {
        self.pins(false, true, DIR_DRIVE, 1);
        self.pins(false, false, DIR_DRIVE, 1);
        self.pins(true, false, DIR_DRIVE, 4);
        self.pins(true, true, DIR_DRIVE, 8);
        self.pins(false, false, DIR_IDLE, 1);
    }

    /// Send a byte and clock in the ACK bit (1 reply byte, bit 0 = NACK).
    fn byte_ack(&mut self, b: u8) {
        self.pins(false, true, DIR_DRIVE, 1);
        self.0.extend_from_slice(&[0x11, 0x00, 0x00, b]);
        self.pins(false, true, DIR_RELEASE, 3);
        self.0.extend_from_slice(&[0x22, 0x00]);
    }

    /// Send a byte and clock past the ACK without reading it.
    fn byte(&mut self, b: u8) {
        self.pins(false, true, DIR_DRIVE, 1);
        self.0.extend_from_slice(&[0x11, 0x00, 0x00, b, 0x8E, 0x00]);
    }

    /// Read a byte (1 reply byte) and answer ACK, or NACK for the last one.
    fn read(&mut self, last: bool) {
        self.pins(false, true, DIR_DRIVE, 2);
        self.0.extend_from_slice(&[0x24, 0x00, 0x00]);
        self.pins(false, last, DIR_DRIVE, 1);
        self.0.extend_from_slice(&[0x8E, 0x00]);
    }

    fn flush(&mut self) {
        self.0.push(0x87);
    }
}

/// Byte pipe to the MPSSE engine (the FTDI, or a chip emulator in tests).
pub trait Link {
    fn write(&mut self, data: &[u8]) -> Result<()>;
    fn read_exact(&mut self, n: usize) -> Result<Vec<u8>>;
}

impl Link for Ftdi {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        Ftdi::write(self, data)
    }
    fn read_exact(&mut self, n: usize) -> Result<Vec<u8>> {
        Ftdi::read_exact(self, n)
    }
}

impl Link for crate::emu::Mpsse {
    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.feed(data);
        Ok(())
    }
    fn read_exact(&mut self, n: usize) -> Result<Vec<u8>> {
        if self.replies.len() < n {
            return Err(Error::Timeout(format!(
                "emulator has {} of {n} bytes",
                self.replies.len()
            )));
        }
        Ok(self.replies.drain(..n).collect())
    }
}

pub struct I2cBus<'a> {
    ftdi: &'a mut dyn Link,
}

impl<'a> I2cBus<'a> {
    /// The FTDI must already be in MPSSE mode with the socket routed.
    pub fn init(ftdi: &'a mut dyn Link) -> Result<Self> {
        ftdi.write(&DIVISOR)?;
        let mut c = Cmd::default();
        c.pins(true, true, DIR_DRIVE, 2);
        c.stop();
        ftdi.write(&c.0)?;
        Ok(I2cBus { ftdi })
    }

    fn run(&mut self, mut c: Cmd, replies: usize) -> Result<Vec<u8>> {
        if replies == 0 {
            return self.ftdi.write(&c.0).map(|_| Vec::new());
        }
        c.flush();
        self.ftdi.write(&c.0)?;
        self.ftdi.read_exact(replies)
    }

    /// True if a device acknowledges `dev` (8-bit write address).
    pub fn probe(&mut self, dev: u8) -> Result<bool> {
        let mut c = Cmd::default();
        c.start();
        c.byte_ack(dev);
        c.stop();
        Ok(self.run(c, 1)?[0] & 1 == 0)
    }

    /// 7-bit addresses (0x08..=0x77) that acknowledge, probed in one USB
    /// round trip.
    pub fn scan(&mut self) -> Result<Vec<u8>> {
        let addrs: Vec<u8> = (0x08..=0x77).collect();
        let mut c = Cmd::default();
        for &a in &addrs {
            c.start();
            c.byte_ack(a << 1);
            c.stop();
        }
        let acks = self.run(c, addrs.len())?;
        Ok(addrs
            .into_iter()
            .zip(acks)
            .filter(|(_, ack)| ack & 1 == 0)
            .map(|(a, _)| a)
            .collect())
    }

    /// Wait for the end of an internal write cycle (acknowledge polling).
    fn wait_ready(&mut self, dev: u8) -> Result<()> {
        for _ in 0..200 {
            if self.probe(dev)? {
                return Ok(());
            }
        }
        Err(Error::Protocol(
            "EEPROM did not finish its write cycle".into(),
        ))
    }
}

pub struct Eeprom<'a> {
    bus: I2cBus<'a>,
    pub geo: EepromGeometry,
    /// EE1004 page last selected
    spd_page: Option<u8>,
}

/// EE1004 set-page commands (write addresses of SPA0 / SPA1)
const SPA: [u8; 2] = [0x6C, 0x6E];
/// EERAM control registers (write address)
const EERAM_CONTROL: u8 = 0x30;

impl<'a> Eeprom<'a> {
    pub fn new(bus: I2cBus<'a>, geo: EepromGeometry) -> Self {
        Eeprom {
            bus,
            geo,
            spd_page: None,
        }
    }

    /// Select the EE1004 page holding `addr` (no-op for other parts).
    fn select(&mut self, addr: u32) -> Result<()> {
        if self.geo.kind != Kind::Ee1004 {
            return Ok(());
        }
        let p = ((addr >> 8) & 1) as u8;
        if self.spd_page == Some(p) {
            return Ok(());
        }
        // the data bytes are don't-care; some parts do not acknowledge them
        let mut c = Cmd::default();
        c.start();
        c.byte(SPA[p as usize]);
        c.byte(0);
        c.byte(0);
        c.stop();
        self.bus.run(c, 0)?;
        self.spd_page = Some(p);
        Ok(())
    }

    /// Check that the chip answers at its base address.
    pub fn present(&mut self) -> Result<bool> {
        self.bus.probe(self.geo.device(0))
    }

    pub fn read(&mut self, progress: Progress) -> Result<Vec<u8>> {
        let size = self.geo.size;
        let mut out = Vec::with_capacity(size as usize);
        // keep each USB transfer modest: 256 bytes per command batch
        let chunk = 256.min(self.geo.read_block()).min(size);
        let mut addr = 0;
        while addr < size {
            let n = chunk.min(size - addr);
            let dev = self.geo.device(addr);
            self.select(addr)?;
            let mut c = Cmd::default();
            c.start();
            c.byte_ack(dev);
            for w in self.geo.word(addr) {
                c.byte_ack(w);
            }
            c.start();
            c.byte_ack(dev | 1);
            for i in 0..n {
                c.read(i + 1 == n);
            }
            c.stop();
            let acks = 2 + self.geo.addr_bytes as usize;
            let r = self.bus.run(c, acks + n as usize)?;
            if r[..acks].iter().any(|a| a & 1 != 0) {
                return Err(Error::Protocol(format!(
                    "no acknowledge from the EEPROM at 0x{addr:X}"
                )));
            }
            out.extend_from_slice(&r[acks..]);
            addr += n;
            if !progress(addr as u64, size as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(out)
    }

    pub fn write(&mut self, data: &[u8], progress: Progress) -> Result<()> {
        let size = (data.len() as u32).min(self.geo.size);
        let page = self.geo.page;
        let mut addr = 0;
        while addr < size {
            let n = (page - addr % page).min(size - addr);
            let dev = self.geo.device(addr);
            self.bus.wait_ready(dev)?;
            self.select(addr)?;
            let mut c = Cmd::default();
            c.start();
            c.byte(dev);
            for w in self.geo.word(addr) {
                c.byte(w);
            }
            for &b in &data[addr as usize..(addr + n) as usize] {
                c.byte(b);
            }
            c.stop();
            self.bus.run(c, 0)?;
            addr += n;
            if !progress(addr as u64, size as u64) {
                return Err(Error::Cancelled);
            }
        }
        self.bus.wait_ready(self.geo.device(0))?;
        if self.geo.kind == Kind::Eeram {
            // COMMAND register (0x55) of the control block: STORE
            let mut c = Cmd::default();
            c.start();
            c.byte(EERAM_CONTROL);
            c.byte(0x55);
            c.byte(0x33);
            c.stop();
            self.bus.run(c, 0)?;
            self.bus.wait_ready(EERAM_CONTROL)?;
        }
        Ok(())
    }

    /// EEPROMs have no erase command: fill with 0xFF.
    pub fn erase(&mut self, progress: Progress) -> Result<()> {
        let ff = vec![0xFF; self.geo.size as usize];
        self.write(&ff, progress)
    }
}

/// I2C memories whose part numbers do not follow the 24xx scheme: SPD
/// EEPROMs with temperature sensors, older Philips/Siemens/Toshiba parts,
/// F-RAM companions, RTC EEPROMs and SFP transceiver modules. Sizes and
/// device addresses follow the makers' datasheets; where the page size is
/// not certain, writes go byte by byte (every I2C EEPROM takes those).
/// Packages with more than eight pins are left out (their pinout differs
/// from the 8-pin socket wiring); the in-circuit entries cover them.
fn special(name: &str) -> Option<EepromGeometry> {
    let mut parts = name.splitn(2, '@');
    let base = parts.next()?.split('(').next()?.to_ascii_uppercase();
    if let Some(pkg) = parts.next() {
        let p = pkg.to_ascii_uppercase();
        let pins: String = p
            .trim_start_matches(|c: char| c.is_ascii_alphabetic())
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        let small = p.starts_with("SOT") || pins.parse::<u32>().is_ok_and(|n| n <= 8);
        if !small {
            return None;
        }
    }
    let any = |ps: &[&str]| ps.iter().any(|p| base.starts_with(p));
    let std = |size: u32, page: u32| {
        Some(EepromGeometry {
            page,
            ..EepromGeometry::for_size(size)
        })
    };
    // DDR4 SPD with temperature sensor (EE1004 / TSE2004av)
    if any(&["STTS2004", "TSE2004", "AT30TSE004", "MCP98244"]) {
        return Some(EepromGeometry {
            kind: Kind::Ee1004,
            size: 512,
            page: 16,
            ..EepromGeometry::for_size(256)
        });
    }
    // DDR3 SPD with temperature sensor (EE1002 / TSE2002av)
    if any(&[
        "SE97",
        "STTS2002",
        "TSE2002",
        "MCP98242",
        "MCP98243",
        "AT30TSE002",
    ]) {
        return std(256, 16);
    }
    // temperature sensor with serial EEPROM
    for (p, size) in [
        ("AT30TSE752", 256),
        ("AT30TSE754", 512),
        ("AT30TSE758", 1024),
    ] {
        if base.starts_with(p) {
            return std(size, 16);
        }
    }
    // EERAM: SRAM behind a two-byte address, saved by a STORE command
    for (p, size) in [
        ("47C04", 512),
        ("47L04", 512),
        ("47C16", 2048),
        ("47L16", 2048),
    ] {
        if base.starts_with(p) {
            return Some(EepromGeometry {
                kind: Kind::Eeram,
                addr_bytes: 2,
                span: 16,
                page: 64,
                ..EepromGeometry::for_size(size)
            });
        }
    }
    // RTCs with an EEPROM at a fixed device address (1010111)
    if any(&["MCP79410", "MCP79411", "MCP79412"]) {
        return Some(EepromGeometry {
            dev: 0xAE,
            ..EepromGeometry::for_size(128)
        });
    }
    if base.starts_with("ISL12026") {
        return Some(EepromGeometry {
            dev: 0xAE,
            addr_bytes: 2,
            span: 16,
            page: 16,
            ..EepromGeometry::for_size(512)
        });
    }
    // transceiver modules: SFP ID (A0h) and diagnostics (A2h); QSFP/XFP
    // lower page and page 00
    match base.as_str() {
        "SFP" | "SFP+" => return std(512, 8),
        "QSFP+" | "XFP" => return std(256, 8),
        _ => {}
    }
    // processor companions and other F-RAM (no write delay)
    if any(&["FM3164", "FM3264", "MR44V064"]) {
        return std(8192, 64);
    }
    if any(&["FM31256", "FM32256", "FM30C256", "CY15B256J"]) {
        return std(32768, 64);
    }
    // Xicor/Intersil supervisors with EEPROM
    for (ps, size) in [
        (&["X4043", "X4045"], 512),
        (&["X4163", "X4165"], 2048),
        (&["X4323", "X4325"], 4096),
        (&["X4643", "X4645"], 8192),
        (&["X4283", "X4285"], 16384),
    ] {
        if any(ps) {
            return std(size, 16);
        }
    }
    // Rohm WLCSP EEPROMs: BRCx0nnG = nn kbit
    if let Some(rest) = base.strip_prefix("BRC") {
        let b = rest.as_bytes();
        if b.len() >= 5 && b[0].is_ascii_alphabetic() && b[1] == b'0' && b[4] == b'G' {
            if let Ok(k) = rest[2..4].parse::<u32>() {
                if k.is_power_of_two() {
                    return std(k * 128, 8);
                }
            }
        }
    }
    // older parts, written byte by byte
    for (ps, size) in [
        (
            &[
                "PCA8581", "PCD8572", "HT2201", "85C72", "TC9WMB1", "SDA2516", "SDE2516",
            ][..],
            128,
        ),
        (
            &[
                "PCA8582", "PCD8582", "PCF8582", "PCF85102", "PCF85103", "INF8582", "PCA9500",
                "PCA9501", "85C82", "TC9WMB2", "SDA2526", "SDE2526",
            ][..],
            256,
        ),
        (&["PCF8594", "85C92", "TC9WMB4", "SDA2546"][..], 512),
        (&["PCF8598", "TC9WMB8", "SDA2586"][..], 1024),
        (&["PCF85116", "INF85116"][..], 2048),
    ] {
        if any(ps) {
            return std(size, 1);
        }
    }
    None
}

/// Capacity in bytes from a 24xx part number ("AT24C02D" -> 256,
/// "24LC256" -> 32768, "M24M01" -> 131072). None if it does not look like
/// a 24-series part.
pub fn size_from_name(name: &str) -> Option<u32> {
    let base = name.split(['@', '(']).next()?.to_ascii_uppercase();
    // kbit-numbered serial memories (FRAM, nvSRAM)
    for key in ["85RC", "14MB", "14ME", "14MC"] {
        if let Some(i) = base.find(key) {
            let d: String = base[i + 4..]
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let Some(k) = d.parse::<u32>().ok().filter(|k| k.is_power_of_two()) {
                return Some(k * 128);
            }
        }
    }
    // 24xx EEPROMs, the 34xx SPD variants and ST's 25Cxx/25Wxx I2C parts
    let b = base.as_bytes();
    (0..b.len().saturating_sub(1))
        .filter(|&i| {
            let next = b.get(i + 2).copied().unwrap_or(b' ');
            match &b[i..i + 2] {
                b"24" | b"34" => true,
                b"25" => matches!(next, b'C' | b'W' | b'E'),
                _ => false,
            }
        })
        .find_map(|i| series_size(&base[i + 2..]))
}

/// Capacity from what follows the series number ("C02" -> 256, "LC512" -> 64 KiB).
pub(crate) fn series_size(rest: &str) -> Option<u32> {
    // skip family letters (C, LC, AA, CS, FC, CM, ...)
    let letters: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect();
    if letters.len() > 3 {
        return None;
    }
    let digits: String = rest[letters.len()..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let after = rest[letters.len() + digits.len()..].chars().next();
    if (letters.ends_with('M') || after == Some('M')) && !digits.is_empty() {
        // 24M01, 24CM02, BR24G1M: megabits
        return digits.parse::<u32>().ok().map(|m| m * 128 * 1024);
    }
    let kbit = |d: &str| -> Option<u32> {
        let k: u32 = d.parse().ok()?;
        (d.len() >= 2 && k.is_power_of_two() && (1..=512).contains(&k)).then_some(k * 128)
    };
    if letters == "V" || letters == "VN" {
        // Cypress/Ramtron FM24V FRAM: 01/02/05/10 = 128 kbit .. 1 Mbit
        return match digits.as_str() {
            "01" => Some(16 * 1024),
            "02" => Some(32 * 1024),
            "05" => Some(64 * 1024),
            "10" => Some(128 * 1024),
            _ => None,
        };
    }
    if letters == "MAC" {
        // AT24MAC402/602: 2 kbit EEPROM plus a factory EUI
        return matches!(digits.as_str(), "402" | "602").then_some(256);
    }
    match digits.as_str() {
        "00" => Some(16),
        "09" => Some(1024),
        "11" | "61" => Some(128),
        "22" | "211" | "62" => Some(256),
        "33" => Some(4096),
        "129" => Some(16 * 1024),
        "257" => Some(32 * 1024),
        "515" => Some(64 * 1024),
        "21" | "014" => Some(128),
        "52" => Some(256),
        "024" | "025" | "03" => Some(256),
        "05" => Some(512),
        "17" | "164" | "174" => Some(2048),
        "65" | "66" => Some(8192),
        "1024" | "1025" | "1026" => Some(128 * 1024),
        "2048" => Some(256 * 1024),
        d => kbit(d).or_else(|| match d.len() {
            // trailing variant digit: 24C023, 25C086, 24W166
            3 => kbit(&d[..2]),
            // two variant digits: LE24C0221, LE24CB1283, KS24A2561
            4 => kbit(&d[..3]).or_else(|| kbit(&d[..2])),
            _ => None,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(size_from_name("AT24C02D@SOIC8-150"), Some(256));
        assert_eq!(size_from_name("24LC256"), Some(32768));
        assert_eq!(size_from_name("M24M01"), Some(131072));
        assert_eq!(size_from_name("24C1024"), Some(131072));
        assert_eq!(size_from_name("BR24G16"), Some(2048));
        assert_eq!(size_from_name("24AA00"), Some(16));
        assert_eq!(size_from_name("24C21"), Some(128));
        assert_eq!(size_from_name("W25Q64"), None);
        assert_eq!(size_from_name("24LC025"), Some(256));
        assert_eq!(size_from_name("34AA04"), Some(512));
        assert_eq!(size_from_name("CAT24FC65"), Some(8192));
        assert_eq!(size_from_name("ST25C086"), Some(1024));
        assert_eq!(size_from_name("LE24C023"), Some(256));
        assert_eq!(size_from_name("CAT24WC17"), Some(2048));
        assert_eq!(size_from_name("MB85RC64TA"), Some(8192));
        assert_eq!(size_from_name("CY14MB064J1"), Some(8192));
        assert_eq!(size_from_name("S524AD0XD1"), None);
        assert_eq!(size_from_name("BR24G1M-3A"), Some(131072));
        assert_eq!(size_from_name("24LCS52"), Some(256));
        assert_eq!(size_from_name("FM24V02A@SOIC8-150"), Some(32768));
        assert_eq!(size_from_name("FM24VN10"), Some(131072));
        assert_eq!(size_from_name("24LC515"), Some(65536));
        assert_eq!(size_from_name("NM24C09F"), Some(1024));
        assert_eq!(size_from_name("24LCS22A"), Some(256));
        assert_eq!(size_from_name("AT24MAC602"), Some(256));
        assert_eq!(size_from_name("CAT24WC257"), Some(32768));
    }

    fn roundtrip(size: u32) {
        let mut emu = crate::emu::Mpsse::new(Box::new(crate::emu::I2cEeprom::new(size as usize)));
        let bus = I2cBus::init(&mut emu).unwrap();
        let mut e = Eeprom::new(bus, EepromGeometry::for_size(size));
        assert!(e.present().unwrap());
        let mut p = |_: u64, _: u64| true;
        let got = e.read(&mut p).unwrap();
        let want: Vec<u8> = (0..size as usize).map(crate::emu::pattern).collect();
        assert_eq!(got, want, "read {size}");
        let data: Vec<u8> = (0..size).map(|i| (i * 7 + 3) as u8).collect();
        e.write(&data, &mut p).unwrap();
        assert_eq!(e.read(&mut p).unwrap(), data, "write {size}");
    }

    #[test]
    fn emulated_chips() {
        for size in [16, 128, 256, 512, 2048, 8192, 32768, 131072] {
            roundtrip(size);
        }
    }

    #[test]
    fn scan_finds_the_eeprom() {
        let mut emu = crate::emu::Mpsse::new(Box::new(crate::emu::I2cEeprom::new(2048)));
        let mut bus = I2cBus::init(&mut emu).unwrap();
        // a 24C16 answers on all eight block addresses
        assert_eq!(bus.scan().unwrap(), (0x50..=0x57).collect::<Vec<u8>>());
    }

    fn round_trip(chip: crate::emu::I2cEeprom, geo: EepromGeometry) {
        let mut emu = crate::emu::Mpsse::new(Box::new(chip));
        let bus = I2cBus::init(&mut emu).unwrap();
        let mut e = Eeprom::new(bus, geo);
        let mut p = |_: u64, _: u64| true;
        assert!(e.present().unwrap());
        let before = e.read(&mut p).unwrap();
        let want: Vec<u8> = (0..geo.size as usize).map(crate::emu::pattern).collect();
        assert_eq!(before, want);
        let data: Vec<u8> = (0..geo.size).map(|i| (i * 7 + 3) as u8).collect();
        e.write(&data, &mut p).unwrap();
        assert_eq!(e.read(&mut p).unwrap(), data);
    }

    #[test]
    fn ddr4_spd_pages() {
        let g = EepromGeometry::from_name("TSE2004GB2B0@TDFN8-2X3").unwrap();
        assert_eq!((g.size, g.kind), (512, Kind::Ee1004));
        round_trip(crate::emu::I2cEeprom::ee1004(), g);
    }

    #[test]
    fn eeram_stores_after_writing() {
        let g = EepromGeometry::from_name("47L16@SOIC8").unwrap();
        assert_eq!((g.size, g.addr_bytes, g.kind), (2048, 2, Kind::Eeram));
        let mut emu = crate::emu::Mpsse::new(Box::new(crate::emu::I2cEeprom::eeram(2048)));
        let data: Vec<u8> = (0..2048u32).map(|i| (i * 5) as u8).collect();
        {
            let bus = I2cBus::init(&mut emu).unwrap();
            let mut e = Eeprom::new(bus, g);
            e.write(&data, &mut |_, _| true).unwrap();
            assert_eq!(e.read(&mut |_, _| true).unwrap(), data);
        }
        assert!(emu.events().iter().any(|m| m == "i2c: STORE"));
    }

    #[test]
    fn rtc_eeprom_at_fixed_address() {
        let g = EepromGeometry::from_name("MCP79410@SOIC8").unwrap();
        assert_eq!((g.size, g.dev), (128, 0xAE));
        round_trip(crate::emu::I2cEeprom::at_address(128, 0xAE), g);
    }

    #[test]
    fn special_names() {
        let size = |n: &str| EepromGeometry::from_name(n).map(|g| g.size);
        assert_eq!(size("SE97B@HWSON8"), Some(256));
        assert_eq!(size("PCF8594C-2@SOIC8"), Some(512));
        assert_eq!(size("PCF85116-3"), Some(2048));
        assert_eq!(size("AT30TSE758@MSOP8"), Some(1024));
        assert_eq!(size("FM31256(ISP)"), Some(32768));
        assert_eq!(size("FM31256@SOIC14"), None);
        assert_eq!(size("BRCB064GWZ-3"), Some(8192));
        assert_eq!(size("SFP+"), Some(512));
        assert_eq!(size("LE24CB1283@MFP8"), Some(16384));
        assert_eq!(size("LE24C0221"), Some(256));
        assert_eq!(size("KS24A2561"), Some(32768));
        assert_eq!(size("HT2201@SOT25"), Some(128));
        let isl = EepromGeometry::from_name("ISL12026@SOIC8").unwrap();
        assert_eq!((isl.size, isl.addr_bytes, isl.dev), (512, 2, 0xAE));
        assert_eq!(EepromGeometry::from_name("PCF8582C-2").unwrap().page, 1);
    }

    #[test]
    fn microchip_block_bit() {
        for (name, size, span) in [("24LC1025@SOIC8", 131072, 16), ("24AA515", 65536, 15)] {
            let chip = crate::emu::I2cEeprom::with_a2_block(size as usize, span);
            let mut emu = crate::emu::Mpsse::new(Box::new(chip));
            let bus = I2cBus::init(&mut emu).unwrap();
            let g = EepromGeometry::for_part(name, size);
            assert_eq!(g.block_shift, 3);
            let mut e = Eeprom::new(bus, g);
            let mut p = |_: u64, _: u64| true;
            let want: Vec<u8> = (0..size as usize).map(crate::emu::pattern).collect();
            assert_eq!(e.read(&mut p).unwrap(), want, "{name}");
        }
        assert_eq!(EepromGeometry::for_part("24LC1026", 131072).block_shift, 1);
    }

    #[test]
    fn addressing() {
        let g = EepromGeometry::for_size(2048);
        assert_eq!(g.device(0x512), 0xAA);
        assert_eq!(g.word(0x512), vec![0x12]);
        let g = EepromGeometry::for_size(128 * 1024);
        assert_eq!(g.device(0x1_2345), 0xA2);
        assert_eq!(g.word(0x1_2345), vec![0x23, 0x45]);
    }
}
