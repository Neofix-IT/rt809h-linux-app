//! ITE laptop embedded controllers (IT83xx/IT85xx/IT89xx/IT5xxx), programmed
//! in circuit through their SMBus debug port.
//!
//! The debug port is reached on the EC's SMBus 0 pins (SMCLK0/SMDAT0, on
//! most boards the battery bus) after a "special waveform": both lines
//! toggling as two square waves 90° apart. After that the EC answers three
//! extra I2C addresses:
//! - `0x5A`: select a debug register (one byte written)
//! - `0x35`: read or write the selected register (one byte)
//! - `0x79`: block read, every byte read is the selected register again
//!
//! Registers: `00`/`01` chip ID (the part number as BCD, `89 87` for an
//! IT8987), `02` chip version, `04..07` indirect address (low to high),
//! `08` indirect data.
//!
//! The internal flash sits behind an SPI-like "follow mode" window: with the
//! indirect address at `7FFF_FE00` a data write raises the flash chip select,
//! at `7FFF_FD00` it lowers it and clocks the byte out; reading the data
//! register clocks a byte in. The flash speaks a small SST-style command
//! set: `0B` fast read, `05` status, `06`/`04` write enable/disable, `D7`
//! 1 KiB sector erase, `AD` auto-increment word program.
//!
//! Lines (ISP contacts, 3.3 V): ADBUS0 = SMCLK, ADBUS1 = SMDAT out (through
//! 1 kΩ), ADBUS2 = SMDAT in. SMDAT is released by switching ADBUS1 to an
//! input; the board's SMBus pull-ups hold the lines high.

use std::time::{Duration, Instant};

use crate::i2c::Link;
use crate::spi::Progress;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItePart {
    pub name: &'static str,
    /// chip ID bytes; `None` for the generic entries, which take any part of
    /// the family in `series`
    pub id: Option<[u8; 2]>,
    /// high nibble of the first ID byte (8 for IT8xxx, 5 for IT5xxx)
    pub series: u8,
    pub size: u32,
}

const K: u32 = 1024;

pub static PARTS: &[ItePart] = &[
    ItePart {
        name: "IT8386E",
        id: Some([0x83, 0x86]),
        series: 8,
        size: 128 * K,
    },
    ItePart {
        name: "IT8586E",
        id: Some([0x85, 0x86]),
        series: 8,
        size: 128 * K,
    },
    ItePart {
        name: "IT8587E",
        id: Some([0x85, 0x87]),
        series: 8,
        size: 128 * K,
    },
    ItePart {
        name: "IT8987E",
        id: Some([0x89, 0x87]),
        series: 8,
        size: 128 * K,
    },
    ItePart {
        name: "IT8XXX_192KB(SMBUS)",
        id: None,
        series: 8,
        size: 192 * K,
    },
    ItePart {
        name: "IT8XXX_256KB(SMBUS)",
        id: None,
        series: 8,
        size: 256 * K,
    },
    ItePart {
        name: "IT5XXX(SMBUS)",
        id: None,
        series: 5,
        size: 128 * K,
    },
    ItePart {
        name: "IT5XXX_192KB(SMBUS)",
        id: None,
        series: 5,
        size: 192 * K,
    },
    ItePart {
        name: "IT5XXX_256KB(SMBUS)",
        id: None,
        series: 5,
        size: 256 * K,
    },
];

/// Part for a list name such as "IT8987E-BXA #ISP" (only the in-circuit
/// SMBus entries; keyboard-connector variants are not handled here).
pub fn find(name: &str) -> Option<&'static ItePart> {
    let n = name.trim();
    let base = n.strip_suffix("#ISP")?.trim_end();
    PARTS.iter().find(|p| {
        if p.id.is_some() {
            base.split('-').next() == Some(p.name)
        } else {
            base.eq_ignore_ascii_case(p.name)
        }
    })
}

// debug port I2C addresses (8-bit write form)
const DBG_CMD: u8 = 0x5A << 1;
const DBG_DATA: u8 = 0x35 << 1;
const DBG_BLOCK: u8 = 0x79 << 1;

