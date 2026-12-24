//! One-time-programmable areas of 25-series flash, from the device
//! datasheets. Three schemes are in use:
//!
//! - security registers (GigaDevice and others): read with `48h` (address,
//!   one dummy byte), programmed with `42h`, erased with `44h`; the
//!   registers follow each other from address 0, as the vendor software
//!   reads them.
//! - EON: `3Ah` enters OTP mode, which maps the OTP sector over the start
//!   of the last 4 KiB sector; plain read, page program and sector erase
//!   then reach it, and `04h` (write disable) leaves the mode.
//! - Macronix: `B1h` enters the secured OTP area at address 0, `C1h`
//!   leaves it. It cannot be erased.
//!
//! Like the vendor software, the buffer holds the main array followed by
//! the OTP area. OTP writes only touch the units (register or sector) whose
//! content differs, erasing them first where bits have to go back to 1.
//! Lock bits are never set.

use std::time::{Duration, Instant};

use crate::chips::Chip;
use crate::spi::{Flash, Progress, SpiBus};
use crate::{Error, Result};

const READ_SR: u8 = 0x05;
const WREN: u8 = 0x06;
const WRDI: u8 = 0x04;
const READ: u8 = 0x03;
const PROGRAM: u8 = 0x02;
const SECTOR_ERASE: u8 = 0x20;
const SEC_READ: u8 = 0x48;
const SEC_PROGRAM: u8 = 0x42;
const SEC_ERASE: u8 = 0x44;
const EON_OTP: u8 = 0x3A;
const MX_ENTER: u8 = 0xB1;
const MX_EXIT: u8 = 0xC1;
const PAGE: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Registers { count: u8, size: u16 },
    Eon { size: u16 },
    Macronix { size: u16 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtpPart {
    pub style: Style,
    /// the flash itself (ID, main array size, supply)
    pub chip: Chip,
}

impl Style {
    /// The scheme of a vendor list entry such as `GD25Q16C(4*256B OTP)` on
    /// `ALGO_SPI_1_OTP_WB`.
    pub fn from_name(name: &str, algo: &str) -> Option<Self> {
        let u = name.to_ascii_uppercase();
        let spec = u.split('(').find_map(|p| p.split_once("OTP)"))?.0.trim();
        let (count, unit) = match spec.split_once('*') {
            Some((n, rest)) => (n.trim().parse::<u8>().ok()?, rest),
            None => (1, spec),
        };
        let unit = unit.replace(' ', "");
        // "1024KB" in a few entries means bytes, as the datasheets give it
        let bytes = if let Some(n) = unit.strip_suffix("KB") {
            n.parse::<u16>().ok()?
        } else if let Some(n) = unit.strip_suffix("KBIT") {
            n.parse::<u16>().ok()? * 128
        } else if let Some(n) = unit.strip_suffix("BIT") {
            n.parse::<u16>().ok()? / 8
        } else {
            unit.strip_suffix('B')?.parse::<u16>().ok()?
        };
        let style = if algo.ends_with("_OTP_WB") {
            Style::Registers { count, size: bytes }
        } else if algo.ends_with("_OTP_EN") && count == 1 {
            Style::Eon { size: bytes }
        } else if algo.ends_with("_OTP_MX") && count == 1 {
            Style::Macronix { size: bytes }
        } else {
            return None;
        };
        style.valid().then_some(style)
    }

    fn valid(&self) -> bool {
        match *self {
            Style::Registers {
                count: 4,
                size: 256,
            } => true,
            Style::Registers { count: 1..=3, size } => matches!(size, 256 | 512 | 1024),
            Style::Eon { size } => (64..=4096).contains(&size),
            Style::Macronix { size } => (16..=4096).contains(&size),
            _ => false,
        }
    }

    pub fn size(&self) -> u32 {
        match *self {
            Style::Registers { count, size } => count as u32 * size as u32,
            Style::Eon { size } | Style::Macronix { size } => size as u32,
        }
    }

    /// Erase/program units as (chip address, length).
    fn units(&self, flash_size: u32) -> Vec<(u32, u32)> {
        match *self {
            Style::Registers { count, size } => (0..count as u32)
                .map(|r| (r * size as u32, size as u32))
                .collect(),
            Style::Eon { size } => vec![(flash_size.saturating_sub(4096), size as u32)],
            Style::Macronix { size } => vec![(0, size as u32)],
        }
    }
}

impl OtpPart {
    /// Buffer size: main array plus OTP area.
    pub fn size(&self) -> u32 {
        self.chip.size + self.style.size()
    }

    pub fn description(&self) -> String {
        match self.style {
            Style::Registers { count, size } => {
                format!("{count} security registers of {size} bytes")
            }
            Style::Eon { size } => format!("{size}-byte OTP sector"),
            Style::Macronix { size } => format!("{size}-byte secured OTP area"),
        }
    }
}

pub struct SpiOtp<'a> {
    flash: Flash<'a>,
    part: OtpPart,
}

