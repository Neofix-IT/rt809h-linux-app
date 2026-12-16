//! Nordic nRF51 / nRF52 flash over SWD.
//!
//! The NVMC flash controller at 0x4001_E000 takes word writes once
//! CONFIG.WEN is set and erases everything (code and UICR) with ERASEALL.
//! FICR gives the page size and count, and on nRF52 the part number. A
//! protected nRF52 (APPROTECT) closes the MEM-AP; its CTRL-AP (access
//! port 1) still erases the chip, which lifts the protection. A protected nRF51
//! (UICR PALL) reads its code as zeros but still takes ERASEALL. Register
//! addresses follow the nRF51/nRF52 product specifications.

use std::time::{Duration, Instant};

use crate::swd::Swd;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Nrf51,
    Nrf52,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NrfPart {
    pub name: &'static str,
    pub family: Family,
    /// flash bytes
    pub flash: u32,
}

const fn p(name: &'static str, family: Family, kb: u32) -> NrfPart {
    NrfPart {
        name,
        family,
        flash: kb * 1024,
    }
}

pub static PARTS: &[NrfPart] = &[
    p("nRF51422xxAA", Family::Nrf51, 256),
    p("nRF51422xxAC", Family::Nrf51, 256),
    p("nRF51802xxAA", Family::Nrf51, 256),
    p("nRF51822xxAA", Family::Nrf51, 256),
    p("nRF51822xxAB", Family::Nrf51, 128),
    p("nRF51822xxAC", Family::Nrf51, 256),
    p("nRF52805", Family::Nrf52, 192),
    p("nRF52810", Family::Nrf52, 192),
    p("nRF52811", Family::Nrf52, 192),
    p("nRF52820", Family::Nrf52, 256),
    p("nRF52832xxAA", Family::Nrf52, 512),
    p("nRF52832xxAB", Family::Nrf52, 256),
    p("nRF52833", Family::Nrf52, 512),
    p("nRF52840", Family::Nrf52, 1024),
];

pub fn find(name: &str) -> Option<&'static NrfPart> {
    PARTS.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

const NVMC_READY: u32 = 0x4001_E400;
const NVMC_CONFIG: u32 = 0x4001_E504;
const NVMC_ERASEALL: u32 = 0x4001_E50C;
const FICR_CODEPAGESIZE: u32 = 0x1000_0010;
const FICR_CODESIZE: u32 = 0x1000_0014;
const FICR_PART: u32 = 0x1000_0100;
const UICR_RBPCONF: u32 = 0x1000_1004;
/// CTRL-AP registers (access port 1, nRF52)
const CTRL_AP: u8 = 1;
const CTRL_RESET: u8 = 0x00;
const CTRL_ERASEALL: u8 = 0x04;
const CTRL_ERASEALLSTATUS: u8 = 0x08;
const CTRL_APPROTECTSTATUS: u8 = 0x0C;
const CTRL_IDR: u8 = 0xFC;
const CTRL_AP_ID: u32 = 0x0288_0000;

/// What the chip says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NrfInfo {
    pub family: Family,
    /// FICR INFO.PART (nRF52), e.g. 0x52832
    pub part: Option<u32>,
    /// code size from FICR, if readable
    pub flash: Option<u32>,
    pub protected: bool,
}

impl std::fmt::Display for NrfInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.family, self.part) {
            (Family::Nrf52, Some(p)) => write!(f, "nRF{p:X}")?,
            (Family::Nrf52, None) => write!(f, "nRF52")?,
            (Family::Nrf51, _) => write!(f, "nRF51")?,
        }
        if let Some(k) = self.flash {
            write!(f, ", {} KiB flash", k / 1024)?;
        }
        if self.protected {
            write!(f, ", access protected (Erase removes the protection)")?;
        }
        Ok(())
    }
}

/// Identify the chip; works on protected parts too.
pub fn identify(swd: &mut Swd) -> Result<NrfInfo> {
    // nRF52 has a CTRL-AP with a fixed identification
    let ctrl = swd.ap_read(CTRL_AP, CTRL_IDR).unwrap_or(0) == CTRL_AP_ID;
    if ctrl {
        let open = swd.ap_read(CTRL_AP, CTRL_APPROTECTSTATUS)? & 1 != 0;
        let mut info = NrfInfo {
            family: Family::Nrf52,
            part: None,
            flash: None,
            protected: !open,
        };
        if open {
            info.part = swd.read32(FICR_PART).ok().filter(|&v| v != 0xFFFF_FFFF);
            info.flash = flash_size(swd);
        }
        return Ok(info);
    }
    let rbp = swd.read32(UICR_RBPCONF)?;
    Ok(NrfInfo {
        family: Family::Nrf51,
        part: None,
        flash: flash_size(swd),
        protected: (rbp >> 8) & 0xFF != 0xFF,
    })
}

fn flash_size(swd: &mut Swd) -> Option<u32> {
    let page = swd.read32(FICR_CODEPAGESIZE).ok()?;
    let pages = swd.read32(FICR_CODESIZE).ok()?;
    (page.is_power_of_two() && pages != 0 && pages != 0xFFFF_FFFF).then(|| page * pages)
}

fn check(swd: &mut Swd, part: &NrfPart) -> Result<NrfInfo> {
    let info = identify(swd)?;
    if info.family != part.family {
        return Err(Error::Chip(format!(
            "the chip is an {info}, not an {}",
            part.name
        )));
    }
    Ok(info)
}

fn wait_ready(swd: &mut Swd, what: &str, timeout: Duration) -> Result<()> {
    let t = Instant::now();
    while swd.read32(NVMC_READY)? & 1 == 0 {
        if t.elapsed() > timeout {
            return Err(Error::Timeout(format!(
                "{what}: flash controller still busy"
            )));
        }
    }
    Ok(())
}