// debug registers
const REG_CHIPID1: u8 = 0x00;
const REG_CHIPID2: u8 = 0x01;
const REG_CHIPVER: u8 = 0x02;
const REG_INDAR0: u8 = 0x04;
const REG_INDAR1: u8 = 0x05;
const REG_INDAR2: u8 = 0x06;
const REG_INDAR3: u8 = 0x07;
const REG_INDDR: u8 = 0x08;

// follow-mode window (INDAR1 selects chip select high or low)
const FOLLOW_CS_HIGH: u8 = 0xFE;
const FOLLOW_CS_LOW: u8 = 0xFD;

// flash commands
const FL_WRSR: u8 = 0x01;
const FL_WRDI: u8 = 0x04;
const FL_RDSR: u8 = 0x05;
const FL_WREN: u8 = 0x06;
const FL_FAST_READ: u8 = 0x0B;
const FL_EWSR: u8 = 0x50;
const FL_AAI_WORD: u8 = 0xAD;
const FL_SECTOR_ERASE: u8 = 0xD7;
const SR_BUSY: u8 = 0x01;

pub const SECTOR: u32 = 1024;
/// flash bytes per block read
const READ_CHUNK: u32 = 256;

// MPSSE pins and timing
const DIR_DRIVE: u8 = 0x03;
const DIR_RELEASE: u8 = 0x01;
const DIR_IDLE: u8 = 0x00;
/// 12 MHz / ((1 + 0x3B) * 2) = 100 kHz
const DIVISOR: [u8; 3] = [0x86, 0x3B, 0x00];

/// MPSSE commands for a batch of I2C transfers on the debug lines.
#[derive(Default)]
struct Cmd {
    buf: Vec<u8>,
    /// reply bytes the batch produces
    replies: usize,
}

impl Cmd {
    fn pins(&mut self, scl: bool, sda: bool, dir: u8, repeat: usize) {
        let v = scl as u8 | (sda as u8) << 1;
        for _ in 0..repeat {
            self.buf.extend_from_slice(&[0x80, v, dir]);
        }
    }

    fn start(&mut self) {
        self.pins(true, true, DIR_DRIVE, 4);
        self.pins(true, false, DIR_DRIVE, 8);
        self.pins(false, false, DIR_DRIVE, 4);
    }

    fn stop(&mut self) {
        self.pins(false, false, DIR_DRIVE, 2);
        self.pins(true, false, DIR_DRIVE, 4);
        self.pins(true, true, DIR_DRIVE, 8);
        self.pins(true, true, DIR_RELEASE, 1);
    }

    /// Send a byte and clock in the ACK (one reply byte, bit 0 set = NACK).
    fn byte(&mut self, b: u8) {
        self.pins(false, true, DIR_DRIVE, 1);
        self.buf.extend_from_slice(&[0x11, 0x00, 0x00, b]);
        self.pins(false, true, DIR_RELEASE, 3);
        self.buf.extend_from_slice(&[0x22, 0x00]);
        self.replies += 1;
    }

    /// Read a byte (one reply byte) and ACK it, or NACK the last one.
    fn read(&mut self, last: bool) {
        self.pins(false, true, DIR_RELEASE, 2);
        self.buf.extend_from_slice(&[0x24, 0x00, 0x00]);
        self.pins(false, last, DIR_DRIVE, 1);
        self.buf.extend_from_slice(&[0x8E, 0x00]);
        self.pins(false, true, DIR_RELEASE, 1);
        self.replies += 1;
    }

    fn write(&mut self, dev: u8, data: &[u8]) {
        self.start();
        self.byte(dev);
        for &b in data {
            self.byte(b);
        }
        self.stop();
    }

    fn read_n(&mut self, dev: u8, n: usize) {
        self.start();
        self.byte(dev | 1);
        for i in 0..n {
            self.read(i + 1 == n);
        }
        self.stop();
    }

    fn set_reg(&mut self, reg: u8, value: u8) {
        self.write(DBG_CMD, &[reg]);
        self.write(DBG_DATA, &[value]);
    }

    fn get_reg(&mut self, reg: u8) {
        self.write(DBG_CMD, &[reg]);
        self.read_n(DBG_DATA, 1);
    }

    /// Raise the flash chip select, end of a flash command.
    fn cs_high(&mut self) {
        self.set_reg(REG_INDAR1, FOLLOW_CS_HIGH);
        self.set_reg(REG_INDDR, 0x00);
    }

