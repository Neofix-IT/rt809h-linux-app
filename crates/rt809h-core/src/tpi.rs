//! AVR TPI (Tiny Programming Interface) of the ATtiny4/5/9/10/102/104, as
//! described in their datasheets: a clocked half-duplex line with 12-bit
//! frames (start bit, eight data bits LSB first, even parity, two stop
//! bits), data changed on the falling and sampled on the rising clock edge.
//!
//! Wiring as for ISP: SCK = TPICLK, RESET = RESET, and TPIDATA on MISO and,
//! through a 1 kΩ resistor, on MOSI (the target overrides the host's idle
//! high level when it answers).

use std::time::{Duration, Instant};

use crate::i2c::Link;
use crate::spi::Progress;
use crate::{Error, Result};

// MPSSE: LSB first, out on the falling edge, in on the rising edge
const OUT_BYTES: u8 = 0x19;
const OUT_BITS: u8 = 0x1B;
const INOUT_BYTES: u8 = 0x39;
const SEND_IMMEDIATE: u8 = 0x87;
const GPIO_LOW: u8 = 0x80;
const CLK_DIV: u8 = 0x86;
/// SCK, MOSI and RESET are outputs
const DIR: u8 = 0x0B;
const MOSI: u8 = 0x02;

// instructions
const SLD_PI: u8 = 0x24;
const SST: u8 = 0x60;
const SST_PI: u8 = 0x64;
const SSTPR: u8 = 0x68;
const SLDCS: u8 = 0x80;
const SSTCS: u8 = 0xC0;
const SKEY: u8 = 0xE0;
/// NVM programming key, least significant byte first
const NVM_KEY: [u8; 8] = [0xFF, 0x88, 0xD8, 0xCD, 0x45, 0xAB, 0x89, 0x12];

// control/status space
const TPISR: u8 = 0x00;
const TPIPCR: u8 = 0x02;
const TPIIR: u8 = 0x0F;
const NVMEN: u8 = 0x02;

// I/O space
const NVMCSR: u8 = 0x32;
const NVMCMD: u8 = 0x33;
const NVMBSY: u8 = 0x80;
const CMD_CHIP_ERASE: u8 = 0x10;
const CMD_SECTION_ERASE: u8 = 0x14;
const CMD_WORD_WRITE: u8 = 0x1D;

// data space
pub const FLASH: u16 = 0x4000;
const CONFIG: u16 = 0x3F40;
const SIGNATURE: u16 = 0x3FC0;
const NVLOCK: u16 = 0x3F00;

/// 12 MHz / (2 × (div + 1)) = 1 MHz, 250 kHz, 50 kHz
const DIVIDERS: [u16; 3] = [0x05, 0x17, 0x77];
/// clocks read after a request: guard time, start, data, parity, stops
const WINDOW: usize = 4;
const BATCH: usize = 256;

fn frame_bits(b: u8, bits: &mut Vec<bool>) {
    bits.push(false);
    let mut parity = false;
    for i in 0..8 {
        let v = b >> i & 1 != 0;
        parity ^= v;
        bits.push(v);
    }
    bits.push(parity);
    bits.push(true);
    bits.push(true);
}

/// MPSSE commands clocking out `bits` (LSB first).
fn out_cmd(bits: &[bool], cmd: &mut Vec<u8>) {
    let bytes: Vec<u8> = bits
        .chunks(8)
        .filter(|c| c.len() == 8)
        .map(|c| {
            c.iter()
                .enumerate()
                .fold(0u8, |a, (i, &b)| a | (b as u8) << i)
        })
        .collect();
    if !bytes.is_empty() {
        let n = bytes.len() - 1;
        cmd.extend_from_slice(&[OUT_BYTES, n as u8, (n >> 8) as u8]);
        cmd.extend_from_slice(&bytes);
    }
    let rest = &bits[bytes.len() * 8..];
    if !rest.is_empty() {
        let v = rest
            .iter()
            .enumerate()
            .fold(0u8, |a, (i, &b)| a | (b as u8) << i);
        cmd.extend_from_slice(&[OUT_BITS, rest.len() as u8 - 1, v]);
    }
}

/// Decode the first frame in a read window.
fn decode(window: &[u8]) -> Option<u8> {
    let bits: Vec<bool> = window
        .iter()
        .flat_map(|&b| (0..8).map(move |i| b >> i & 1 != 0))
        .collect();
    let start = bits.iter().position(|&b| !b)?;
    let f = bits.get(start..start + 12)?;
    let data = (0..8).fold(0u8, |a, i| a | (f[1 + i] as u8) << i);
    let parity = (0..8).fold(false, |p, i| p ^ f[1 + i]);
    (f[9] == parity && f[10] && f[11]).then_some(data)
}

pub struct Tpi<'a> {
    link: &'a mut dyn Link,
}