fn addr3(a: u32) -> [u8; 3] {
    [(a >> 16) as u8, (a >> 8) as u8, a as u8]
}

impl<'a> SpiOtp<'a> {
    pub fn new(bus: SpiBus<'a>, part: OtpPart) -> Result<Self> {
        let flash = Flash::new(bus, part.chip.geometry())?;
        Ok(SpiOtp { flash, part })
    }

    /// Main array first (in four-byte mode on large parts), then the OTP
    /// area with three address bytes.
    pub fn read(&mut self, progress: Progress) -> Result<Vec<u8>> {
        let main = self.part.chip.size;
        let total = self.part.size() as u64;
        let mut out = self.flash.read(0, main, &mut |d, _| progress(d, total))?;
        self.flash.finish()?;
        out.extend(self.otp_read(&mut |d, _| progress(main as u64 + d, total))?);
        Ok(out)
    }

    /// Erase, program the main array, then bring the OTP area up to date.
    pub fn write(&mut self, data: &[u8], progress: Progress) -> Result<()> {
        let main = self.part.chip.size as usize;
        let total = self.part.size() as u64;
        let mut want = data.to_vec();
        want.resize(total as usize, 0xFF);
        self.flash.erase_chip(&mut |_, _| true)?;
        self.flash
            .program(0, &want[..main], &mut |d, _| progress(d, total))?;
        self.flash.finish()?;
        self.otp_write(&want[main..], &mut |d, _| progress(main as u64 + d, total))
    }

    /// Erase the main array and the OTP area.
    pub fn erase(&mut self, progress: Progress) -> Result<()> {
        self.flash.erase_chip(&mut |_, _| true)?;
        self.flash.finish()?;
        self.otp_erase(progress)
    }