    /// Start a flash command: chip select high, then low with `op`.
    fn flash_op(&mut self, op: u8) {
        self.cs_high();
        self.set_reg(REG_INDAR1, FOLLOW_CS_LOW);
        self.set_reg(REG_INDDR, op);
    }

    /// Clock out more bytes of the current flash command.
    fn flash_out(&mut self, data: &[u8]) {
        for &b in data {
            self.set_reg(REG_INDDR, b);
        }
    }

    /// Special waveform: SMCLK and SMDAT as square waves 90° apart,
    /// `cycles` periods with every quarter held `hold` commands long.
    fn waveform(&mut self, cycles: usize, hold: usize) {
        for _ in 0..cycles {
            self.pins(false, false, DIR_DRIVE, hold);
            self.pins(true, false, DIR_DRIVE, hold);
            self.pins(true, true, DIR_DRIVE, hold);
            self.pins(false, true, DIR_DRIVE, hold);
        }
        self.pins(true, true, DIR_DRIVE, 16);
        self.pins(true, true, DIR_RELEASE, 1);
    }
}

/// Split the replies of a batch: ACK bytes per transfer, then data.
struct Replies {
    data: Vec<u8>,
    nack: bool,
}

pub struct Dbgr<'a> {
    link: &'a mut dyn Link,
    pub id: [u8; 2],
    pub version: u8,
}

/// Debug register reads only produce one data byte after three ACKs, and a
/// block read `n` bytes after one ACK; this decodes a batch of them in order.
fn decode(raw: &[u8], layout: &[Step]) -> Replies {
    let mut it = raw.iter();
    let mut data = Vec::new();
    let mut nack = false;
    for s in layout {
        match *s {
            Step::Ack => nack |= it.next().map_or(true, |a| a & 1 != 0),
            Step::Data => data.push(it.next().copied().unwrap_or(0xFF)),
        }
    }
    Replies { data, nack }
}

#[derive(Clone, Copy)]
enum Step {
    Ack,
    Data,
}

/// Reply layout of a register write, register read and block read.
fn layout_set() -> [Step; 4] {
    [Step::Ack; 4]
}

fn layout_get() -> [Step; 4] {
    [Step::Ack, Step::Ack, Step::Ack, Step::Data]
}