impl<'a> Tpi<'a> {
    /// Hold RESET low, activate the interface and enable NVM programming.
    pub fn enter(link: &'a mut dyn Link) -> Result<Self> {
        let mut t = Tpi { link };
        for &div in &DIVIDERS {
            t.link.write(&[CLK_DIV, div as u8, (div >> 8) as u8])?;
            if t.activate()? {
                log::debug!("TPI clock divider 0x{div:02X}");
                return Ok(t);
            }
        }
        let _ = t.release();
        Err(Error::Chip(
            "The ATtiny does not answer on TPI. Check the wiring (TPIDATA on MISO and \
             through 1 kΩ on MOSI), that the target is powered and that RESET is not \
             disabled."
                .into(),
        ))
    }

    fn gpio(&mut self, v: u8) -> Result<()> {
        self.link.write(&[GPIO_LOW, v, DIR])
    }

    fn activate(&mut self) -> Result<bool> {
        // RESET high, then low with the data line idle high
        self.gpio(MOSI | 0x08)?;
        std::thread::sleep(Duration::from_millis(5));
        self.gpio(MOSI)?;
        std::thread::sleep(Duration::from_millis(5));
        let mut bits = vec![true; 32];
        frame_bits(SSTCS | TPIPCR, &mut bits);
        frame_bits(0x07, &mut bits); // shortest guard time
        let mut cmd = Vec::new();
        out_cmd(&bits, &mut cmd);
        self.link.write(&cmd)?;
        if self.ldcs(TPIIR)? != Some(0x80) {
            return Ok(false);
        }
        let mut bits = Vec::new();
        frame_bits(SKEY, &mut bits);
        for k in NVM_KEY {
            frame_bits(k, &mut bits);
        }
        let mut cmd = Vec::new();
        out_cmd(&bits, &mut cmd);
        self.link.write(&cmd)?;
        let t = Instant::now();
        while self.ldcs(TPISR)?.unwrap_or(0) & NVMEN == 0 {
            if t.elapsed() > Duration::from_millis(100) {
                return Err(Error::Chip("TPI: NVM programming did not enable".into()));
            }
        }
        Ok(true)
    }

    /// Send frames, then read one answer per entry of `answers` after the
    /// frames listed in it (indices into `frames`).
    fn transact(&mut self, frames: &[u8], answers: &[usize]) -> Result<Vec<Option<u8>>> {
        let mut cmd = Vec::new();
        let mut bits = Vec::new();
        for (i, &f) in frames.iter().enumerate() {
            frame_bits(f, &mut bits);
            if answers.contains(&i) {
                out_cmd(&bits, &mut cmd);
                bits.clear();
                let n = WINDOW - 1;
                cmd.extend_from_slice(&[INOUT_BYTES, n as u8, (n >> 8) as u8]);
                cmd.extend(std::iter::repeat_n(0xFF, WINDOW));
            }
        }
        out_cmd(&bits, &mut cmd);
        if answers.is_empty() {
            return self.link.write(&cmd).map(|_| Vec::new());
        }
        cmd.push(SEND_IMMEDIATE);
        self.link.write(&cmd)?;
        let r = self.link.read_exact(answers.len() * WINDOW)?;
        Ok(r.chunks(WINDOW).map(decode).collect())
    }

    fn ldcs(&mut self, a: u8) -> Result<Option<u8>> {
        Ok(self.transact(&[SLDCS | a], &[0])?[0])
    }

    fn sin(a: u8) -> u8 {
        0x10 | (a & 0x0F) | ((a & 0x30) << 1)
    }

    fn sout(a: u8) -> u8 {
        0x90 | (a & 0x0F) | ((a & 0x30) << 1)
    }

    fn pointer(a: u16) -> [u8; 4] {
        [SSTPR, a as u8, SSTPR | 1, (a >> 8) as u8]
    }

    /// Read `len` bytes of data space from `addr`.
    pub fn read(&mut self, addr: u16, len: usize, progress: Progress) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let n = BATCH.min(len - out.len());
            let mut frames = Self::pointer(addr + out.len() as u16).to_vec();
            let mut answers = Vec::with_capacity(n);
            for _ in 0..n {
                answers.push(frames.len());
                frames.push(SLD_PI);
            }
            for (i, b) in self.transact(&frames, &answers)?.into_iter().enumerate() {
                out.push(b.ok_or_else(|| {
                    Error::Protocol(format!(
                        "TPI: no answer reading 0x{:04X}",
                        addr as usize + out.len() + i
                    ))
                })?);
            }
            if !progress(out.len() as u64, len as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(out)
    }

    pub fn signature(&mut self) -> Result<[u8; 3]> {
        let s = self.read(SIGNATURE, 3, &mut |_, _| true)?;
        Ok([s[0], s[1], s[2]])
    }

    /// Configuration byte (RSTDISBL, WDTON, CKOUT; 0 = programmed).
    pub fn config(&mut self) -> Result<u8> {
        Ok(self.read(CONFIG, 1, &mut |_, _| true)?[0])
    }

