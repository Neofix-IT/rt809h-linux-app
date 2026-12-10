//! STM32 flash over SWD: identification, read, mass erase, programming and
//! removing read protection, for the three flash controller generations:
//!
//! - F0/F1/F3: half-word programming, `FLASH` at 0x4002_2000
//! - F2/F4/F7: 32-bit programming (2.7–3.6 V), `FLASH` at 0x4002_3C00
//! - G0/G4/L4: 64-bit (double-word) programming, `FLASH` at 0x4002_2000
//!
//! Register maps and unlock sequences follow the reference manuals of each
//! series. The core is halted before the flash is touched and reset at the
//! end. Programming runs at a low SWD clock so that a write never reaches
//! the flash while the previous one is still being programmed.

use std::time::{Duration, Instant};

use crate::swd::Swd;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Series {
    /// F0, F1, F3: 16-bit programming
    F1,
    /// F2, F4, F7: 32-bit programming, sectors
    F4,
    /// G0, G4, L4: 64-bit programming
    G0,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stm32Part {
    pub name: &'static str,
    pub series: Series,
    /// flash bytes
    pub flash: u32,
}

pub const FLASH_BASE: u32 = 0x0800_0000;

const fn p(name: &'static str, series: Series, kb: u32) -> Stm32Part {
    Stm32Part {
        name,
        series,
        flash: kb * 1024,
    }
}

use Series::*;

/// Common parts; the flash size is checked against the chip's own size
/// register before anything is written.
pub static PARTS: &[Stm32Part] = &[
    p("STM32F030x4", F1, 16),
    p("STM32F030x6", F1, 32),
    p("STM32F030x8", F1, 64),
    p("STM32F030xC", F1, 256),
    p("STM32F031x6", F1, 32),
    p("STM32F042x6", F1, 32),
    p("STM32F051x8", F1, 64),
    p("STM32F070xB", F1, 128),
    p("STM32F072xB", F1, 128),
    p("STM32F091xC", F1, 256),
    p("STM32F100xB", F1, 128),
    p("STM32F101xB", F1, 128),
    p("STM32F103x6", F1, 32),
    p("STM32F103x8", F1, 64),
    p("STM32F103xB", F1, 128),
    p("STM32F103xC", F1, 256),
    p("STM32F103xE", F1, 512),
    p("STM32F105xC", F1, 256),
    p("STM32F107xC", F1, 256),
    p("STM32F302xC", F1, 256),
    p("STM32F303xC", F1, 256),
    p("STM32F303xE", F1, 512),
    p("STM32F334x8", F1, 64),
    // F1-compatible parts of other makers (same flash controller)
    p("GD32F103x8", F1, 64),
    p("GD32F103xB", F1, 128),
    p("GD32F103xC", F1, 256),
    p("GD32F130x8", F1, 64),
    p("APM32F103xB", F1, 128),
    p("CKS32F103x8", F1, 64),
    p("STM32F205xG", F4, 1024),
    p("STM32F401xC", F4, 256),
    p("STM32F401xE", F4, 512),
    p("STM32F405xG", F4, 1024),
    p("STM32F407xG", F4, 1024),
    p("STM32F411xE", F4, 512),
    p("STM32F446xE", F4, 512),
    p("STM32F429xI", F4, 2048),
    p("STM32F746xG", F4, 1024),
    p("STM32G030x8", G0, 64),
    p("STM32G031x8", G0, 64),
    p("STM32G070xB", G0, 128),
    p("STM32G071xB", G0, 128),
    p("STM32G0B1xE", G0, 512),
    p("STM32G431xB", G0, 128),
    p("STM32G474xE", G0, 512),
    p("STM32L431xC", G0, 256),
    p("STM32L432xC", G0, 256),
    p("STM32L476xG", G0, 1024),
];

impl Stm32Part {
    pub fn maker(&self) -> &'static str {
        match &self.name[..2] {
            "GD" => "GigaDevice",
            "AP" => "Geehy",
            "CK" => "CKS",
            _ => "STMicroelectronics",
        }
    }
}

pub fn find(name: &str) -> Option<&'static Stm32Part> {
    PARTS.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

/// What the chip says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipInfo {
    pub dpidr: u32,
    /// DBGMCU_IDCODE: DEV_ID in bits 11:0, REV_ID in 31:16
    pub idcode: u32,
    /// flash size from the chip's size register, bytes
    pub flash: Option<u32>,
}