impl<'a> Dbgr<'a> {
    /// Open the debug port (FTDI in MPSSE mode on the ISP lines) and check
    /// the chip ID against `part`.
    pub fn enter(link: &'a mut dyn Link, part: &ItePart) -> Result<Self> {
        link.write(&DIVISOR)?;
        let mut d = Dbgr {
            link,
            id: [0xFF; 2],
            version: 0xFF,
        };
        let mut c = Cmd::default();
        c.pins(true, true, DIR_RELEASE, 4);
        d.link.write(&c.buf)?;

        // a few waveform speeds; the port opens on the first one the EC takes
        let mut seen = None;
        'tries: for hold in [8usize, 4, 16, 2] {
            for _ in 0..2 {
                let mut c = Cmd::default();
                c.waveform(2000 / hold.max(1) * 4, hold);
                d.link.write(&c.buf)?;
                std::thread::sleep(Duration::from_millis(2));
                if let Ok((id, ver)) = d.chip_id() {
                    if id != [0xFF, 0xFF] && id != [0, 0] {
                        seen = Some((id, ver));
                        break 'tries;
                    }
                }
            }
        }
        let Some((id, ver)) = seen else {
            return Err(Error::Chip(
                "The EC does not open its SMBus debug port. Check SMCLK/SMDAT, GND and that \
                 the board is powered (charger in, EC on standby power)."
                    .into(),
            ));
        };
        d.id = id;
        d.version = ver;
        let ok = match part.id {
            Some(want) => id == want,
            None => id[0] >> 4 == part.series,
        };
        if !ok {
            return Err(Error::Chip(format!(
                "EC reports chip ID {:02X}{:02X} (version {ver:02X}), not {}",
                id[0], id[1], part.name
            )));
        }
        d.follow_mode(true)?;
        Ok(d)
    }

    /// Run a batch and decode its replies.
    fn run(&mut self, mut c: Cmd, layout: &[Step]) -> Result<Replies> {
        debug_assert_eq!(c.replies, layout.len());
        c.buf.push(0x87);
        self.link.write(&c.buf)?;
        let raw = self.link.read_exact(c.replies)?;
        Ok(decode(&raw, layout))
    }

    fn chip_id(&mut self) -> Result<([u8; 2], u8)> {
        let mut c = Cmd::default();
        let mut l = Vec::new();
        for r in [REG_CHIPID1, REG_CHIPID2, REG_CHIPVER] {
            c.get_reg(r);
            l.extend(layout_get());
        }
        let r = self.run(c, &l)?;
        if r.nack {
            return Err(Error::Chip("no answer on the debug port".into()));
        }
        Ok(([r.data[0], r.data[1]], r.data[2]))
    }

    /// Point the indirect window at the flash (or away from it).
    fn follow_mode(&mut self, on: bool) -> Result<()> {
        let mut c = Cmd::default();
        let mut l = Vec::new();
        let regs: &[(u8, u8)] = if on {
            &[
                (REG_INDAR3, 0x7F),
                (REG_INDAR2, 0xFF),
                (REG_INDAR1, FOLLOW_CS_HIGH),
                (REG_INDAR0, 0x00),
                (REG_INDDR, 0x00),
            ]
        } else {
            &[(REG_INDAR3, 0x00), (REG_INDAR2, 0x00)]
        };
        for &(r, v) in regs {
            c.set_reg(r, v);
            l.extend(layout_set());
        }
        let r = self.run(c, &l)?;
        if r.nack {
            return Err(Error::Protocol("debug port stopped answering".into()));
        }
        Ok(())
    }

    /// Send a batch of register writes only and check every ACK.
    fn send(&mut self, c: Cmd) -> Result<()> {
        let l = vec![Step::Ack; c.replies];
        let r = self.run(c, &l)?;
        if r.nack {
            return Err(Error::Protocol("debug port stopped answering".into()));
        }
        Ok(())
    }

    fn status(&mut self) -> Result<u8> {
        let mut c = Cmd::default();
        c.flash_op(FL_RDSR);
        let mut l = vec![Step::Ack; c.replies];
        c.get_reg(REG_INDDR);
        l.extend(layout_get());
        let r = self.run(c, &l)?;
        if r.nack {
            return Err(Error::Protocol("debug port stopped answering".into()));
        }
        Ok(r.data[0])
    }

    fn wait_idle(&mut self, max: Duration) -> Result<()> {
        let start = Instant::now();
        while self.status()? & SR_BUSY != 0 {
            if start.elapsed() > max {
                return Err(Error::Timeout("the EC flash stays busy".into()));
            }
        }
        Ok(())
    }

    /// Clear the flash's block protection bits.
    fn unprotect(&mut self) -> Result<()> {
        let mut c = Cmd::default();
        c.flash_op(FL_WREN);
        c.flash_op(FL_EWSR);
        c.flash_op(FL_WRSR);
        c.flash_out(&[0x00]);
        c.cs_high();
        self.send(c)?;
        self.wait_idle(Duration::from_millis(100))
    }

    /// Read `n` bytes from `addr`.
    fn read_chunk(&mut self, addr: u32, n: u32) -> Result<Vec<u8>> {
        let mut c = Cmd::default();
        c.flash_op(FL_FAST_READ);
        c.flash_out(&[(addr >> 16) as u8, (addr >> 8) as u8, addr as u8, 0x00]);
        c.write(DBG_CMD, &[REG_INDDR]);
        let mut l = vec![Step::Ack; c.replies];
        c.read_n(DBG_BLOCK, n as usize);
        l.push(Step::Ack);
        l.extend(std::iter::repeat(Step::Data).take(n as usize));
        c.cs_high();
        l.extend(std::iter::repeat(Step::Ack).take(c.replies - l.len()));
        let r = self.run(c, &l)?;
        if r.nack {
            return Err(Error::Protocol(format!(
                "debug port stopped answering at 0x{addr:X}"
            )));
        }
        Ok(r.data)
    }

    /// Read the whole flash.
    pub fn read_flash(&mut self, part: &ItePart, progress: Progress) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(part.size as usize);
        let mut a = 0;
        while a < part.size {
            let n = READ_CHUNK.min(part.size - a);
            out.extend(self.read_chunk(a, n)?);
            a += n;
            if !progress(a as u64, part.size as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(out)
    }

    /// Erase the 1 KiB sector at `addr`.
    pub fn erase_sector(&mut self, addr: u32) -> Result<()> {
        let mut c = Cmd::default();
        c.flash_op(FL_WREN);
        c.flash_op(FL_SECTOR_ERASE);
        c.flash_out(&[(addr >> 16) as u8, (addr >> 8) as u8, addr as u8]);
        c.cs_high();
        self.send(c)?;
        self.wait_idle(Duration::from_millis(500))
    }

    /// Program one erased sector with auto-increment word writes.
    fn program_sector(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        let mut c = Cmd::default();
        c.flash_op(FL_WREN);
        for (i, w) in data.chunks(2).enumerate() {
            let w = [w[0], w.get(1).copied().unwrap_or(0xFF)];
            c.flash_op(FL_AAI_WORD);
            if i == 0 {
                c.flash_out(&[(addr >> 16) as u8, (addr >> 8) as u8, addr as u8]);
            }
            c.flash_out(&w);
        }
        c.flash_op(FL_WRDI);
        c.cs_high();
        self.send(c)?;
        self.wait_idle(Duration::from_millis(100))
    }

    /// Erase every sector that is not blank.
    pub fn erase(&mut self, part: &ItePart, progress: Progress) -> Result<()> {
        self.unprotect()?;
        let cur = self.read_flash(part, &mut |_, _| true)?;
        for (i, s) in cur.chunks(SECTOR as usize).enumerate() {
            if s.iter().any(|&b| b != 0xFF) {
                self.erase_sector(i as u32 * SECTOR)?;
            }
            if !progress(((i + 1) as u32 * SECTOR) as u64, part.size as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(())
    }

    /// Write `data` from address 0: only sectors that change are erased and
    /// programmed.
    pub fn write_flash(&mut self, part: &ItePart, data: &[u8], progress: Progress) -> Result<()> {
        if data.len() as u32 > part.size {
            return Err(Error::Chip(format!(
                "image is {} bytes, {} holds {}",
                data.len(),
                part.name,
                part.size
            )));
        }
        self.unprotect()?;
        let cur = self.read_flash(part, &mut |_, _| true)?;
        let sector = SECTOR as usize;
        for (i, want) in data.chunks(sector).enumerate() {
            let base = i * sector;
            let have = &cur[base..base + want.len()];
            if want != have {
                if have.iter().any(|&b| b != 0xFF) {
                    self.erase_sector(base as u32)?;
                }
                if want.iter().any(|&b| b != 0xFF) {
                    self.program_sector(base as u32, want)?;
                }
            }
            if !progress((base + want.len()) as u64, data.len() as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(())
    }

    /// Close the flash window and let go of the lines.
    pub fn leave(mut self) -> Result<()> {
        let r = self.follow_mode(false);
        let mut c = Cmd::default();
        c.pins(true, true, DIR_IDLE, 1);
        self.link.write(&c.buf)?;
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::{Chip, Mpsse};

    #[test]
    fn finds_parts() {
        assert_eq!(find("IT8987E-BXA #ISP").unwrap().name, "IT8987E");
        assert_eq!(find("IT8587E-EXA #ISP").unwrap().id, Some([0x85, 0x87]));
        assert_eq!(find("IT8XXX_256KB(SMBUS) #ISP").unwrap().size, 256 * K);
        assert_eq!(find("IT5XXX(SMBUS) #ISP").unwrap().series, 5);
        assert!(find("IT8987E(KBS)").is_none());
        assert!(find("KB9548 #ISP").is_none());
    }

    /// Software EC: the debug port behind the special waveform, a follow
    /// mode window and an SST-style flash.
    struct Ec {
        // I2C slave state
        scl: bool,
        sda: bool,
        rx_bits: u8,
        sr: u8,
        dev: Option<u8>,
        tx: Option<u8>,
        tx_bits: u8,
        state: St,
        drive_low: bool,
        // waveform detection
        open: bool,
        quarters: u32,
        last: (bool, bool),
        // debug port
        reg: u8,
        regs: [u8; 16],
        // flash
        flash: Vec<u8>,
        cs_low: bool,
        fcmd: Vec<u8>,
        wel: bool,
        aai: Option<u32>,
        read_ptr: Option<u32>,
    }

    #[derive(PartialEq, Clone, Copy)]
    enum St {
        Idle,
        Rx,
        AckOut,
        Tx,
        AckIn,
    }

    impl Ec {
        fn new(size: usize) -> Self {
            let mut regs = [0u8; 16];
            regs[0] = 0x89;
            regs[1] = 0x87;
            regs[2] = 0x02;
            Ec {
                scl: true,
                sda: true,
                rx_bits: 0,
                sr: 0,
                dev: None,
                tx: None,
                tx_bits: 0,
                state: St::Idle,
                drive_low: false,
                open: false,
                quarters: 0,
                last: (true, true),
                reg: 0,
                regs,
                flash: (0..size).map(crate::emu::pattern).collect(),
                cs_low: false,
                fcmd: Vec::new(),
                wel: false,
                aai: None,
                read_ptr: None,
            }
        }

        fn window(&self) -> u32 {
            u32::from_le_bytes([self.regs[4], self.regs[5], self.regs[6], self.regs[7]])
        }

        fn flash_byte_out(&mut self, b: u8) {
            if !self.cs_low {
                self.cs_low = true;
                self.fcmd.clear();
            }
            self.fcmd.push(b);
            let addr = |f: &[u8]| u32::from_be_bytes([0, f[1], f[2], f[3]]);
            match self.fcmd[0] {
                FL_FAST_READ if self.fcmd.len() == 5 => self.read_ptr = Some(addr(&self.fcmd)),
                FL_AAI_WORD if self.wel => {
                    let start = if self.aai.is_none() { 6 } else { 3 };
                    if self.fcmd.len() == start {
                        let a = match self.aai {
                            None => addr(&self.fcmd),
                            Some(a) => a,
                        };
                        let n = self.fcmd.len();
                        let len = self.flash.len();
                        self.flash[a as usize % len] &= self.fcmd[n - 2];
                        self.flash[(a + 1) as usize % len] &= self.fcmd[n - 1];
                        self.aai = Some(a + 2);
                    }
                }
                _ => {}
            }
        }

        fn flash_cs_high(&mut self) {
            if self.cs_low {
                let f = std::mem::take(&mut self.fcmd);
                match f.first() {
                    Some(&FL_WREN) => self.wel = true,
                    Some(&FL_WRDI) => {
                        self.wel = false;
                        self.aai = None;
                    }
                    Some(&FL_SECTOR_ERASE) if self.wel && f.len() == 4 => {
                        let a = u32::from_be_bytes([0, f[1], f[2], f[3]]) & !(SECTOR - 1);
                        for x in &mut self.flash[a as usize..(a + SECTOR) as usize] {
                            *x = 0xFF;
                        }
                        self.wel = false;
                    }
                    _ => {}
                }
            }
            self.cs_low = false;
            self.read_ptr = None;
        }

        fn data_read(&mut self) -> u8 {
            if self.reg == REG_INDDR && self.window() >> 8 == 0x7FFF_FD {
                if let Some(p) = self.read_ptr {
                    self.read_ptr = Some(p + 1);
                    return self.flash[p as usize % self.flash.len()];
                }
                if self.fcmd.first() == Some(&FL_RDSR) {
                    return 0;
                }
                return 0xFF;
            }
            self.regs[self.reg as usize & 15]
        }

        fn byte_in(&mut self, b: u8) -> bool {
            let Some(dev) = self.dev else {
                let ok = self.open && matches!(b & 0xFE, DBG_CMD | DBG_DATA | DBG_BLOCK);
                if ok {
                    self.dev = Some(b);
                }
                return ok;
            };
            match dev {
                DBG_CMD => self.reg = b,
                DBG_DATA => {
                    let r = self.reg as usize & 15;
                    self.regs[r] = b;
                    if self.reg == REG_INDDR {
                        match self.window() >> 8 {
                            0x7FFF_FE => self.flash_cs_high(),
                            0x7FFF_FD => self.flash_byte_out(b),
                            _ => {}
                        }
                    }
                }
                _ => return false,
            }
            true
        }
    }

    impl Chip for Ec {
        fn step(&mut self, level: u8, dir: u8) -> bool {
            let scl = if dir & 1 != 0 { level & 1 != 0 } else { true };
            let host_sda = if dir & 2 != 0 { level & 2 != 0 } else { true };
            let sda = host_sda && !self.drive_low;
            if !self.open {
                // count quarter steps of the quadrature pattern
                if (scl, host_sda) != self.last {
                    let next = match self.last {
                        (false, false) => (true, false),
                        (true, false) => (true, true),
                        (true, true) => (false, true),
                        (false, true) => (false, false),
                    };
                    self.quarters = if (scl, host_sda) == next {
                        self.quarters + 1
                    } else {
                        0
                    };
                    self.last = (scl, host_sda);
                    if self.quarters >= 400 {
                        self.open = true;
                    }
                }
                self.scl = scl;
                self.sda = sda;
                return sda;
            }
            if scl && self.scl && sda != self.sda {
                if !sda {
                    self.state = St::Rx;
                    self.rx_bits = 0;
                    self.sr = 0;
                    self.dev = None;
                } else {
                    self.state = St::Idle;
                }
                self.drive_low = false;
            } else if scl && !self.scl {
                match self.state {
                    St::Rx => {
                        self.sr = self.sr << 1 | sda as u8;
                        self.rx_bits += 1;
                    }
                    St::AckIn if sda => self.state = St::Idle,
                    _ => {}
                }
            } else if !scl && self.scl {
                match self.state {
                    St::Rx if self.rx_bits == 8 => {
                        let ack = self.byte_in(self.sr);
                        self.drive_low = ack;
                        self.state = if ack { St::AckOut } else { St::Idle };
                    }
                    St::AckOut => {
                        self.rx_bits = 0;
                        self.sr = 0;
                        if self.dev.is_some_and(|d| d & 1 != 0) {
                            let b = self.data_read();
                            self.tx = Some(b);
                            self.drive_low = b & 0x80 == 0;
                            self.tx_bits = 1;
                            self.state = St::Tx;
                        } else {
                            self.drive_low = false;
                            self.state = St::Rx;
                        }
                    }
                    St::Tx => {
                        if self.tx_bits == 8 {
                            self.drive_low = false;
                            self.state = St::AckIn;
                        } else {
                            let b = self.tx.unwrap_or(0xFF);
                            self.drive_low = b & (0x80 >> self.tx_bits) == 0;
                            self.tx_bits += 1;
                        }
                    }
                    St::AckIn => {
                        let b = self.data_read();
                        self.tx = Some(b);
                        self.drive_low = b & 0x80 == 0;
                        self.tx_bits = 1;
                        self.state = St::Tx;
                    }
                    _ => {}
                }
            }
            self.scl = scl;
            self.sda = host_sda && !self.drive_low;
            self.sda
        }

        fn describe(&self) -> String {
            "ITE EC debug port".into()
        }
    }

    #[test]
    fn emulated_ec_roundtrip() {
        let part = ItePart {
            name: "IT8987E",
            id: Some([0x89, 0x87]),
            series: 8,
            size: 8 * SECTOR,
        };
        let mut emu = Mpsse::new(Box::new(Ec::new(part.size as usize)));
        let mut d = Dbgr::enter(&mut emu, &part).unwrap();
        assert_eq!(d.id, [0x89, 0x87]);
        let mut p = |_: u64, _: u64| true;
        let got = d.read_flash(&part, &mut p).unwrap();
        let want: Vec<u8> = (0..part.size as usize).map(crate::emu::pattern).collect();
        assert_eq!(got, want);
        let mut data = want.clone();
        for b in &mut data[1500..2600] {
            *b = b.wrapping_add(0x33);
        }
        d.write_flash(&part, &data, &mut p).unwrap();
        assert_eq!(d.read_flash(&part, &mut p).unwrap(), data);
        d.erase(&part, &mut p).unwrap();
        assert!(d
            .read_flash(&part, &mut p)
            .unwrap()
            .iter()
            .all(|&b| b == 0xFF));
        d.leave().unwrap();
    }

    #[test]
    fn wrong_chip_is_refused() {
        let part = find("IT8586E #ISP").unwrap();
        let mut emu = Mpsse::new(Box::new(Ec::new(1024)));
        let e = Dbgr::enter(&mut emu, part).err().unwrap().to_string();
        assert!(e.contains("8987"), "{e}");
    }
}