pub fn read(swd: &mut Swd, part: &NrfPart, progress: crate::spi::Progress) -> Result<Vec<u8>> {
    let info = check(swd, part)?;
    if info.protected {
        return Err(Error::Chip(
            "the chip is access protected; Erase removes the protection (and the firmware)".into(),
        ));
    }
    swd.halt()?;
    swd.read_bytes(0, part.flash as usize, progress)
}

/// Erase flash and UICR. A protected nRF52 is erased through its CTRL-AP,
/// which also removes the protection.
pub fn erase(swd: &mut Swd, part: &NrfPart, note: &mut dyn FnMut(String)) -> Result<()> {
    let info = check(swd, part)?;
    if info.protected && info.family == Family::Nrf52 {
        note("Erasing through the CTRL-AP (removes the access protection)".into());
        swd.ap_write(CTRL_AP, CTRL_ERASEALL, 1)?;
        let t = Instant::now();
        while swd.ap_read(CTRL_AP, CTRL_ERASEALLSTATUS)? & 1 != 0 {
            if t.elapsed() > Duration::from_secs(20) {
                return Err(Error::Timeout("CTRL-AP erase did not finish".into()));
            }
        }
        // a reset through the CTRL-AP brings the chip up unprotected
        swd.ap_write(CTRL_AP, CTRL_RESET, 1)?;
        swd.ap_write(CTRL_AP, CTRL_RESET, 0)?;
        std::thread::sleep(Duration::from_millis(10));
        swd.reconnect()?;
        if check(swd, part)?.protected {
            return Err(Error::Chip(
                "chip erased, but still protected; power-cycle the target and continue".into(),
            ));
        }
        return Ok(());
    }
    note("Erasing".into());
    swd.halt()?;
    swd.write32(NVMC_CONFIG, 2)?;
    swd.write32(NVMC_ERASEALL, 1)?;
    let r = wait_ready(swd, "erase", Duration::from_secs(2));
    swd.write32(NVMC_CONFIG, 0)?;
    r
}

/// Program erased flash from `data` (padded with `FF` to whole words).
pub fn program(
    swd: &mut Swd,
    part: &NrfPart,
    data: &[u8],
    progress: crate::spi::Progress,
) -> Result<()> {
    let info = check(swd, part)?;
    if info.protected {
        return Err(Error::Chip(
            "the chip is access protected; erase it first".into(),
        ));
    }
    if data.len() > part.flash as usize {
        return Err(Error::Chip(format!(
            "image is {} bytes, flash holds {}",
            data.len(),
            part.flash
        )));
    }
    swd.halt()?;
    let mut buf = data.to_vec();
    buf.resize(data.len().div_ceil(4) * 4, 0xFF);
    swd.write32(NVMC_CONFIG, 1)?;
    const CHUNK: usize = 1024;
    let mut res = Ok(());
    for (i, c) in buf.chunks(CHUNK).enumerate() {
        if c.iter().all(|&b| b == 0xFF) {
            continue;
        }
        let words: Vec<u32> = c
            .chunks(4)
            .map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
            .collect();
        let r = swd
            .write_words((i * CHUNK) as u32, &words)
            .and_then(|_| wait_ready(swd, "programming", Duration::from_secs(1)));
        if let Err(e) = r {
            res = Err(e);
            break;
        }
        if !progress(((i + 1) * CHUNK).min(buf.len()) as u64, buf.len() as u64) {
            res = Err(Error::Cancelled);
            break;
        }
    }
    swd.write32(NVMC_CONFIG, 0)?;
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::{Mpsse, SwdTarget};

    fn run(mut t: SwdTarget, part: &str, protect: bool) {
        if protect {
            t.protect();
        }
        let part = find(part).unwrap();
        let mut emu = Mpsse::new(Box::new(t));
        let mut swd = Swd::connect(&mut emu, 1_000_000).unwrap();
        let mut p = |_: u64, _: u64| true;
        let info = identify(&mut swd).unwrap();
        assert_eq!(info.protected, protect);
        assert_eq!(info.family, part.family);
        if protect {
            assert!(read(&mut swd, part, &mut p).is_err());
        } else {
            assert_eq!(info.flash, Some(part.flash));
            let d = read(&mut swd, part, &mut p).unwrap();
            assert_eq!(
                d[..256],
                (0..256).map(crate::emu::pattern).collect::<Vec<_>>()[..]
            );
        }
        erase(&mut swd, part, &mut |_| {}).unwrap();
        let blank = read(&mut swd, part, &mut p).unwrap();
        assert!(blank.iter().all(|&b| b == 0xFF));
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 31 + 7) as u8).collect();
        program(&mut swd, part, &data, &mut p).unwrap();
        let back = read(&mut swd, part, &mut p).unwrap();
        assert_eq!(&back[..5000], &data[..]);
        assert!(back[5000..].iter().all(|&b| b == 0xFF));
    }

    #[test]
    fn nrf52_read_erase_program() {
        let t = SwdTarget::nrf52(0x52832, 512 * 1024);
        let info = {
            let mut emu = Mpsse::new(Box::new(SwdTarget::nrf52(0x52832, 512 * 1024)));
            let mut swd = Swd::connect(&mut emu, 1_000_000).unwrap();
            identify(&mut swd).unwrap()
        };
        assert_eq!(info.part, Some(0x52832));
        run(t, "nRF52832xxAA", false);
    }

    #[test]
    fn nrf52_recovers_from_approtect() {
        run(SwdTarget::nrf52(0x52840, 1024 * 1024), "nRF52840", true);
    }

    #[test]
    fn nrf51_read_erase_program() {
        run(SwdTarget::nrf51(256 * 1024), "nRF51822xxAA", false);
    }
}