    fn wait(&mut self, limit: Duration) -> Result<()> {
        let t = Instant::now();
        loop {
            if self.flash.bus.transfer(&[READ_SR], 1)?[0] & 1 == 0 {
                return Ok(());
            }
            if t.elapsed() > limit {
                return Err(Error::Timeout("OTP area stays busy".into()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn enter(&mut self) -> Result<()> {
        match self.part.style {
            Style::Eon { .. } => self.flash.bus.transfer(&[EON_OTP], 0).map(drop),
            Style::Macronix { .. } => self.flash.bus.transfer(&[MX_ENTER], 0).map(drop),
            Style::Registers { .. } => Ok(()),
        }
    }

    fn leave(&mut self) -> Result<()> {
        match self.part.style {
            Style::Eon { .. } => self.flash.bus.transfer(&[WRDI], 0).map(drop),
            Style::Macronix { .. } => self.flash.bus.transfer(&[MX_EXIT], 0).map(drop),
            Style::Registers { .. } => Ok(()),
        }
    }

    /// Run `f` inside the OTP mode of EON/Macronix parts, always leaving it.
    fn in_mode<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.enter()?;
        let r = f(self);
        let left = self.leave();
        let v = r?;
        left?;
        Ok(v)
    }

    fn read_unit(&mut self, addr: u32, len: u32) -> Result<Vec<u8>> {
        let a = addr3(addr);
        match self.part.style {
            Style::Registers { .. } => self
                .flash
                .bus
                .transfer(&[SEC_READ, a[0], a[1], a[2], 0], len as usize),
            _ => self
                .flash
                .bus
                .transfer(&[READ, a[0], a[1], a[2]], len as usize),
        }
    }

    fn otp_read(&mut self, progress: Progress) -> Result<Vec<u8>> {
        let units = self.part.style.units(self.part.chip.size);
        let total = self.part.style.size() as u64;
        self.in_mode(|o| {
            let mut out = Vec::with_capacity(total as usize);
            for (addr, len) in units {
                out.extend(o.read_unit(addr, len)?);
                if !progress(out.len() as u64, total) {
                    return Err(Error::Cancelled);
                }
            }
            Ok(out)
        })
    }

    fn erase_unit(&mut self, addr: u32) -> Result<()> {
        let a = addr3(addr);
        let cmd = match self.part.style {
            Style::Registers { .. } => SEC_ERASE,
            Style::Eon { .. } => SECTOR_ERASE,
            Style::Macronix { .. } => {
                return Err(Error::Chip(
                    "The secured OTP area of Macronix parts cannot be erased".into(),
                ))
            }
        };
        self.flash.bus.transfer(&[WREN], 0)?;
        self.flash.bus.transfer(&[cmd, a[0], a[1], a[2]], 0)?;
        self.wait(Duration::from_millis(1000))
    }

    fn program_unit(&mut self, addr: u32, data: &[u8]) -> Result<()> {
        let cmd = match self.part.style {
            Style::Registers { .. } => SEC_PROGRAM,
            _ => PROGRAM,
        };
        for (i, page) in data.chunks(PAGE).enumerate() {
            if page.iter().all(|&b| b == 0xFF) {
                continue;
            }
            let a = addr3(addr + (i * PAGE) as u32);
            let mut frame = vec![cmd, a[0], a[1], a[2]];
            frame.extend_from_slice(page);
            self.flash.bus.transfer(&[WREN], 0)?;
            self.flash.bus.transfer(&frame, 0)?;
            self.wait(Duration::from_millis(50))?;
        }
        Ok(())
    }

    /// Erase every unit (security registers, EON sector).
    fn otp_erase(&mut self, progress: Progress) -> Result<()> {
        let units = self.part.style.units(self.part.chip.size);
        let n = units.len() as u64;
        self.in_mode(|o| {
            for (i, (addr, _)) in units.into_iter().enumerate() {
                o.erase_unit(addr)?;
                if !progress(i as u64 + 1, n) {
                    return Err(Error::Cancelled);
                }
            }
            Ok(())
        })
    }

    /// Make the OTP area equal to `data` (shorter data is padded with 0xFF).
    fn otp_write(&mut self, data: &[u8], progress: Progress) -> Result<()> {
        let units = self.part.style.units(self.part.chip.size);
        let total = self.part.style.size() as u64;
        let mut want = data.to_vec();
        want.resize(total as usize, 0xFF);
        self.in_mode(|o| {
            let mut at = 0usize;
            for (addr, len) in units {
                let len = len as usize;
                let new = &want[at..at + len];
                let cur = o.read_unit(addr, len as u32)?;
                if cur != new {
                    let mut base = cur;
                    if base.iter().zip(new).any(|(&c, &w)| c & w != w) {
                        o.erase_unit(addr)?;
                        base = vec![0xFF; len];
                    }
                    // program only the pages that change
                    let mut page = new.to_vec();
                    for (p, (b, n)) in page
                        .chunks_mut(PAGE)
                        .zip(base.chunks(PAGE).zip(new.chunks(PAGE)))
                    {
                        if b == n {
                            p.fill(0xFF);
                        }
                    }
                    o.program_unit(addr, &page)?;
                }
                at += len;
                if !progress(at as u64, total) {
                    return Err(Error::Cancelled);
                }
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::{Mpsse, SpiFlash};

    #[test]
    fn styles_from_names() {
        let s = |n, a| Style::from_name(n, a);
        assert_eq!(
            s("GD25Q16C(4*256B OTP)(X4)@SOP8-200", "ALGO_SPI_1_OTP_WB"),
            Some(Style::Registers {
                count: 4,
                size: 256
            })
        );
        assert_eq!(
            s("GD25LQ16C(3*512B OTP)", "ALGO_SPI_1_OTP_WB"),
            Some(Style::Registers {
                count: 3,
                size: 512
            })
        );
        assert_eq!(
            s("GD25Q32C(3*1024KB OTP)", "ALGO_SPI_1_OTP_WB"),
            Some(Style::Registers {
                count: 3,
                size: 1024
            })
        );
        assert_eq!(
            s("GD25LR256F(3*1024B OTP)@SOP8", "ALGO_SPI_4_OTP_WB"),
            Some(Style::Registers {
                count: 3,
                size: 1024
            })
        );
        assert_eq!(
            s("EN25F16(512B OTP)@SOP8", "ALGO_SPI_1_OTP_EN"),
            Some(Style::Eon { size: 512 })
        );
        assert_eq!(
            s("EN25T80(2K BIT OTP)", "ALGO_SPI_1_OTP_EN"),
            Some(Style::Eon { size: 256 })
        );
        assert_eq!(
            s("MX25L6408E(512 BIT OTP)", "ALGO_SPI_1_OTP_MX"),
            Some(Style::Macronix { size: 64 })
        );
        assert_eq!(s("W25Q16JV@SOIC8", "25_1"), None);
    }

    fn run(style: Style, flash: usize) {
        let chip = Chip {
            vendor: "test",
            name: "test",
            id: 0xC84015,
            size: flash as u32,
            voltage: crate::Voltage::V3_3,
            family: crate::chips::Family::Standard,
        };
        let part = OtpPart { style, chip };
        let mut emu = Mpsse::new(Box::new(
            SpiFlash::new(flash, [0xC8, 0x40, 0x15]).with_otp(style, flash),
        ));
        let mut p = |_: u64, _: u64| true;
        let otp = style.size() as usize;
        let bus = SpiBus::on_link(&mut emu, 1_000_000).unwrap();
        let mut o = SpiOtp::new(bus, part).unwrap();
        let first = o.read(&mut p).unwrap();
        assert_eq!(
            first[..flash],
            (0..flash).map(crate::emu::pattern).collect::<Vec<u8>>()[..]
        );
        assert!(first[flash..].iter().all(|&b| b == 0xFF));
        assert_eq!(first.len(), flash + otp);
        let data: Vec<u8> = (0..flash + otp).map(|i| (i * 7 + 3) as u8).collect();
        o.write(&data, &mut p).unwrap();
        assert_eq!(o.read(&mut p).unwrap(), data);
        // rewriting with 0→1 changes erases first where the part allows
        let data2: Vec<u8> = (0..flash + otp).map(|i| (i * 5 + 1) as u8).collect();
        let r = o.write(&data2, &mut p);
        if let Style::Macronix { .. } = style {
            assert!(r.is_err());
        } else {
            r.unwrap();
            assert_eq!(o.read(&mut p).unwrap(), data2);
            o.erase(&mut p).unwrap();
            assert!(o.read(&mut p).unwrap().iter().all(|&b| b == 0xFF));
        }
    }

    #[test]
    fn security_registers() {
        run(
            Style::Registers {
                count: 4,
                size: 256,
            },
            1 << 16,
        );
        run(
            Style::Registers {
                count: 3,
                size: 512,
            },
            1 << 16,
        );
        run(
            Style::Registers {
                count: 3,
                size: 1024,
            },
            1 << 16,
        );
    }

    #[test]
    fn eon_otp_sector() {
        run(Style::Eon { size: 512 }, 1 << 16);
    }

    #[test]
    fn macronix_secured_otp() {
        run(Style::Macronix { size: 64 }, 1 << 16);
    }
}