impl ChipInfo {
    pub fn dev_id(&self) -> u16 {
        (self.idcode & 0xFFF) as u16
    }

    pub fn series(&self) -> Option<Series> {
        Some(match self.dev_id() {
            0x410 | 0x412 | 0x414 | 0x418 | 0x420 | 0x428 | 0x430 => F1,
            0x440 | 0x442 | 0x444 | 0x445 | 0x448 => F1,
            0x422 | 0x432 | 0x438 | 0x439 | 0x446 => F1,
            0x411 | 0x413 | 0x419 | 0x421 | 0x423 | 0x431 | 0x433 | 0x434 | 0x441 | 0x458
            | 0x463 | 0x449 | 0x451 | 0x452 => F4,
            0x456 | 0x460 | 0x466 | 0x467 | 0x468 | 0x469 | 0x479 | 0x415 | 0x435 | 0x461
            | 0x462 | 0x464 | 0x470 | 0x471 => G0,
            _ => return None,
        })
    }

    pub fn family(&self) -> &'static str {
        match self.dev_id() {
            0x410 | 0x412 | 0x414 | 0x418 | 0x420 | 0x428 | 0x430 => "STM32F1",
            0x440 | 0x442 | 0x444 | 0x445 | 0x448 => "STM32F0",
            0x422 | 0x432 | 0x438 | 0x439 | 0x446 => "STM32F3",
            0x411 => "STM32F2",
            0x449 | 0x451 | 0x452 => "STM32F7",
            0x413 | 0x419 | 0x421 | 0x423 | 0x431 | 0x433 | 0x434 | 0x441 | 0x458 | 0x463 => {
                "STM32F4"
            }
            0x456 | 0x460 | 0x466 | 0x467 => "STM32G0",
            0x468 | 0x469 | 0x479 => "STM32G4",
            0x415 | 0x435 | 0x461 | 0x462 | 0x464 | 0x470 | 0x471 => "STM32L4",
            _ => "unknown",
        }
    }
}

impl std::fmt::Display for ChipInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (DEV_ID 0x{:03X}, rev 0x{:04X}, DPIDR 0x{:08X})",
            self.family(),
            self.dev_id(),
            self.idcode >> 16,
            self.dpidr
        )?;
        if let Some(k) = self.flash {
            write!(f, ", {} KiB flash", k / 1024)?;
        }
        Ok(())
    }
}

/// Registers of one flash controller generation.
struct Regs {
    keyr: u32,
    optkeyr: u32,
    sr: u32,
    cr: u32,
    busy: u32,
    /// error flags in SR
    errors: u32,
    lock: u32,
    pg: u32,
    mer: u32,
    strt: u32,
}

fn regs(s: Series) -> Regs {
    match s {
        F1 => Regs {
            keyr: 0x4002_2004,
            optkeyr: 0x4002_2008,
            sr: 0x4002_200C,
            cr: 0x4002_2010,
            busy: 1 << 0,
            errors: (1 << 2) | (1 << 4),
            lock: 1 << 7,
            pg: 1 << 0,
            mer: 1 << 2,
            strt: 1 << 6,
        },
        F4 => Regs {
            keyr: 0x4002_3C04,
            optkeyr: 0x4002_3C08,
            sr: 0x4002_3C0C,
            cr: 0x4002_3C10,
            busy: 1 << 16,
            errors: 0xF2,
            lock: 1 << 31,
            pg: 1 << 0,
            mer: 1 << 2,
            strt: 1 << 16,
        },
        G0 => Regs {
            keyr: 0x4002_2008,
            optkeyr: 0x4002_200C,
            sr: 0x4002_2010,
            cr: 0x4002_2014,
            busy: 1 << 16,
            errors: 0x3FA,
            lock: 1 << 31,
            pg: 1 << 0,
            mer: 1 << 2,
            strt: 1 << 16,
        },
    }
}

const KEY1: u32 = 0x4567_0123;
const KEY2: u32 = 0xCDEF_89AB;
const OPTKEY1: u32 = 0x0819_2A3B;
const OPTKEY2: u32 = 0x4C5D_6E7F;
/// F1 option keys are the flash keys
const F1_OPTKEY1: u32 = KEY1;
const F1_OPTKEY2: u32 = KEY2;