    /// Lock byte (NVLKx; 0xFF = unlocked).
    pub fn lock(&mut self) -> Result<u8> {
        Ok(self.read(NVLOCK, 1, &mut |_, _| true)?[0])
    }

    fn wait_nvm(&mut self, what: &str) -> Result<()> {
        let t = Instant::now();
        loop {
            let s = self.transact(&[Self::sin(NVMCSR)], &[0])?[0];
            if s.is_some_and(|s| s & NVMBSY == 0) {
                return Ok(());
            }
            if t.elapsed() > Duration::from_millis(500) {
                return Err(Error::Timeout(format!("TPI: {what} did not finish")));
            }
        }
    }

    /// Erase flash, configuration and lock bits.
    pub fn chip_erase(&mut self) -> Result<()> {
        let mut f = vec![Self::sout(NVMCMD), CMD_CHIP_ERASE];
        f.extend(Self::pointer(FLASH + 1));
        f.extend([SST, 0xFF]);
        self.transact(&f, &[])?;
        self.wait_nvm("chip erase")
    }

    /// Program erased flash word by word.
    pub fn write_flash(&mut self, data: &[u8], progress: Progress) -> Result<()> {
        let mut buf = data.to_vec();
        if buf.len() % 2 == 1 {
            buf.push(0xFF);
        }
        let mut pointer_at = None;
        for (i, w) in buf.chunks(2).enumerate() {
            let a = FLASH + 2 * i as u16;
            if w == [0xFF, 0xFF] {
                continue;
            }
            let mut f = vec![Self::sout(NVMCMD), CMD_WORD_WRITE];
            if pointer_at != Some(a) {
                f.extend(Self::pointer(a));
            }
            f.extend([SST_PI, w[0], SST_PI, w[1]]);
            self.transact(&f, &[])?;
            pointer_at = Some(a + 2);
            self.wait_nvm("word write")?;
            if i % 64 == 0 && !progress(2 * i as u64, buf.len() as u64) {
                return Err(Error::Cancelled);
            }
        }
        progress(buf.len() as u64, buf.len() as u64);
        Ok(())
    }

    /// Program the configuration byte (its section is erased first).
    pub fn write_config(&mut self, value: u8) -> Result<()> {
        let mut f = vec![Self::sout(NVMCMD), CMD_SECTION_ERASE];
        f.extend(Self::pointer(CONFIG + 1));
        f.extend([SST, 0xFF]);
        self.transact(&f, &[])?;
        self.wait_nvm("configuration erase")?;
        let mut f = vec![Self::sout(NVMCMD), CMD_WORD_WRITE];
        f.extend(Self::pointer(CONFIG));
        f.extend([SST_PI, value, SST_PI, 0xFF]);
        self.transact(&f, &[])?;
        self.wait_nvm("configuration write")
    }

    /// Leave programming mode: RESET high lets the part run.
    pub fn release(&mut self) -> Result<()> {
        self.gpio(MOSI | 0x08)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::{Mpsse, TpiTarget};

    #[test]
    fn frames() {
        let mut b = Vec::new();
        frame_bits(0x80, &mut b);
        assert_eq!(b.len(), 12);
        let mut cmd = Vec::new();
        out_cmd(&b, &mut cmd);
        assert_eq!(cmd, [OUT_BYTES, 0, 0, 0x00, OUT_BITS, 3, 0b1111]);
        // idle, start, 0x80 LSB first, parity 1, stops
        assert_eq!(decode(&[0xFF, 0b0000_0001, 0xFE, 0xFF]), Some(0x80));
    }

    #[test]
    fn read_erase_program() {
        let mut emu = Mpsse::new(Box::new(TpiTarget::new([0x1E, 0x90, 0x03], 1024)));
        let mut t = Tpi::enter(&mut emu).unwrap();
        assert_eq!(t.signature().unwrap(), [0x1E, 0x90, 0x03]);
        let mut p = |_: u64, _: u64| true;
        let d = t.read(FLASH, 1024, &mut p).unwrap();
        assert_eq!(
            d[..64],
            (0..64).map(crate::emu::pattern).collect::<Vec<_>>()[..]
        );
        t.chip_erase().unwrap();
        assert!(t
            .read(FLASH, 1024, &mut p)
            .unwrap()
            .iter()
            .all(|&b| b == 0xFF));
        let data: Vec<u8> = (0..301u32).map(|i| (i * 7 + 2) as u8).collect();
        t.write_flash(&data, &mut p).unwrap();
        let back = t.read(FLASH, 1024, &mut p).unwrap();
        assert_eq!(&back[..301], &data[..]);
        assert_eq!(back[301], 0xFF);
        assert_eq!(t.config().unwrap(), 0xFF);
        t.write_config(0xFE).unwrap();
        assert_eq!(t.config().unwrap(), 0xFE);
        t.release().unwrap();
    }
}