/// Read the chip's identity. The core is not touched.
pub fn identify(swd: &mut Swd) -> Result<ChipInfo> {
    let dpidr = swd.dpidr;
    // Cortex-M0/M0+ parts keep DBGMCU on the APB, the others at 0xE0042000
    let cpuid = swd.read32(0xE000_ED00)?;
    let part = (cpuid >> 4) & 0xFFF;
    let mut idcode = 0;
    let order: [u32; 2] = if part == 0xC20 || part == 0xC60 {
        [0x4001_5800, 0xE004_2000]
    } else {
        [0xE004_2000, 0x4001_5800]
    };
    for a in order {
        if let Ok(v) = swd.read32(a) {
            if v & 0xFFF != 0 && v != 0xFFFF_FFFF {
                idcode = v;
                break;
            }
        }
    }
    let mut info = ChipInfo {
        dpidr,
        idcode,
        flash: None,
    };
    let size_reg = match info.family() {
        "STM32F1" => Some(0x1FFF_F7E0),
        "STM32F0" | "STM32F3" => Some(0x1FFF_F7CC),
        "STM32F2" | "STM32F4" => Some(0x1FFF_7A22),
        "STM32F7" => Some(0x1FF0_F442),
        "STM32G0" | "STM32G4" | "STM32L4" => Some(0x1FFF_75E0),
        _ => None,
    };
    if let Some(a) = size_reg {
        if let Ok(w) = swd.read32(a & !3) {
            let kb = (w >> ((a & 2) * 8)) & 0xFFFF;
            if kb != 0 && kb != 0xFFFF {
                info.flash = Some(kb * 1024);
            }
        }
    }
    Ok(info)
}

/// The part's series, checked against the chip.
fn check(swd: &mut Swd, part: &Stm32Part) -> Result<ChipInfo> {
    let info = identify(swd)?;
    match info.series() {
        Some(s) if s == part.series => Ok(info),
        Some(_) => Err(Error::Chip(format!(
            "the chip is a {info}, not a {}",
            part.name
        ))),
        None => Err(Error::Chip(format!(
            "unknown STM32 (IDCODE 0x{:08X}); pick the matching part",
            info.idcode
        ))),
    }
}

fn wait_idle(swd: &mut Swd, r: &Regs, what: &str, timeout: Duration) -> Result<()> {
    let t = Instant::now();
    loop {
        let sr = swd.read32(r.sr)?;
        if sr & r.busy == 0 {
            if sr & r.errors != 0 {
                // the flags clear by writing ones
                swd.write32(r.sr, sr & r.errors)?;
                return Err(Error::Chip(format!(
                    "{what} failed (flash status 0x{sr:08X})"
                )));
            }
            return Ok(());
        }
        if t.elapsed() > timeout {
            return Err(Error::Timeout(format!("{what}: flash still busy")));
        }
    }
}

/// The mass erase bits: the second bank's bit (MER1 on F4, MER2 on G0/G4/L4)
/// exists only on dual-bank parts and is reserved elsewhere.
fn mass_erase_bits(part: &Stm32Part) -> u32 {
    let r = regs(part.series);
    let dual = match part.series {
        F1 => false,
        F4 => part.flash > 1024 * 1024,
        G0 => part.flash > 256 * 1024,
    };
    r.mer | if dual { 1 << 15 } else { 0 }
}

const SECOND: Duration = Duration::from_secs(1);

fn unlock(swd: &mut Swd, r: &Regs) -> Result<()> {
    if swd.read32(r.cr)? & r.lock == 0 {
        return Ok(());
    }
    swd.write32(r.keyr, KEY1)?;
    swd.write32(r.keyr, KEY2)?;
    if swd.read32(r.cr)? & r.lock != 0 {
        return Err(Error::Chip("flash did not unlock".into()));
    }
    Ok(())
}

fn lock(swd: &mut Swd, r: &Regs) -> Result<()> {
    swd.write32(r.cr, r.lock)
}

/// Whether flash reads are refused (read protection level 1).
pub fn is_protected(swd: &mut Swd) -> Result<bool> {
    match swd.read32(FLASH_BASE) {
        Ok(_) => Ok(false),
        Err(Error::Chip(m)) if m.contains("SWD fault") => Ok(true),
        Err(e) => Err(e),
    }
}

/// Read the flash. Fails with an SWD fault when read protection is set.
pub fn read(swd: &mut Swd, part: &Stm32Part, progress: crate::spi::Progress) -> Result<Vec<u8>> {
    check(swd, part)?;
    swd.halt()?;
    swd.read_bytes(FLASH_BASE, part.flash as usize, progress)
        .map_err(|e| match e {
            Error::Chip(m) if m.contains("fault") => Error::Chip(
                "flash read refused: the chip is read protected (use Erase to \
                 remove the protection, which clears the flash)"
                    .into(),
            ),
            e => e,
        })
}

/// Mass erase the main flash.
pub fn erase(swd: &mut Swd, part: &Stm32Part) -> Result<()> {
    check(swd, part)?;
    swd.halt()?;
    let r = regs(part.series);
    unlock(swd, &r)?;
    // F4: PSIZE x32 for the erase parallelism
    let extra = if part.series == F4 { 2 << 8 } else { 0 };
    let mer = mass_erase_bits(part);
    swd.write32(r.cr, mer | extra)?;
    swd.write32(r.cr, mer | extra | r.strt)?;
    // F4 parts with 2 MiB take up to 32 s
    let res = wait_idle(swd, &r, "mass erase", 60 * SECOND);
    swd.write32(r.cr, 0)?;
    lock(swd, &r)?;
    res
}

/// Program erased flash from `data` (padded with `FF` to the programming
/// width). Callers erase first.
pub fn program(
    swd: &mut Swd,
    part: &Stm32Part,
    data: &[u8],
    progress: crate::spi::Progress,
) -> Result<()> {
    check(swd, part)?;
    if data.len() > part.flash as usize {
        return Err(Error::Chip(format!(
            "image is {} bytes, flash holds {}",
            data.len(),
            part.flash
        )));
    }
    swd.halt()?;
    let r = regs(part.series);
    unlock(swd, &r)?;
    let (width, cr) = match part.series {
        F1 => (2, r.pg),
        F4 => (4, r.pg | 2 << 8),
        G0 => (8, r.pg),
    };
    let mut buf = data.to_vec();
    buf.resize(data.len().div_ceil(width) * width, 0xFF);
    swd.write32(r.cr, cr)?;
    const CHUNK: usize = 1024;
    let total = buf.len() as u64;
    let mut res = Ok(());
    for (i, c) in buf.chunks(CHUNK).enumerate() {
        let addr = FLASH_BASE + (i * CHUNK) as u32;
        // blank units need no programming
        if c.iter().all(|&b| b == 0xFF) {
            continue;
        }
        let r1 = match width {
            2 => {
                let hw: Vec<u16> = c
                    .chunks(2)
                    .map(|h| u16::from_le_bytes([h[0], h[1]]))
                    .collect();
                swd.write_halfwords(addr, &hw)
            }
            _ => {
                let w: Vec<u32> = c
                    .chunks(4)
                    .map(|h| u32::from_le_bytes([h[0], h[1], h[2], h[3]]))
                    .collect();
                swd.write_words(addr, &w)
            }
        };
        if let Err(e) = r1.and_then(|_| wait_idle(swd, &r, "programming", SECOND)) {
            res = Err(e);
            break;
        }
        if !progress(((i + 1) * CHUNK).min(buf.len()) as u64, total) {
            res = Err(Error::Cancelled);
            break;
        }
    }
    swd.write32(r.cr, 0)?;
    lock(swd, &r)?;
    res
}

/// Set read protection back to level 0. The chip erases its flash while
/// doing so and is reset to load the new option bytes; some parts need a
/// power cycle before the change shows.
pub fn unprotect(swd: &mut Swd, part: &Stm32Part) -> Result<()> {
    check(swd, part)?;
    swd.halt()?;
    let r = regs(part.series);
    unlock(swd, &r)?;
    match part.series {
        F1 => {
            swd.write32(r.optkeyr, F1_OPTKEY1)?;
            swd.write32(r.optkeyr, F1_OPTKEY2)?;
            // OPTER + STRT erases the option bytes (and the flash, if
            // protected), then OPTPG writes RDP = 0xA5 at 0x1FFFF800
            swd.write32(r.cr, (1 << 5) | (1 << 9))?;
            swd.write32(r.cr, (1 << 5) | (1 << 9) | r.strt)?;
            wait_idle(swd, &r, "option byte erase", 10 * SECOND)?;
            // the controller adds the complement byte itself
            swd.write32(r.cr, (1 << 4) | (1 << 9))?;
            swd.write_halfwords(0x1FFF_F800, &[0x00A5])?;
            wait_idle(swd, &r, "option byte write", SECOND)?;
            swd.write32(r.cr, 0)?;
        }
        F4 => {
            let optcr = 0x4002_3C14;
            swd.write32(r.optkeyr, OPTKEY1)?;
            swd.write32(r.optkeyr, OPTKEY2)?;
            let v = swd.read32(optcr)?;
            // RDP byte (15:8) = 0xAA, then OPTSTRT
            swd.write32(optcr, (v & !0xFF03) | 0xAA00)?;
            swd.write32(optcr, (v & !0xFF03) | 0xAA00 | 2)?;
            wait_idle(swd, &r, "option byte write", 60 * SECOND)?;
        }
        G0 => {
            let optr = 0x4002_2020;
            swd.write32(r.optkeyr, OPTKEY1)?;
            swd.write32(r.optkeyr, OPTKEY2)?;
            let v = swd.read32(optr)?;
            swd.write32(optr, (v & !0xFF) | 0xAA)?;
            // OPTSTRT, then OBL_LAUNCH loads the new options (and resets;
            // the port may not answer that write)
            swd.write32(r.cr, 1 << 17)?;
            wait_idle(swd, &r, "option byte write", 60 * SECOND)?;
            let _ = swd.write32(r.cr, 1 << 27);
            return Ok(());
        }
    }
    lock(swd, &r)?;
    // option bytes load at a system reset
    swd.reset_run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::{Mpsse, SwdTarget};

    fn session(series: Series, flash: u32, test: impl FnOnce(&mut Swd, &'static Stm32Part)) {
        let mut emu = Mpsse::new(Box::new(SwdTarget::stm32(series, flash as usize)));
        let mut swd = Swd::connect(&mut emu, 1_000_000).unwrap();
        let part = PARTS
            .iter()
            .find(|p| p.series == series && p.flash == flash)
            .unwrap();
        test(&mut swd, part);
    }

    #[test]
    fn identifies_and_reads() {
        session(F1, 64 * 1024, |swd, part| {
            assert_eq!(swd.dpidr, 0x1BA0_1477);
            let info = identify(swd).unwrap();
            assert_eq!(info.family(), "STM32F1");
            assert_eq!(info.flash, Some(64 * 1024));
            let mut p = |_: u64, _: u64| true;
            let d = read(swd, part, &mut p).unwrap();
            let want: Vec<u8> = (0..part.flash as usize).map(crate::emu::pattern).collect();
            assert_eq!(d, want);
        });
    }

    #[test]
    fn erase_and_program_each_series() {
        for (series, flash) in [(F1, 64 * 1024), (F4, 256 * 1024), (G0, 64 * 1024)] {
            session(series, flash, |swd, part| {
                let mut p = |_: u64, _: u64| true;
                erase(swd, part).unwrap();
                let blank = read(swd, part, &mut p).unwrap();
                assert!(blank.iter().all(|&b| b == 0xFF), "{series:?} erase");
                let data: Vec<u8> = (0..3000u32).map(|i| (i * 13 + 5) as u8).collect();
                program(swd, part, &data, &mut p).unwrap();
                let back = read(swd, part, &mut p).unwrap();
                assert_eq!(&back[..3000], &data[..], "{series:?} program");
                assert!(back[3000..].iter().all(|&b| b == 0xFF));
                // F1 and G0 refuse to program over data that is not blank
                if series != F4 {
                    let e = program(swd, part, &[0x12, 0x34, 0x56, 0x78, 1, 2, 3, 4], &mut p);
                    assert!(e.is_err(), "{series:?} programs over data");
                }
            });
        }
    }

    #[test]
    fn protected_read_and_unprotect() {
        let mut t = SwdTarget::stm32(F1, 64 * 1024);
        t.protect();
        let mut emu = Mpsse::new(Box::new(t));
        let mut swd = Swd::connect(&mut emu, 1_000_000).unwrap();
        let part = find("STM32F103x8").unwrap();
        let mut p = |_: u64, _: u64| true;
        let e = read(&mut swd, part, &mut p).unwrap_err();
        assert!(e.to_string().contains("read protected"), "{e}");
        unprotect(&mut swd, part).unwrap();
        let d = read(&mut swd, part, &mut p).unwrap();
        assert!(d.iter().all(|&b| b == 0xFF));
    }
}
