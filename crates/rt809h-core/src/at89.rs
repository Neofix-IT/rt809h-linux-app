//! AT89S51/AT89S52 (and the low-voltage LS parts) in circuit over the ISP
//! header, through the serial programming interface of their datasheets:
//! SPI mode 0, four-byte instructions, RST held high while programming.
//!
//! Header lines as for AVRs: ADBUS0 = SCK, ADBUS1 = MOSI, ADBUS2 = MISO,
//! ADBUS3 = RST. The target runs from its own supply and crystal; the shift
//! clock must stay below a sixteenth of the crystal frequency.

use std::time::{Duration, Instant};

use crate::i2c::Link;
use crate::spi::Progress;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct At89Part {
    pub name: &'static str,
    pub signature: [u8; 3],
    /// flash bytes
    pub flash: u32,
}

const fn p(name: &'static str, sig: [u8; 3], kb: u32) -> At89Part {
    At89Part {
        name,
        signature: sig,
        flash: kb * 1024,
    }
}

pub static PARTS: &[At89Part] = &[
    p("AT89S51(ISP)", [0x1E, 0x51, 0x06], 4),
    p("AT89S52(ISP)", [0x1E, 0x52, 0x06], 8),
    p("AT89LS51(ISP)", [0x1E, 0x61, 0x06], 4),
    p("AT89LS52(ISP)", [0x1E, 0x62, 0x06], 8),
];

pub fn find(name: &str) -> Option<&'static At89Part> {
    PARTS.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

// MPSSE: bytes out on the falling edge, in on the rising edge, MSB first
const OUT: u8 = 0x11;
const INOUT: u8 = 0x31;
const SEND_IMMEDIATE: u8 = 0x87;
const GPIO_LOW: u8 = 0x80;
const CLK_DIV: u8 = 0x86;
/// SCK, MOSI and RST are outputs
const DIR: u8 = 0x0B;
const RST: u8 = 0x08;

/// SCK dividers tried from fast to slow (12 MHz / (2 × (div + 1))):
/// 400 kHz, 300 kHz, 100 kHz, 40 kHz. 400 kHz suits crystals from 6.4 MHz.
const DIVIDERS: [u16; 4] = [0x0E, 0x13, 0x3B, 0x95];
/// Bytes read per USB batch.
const READ_BATCH: u32 = 1024;
const PAGE: usize = 256;

pub struct At89Isp<'a> {
    link: &'a mut dyn Link,
    div: u16,
}

impl<'a> At89Isp<'a> {
    /// Hold the part in reset and enable serial programming, slowing the
    /// clock until it answers.
    pub fn enter(link: &'a mut dyn Link) -> Result<Self> {
        let mut isp = At89Isp { link, div: 0 };
        for &div in &DIVIDERS {
            isp.div = div;
            if isp.enable()? {
                log::debug!("AT89 ISP clock divider 0x{div:02X}");
                return Ok(isp);
            }
        }
        let _ = isp.release();
        Err(Error::Chip(
            "The 8051 does not answer on the ISP header. Check the cable (RST, SCK, MOSI, \
             MISO, GND), that the target is powered and that its crystal runs."
                .into(),
        ))
    }

    fn gpio(&mut self, value: u8) -> Result<()> {
        self.link.write(&[GPIO_LOW, value, DIR])
    }

    /// Pulse RST, keep it high with SCK low, then send Programming Enable;
    /// the part answers 0x69 in the fourth byte.
    fn enable(&mut self) -> Result<bool> {
        let d = self.div;
        self.link.write(&[CLK_DIV, d as u8, (d >> 8) as u8])?;
        self.gpio(0)?;
        std::thread::sleep(Duration::from_millis(10));
        self.gpio(RST)?;
        std::thread::sleep(Duration::from_millis(20));
        Ok(self.exchange([0xAC, 0x53, 0x00, 0x00])?[3] == 0x69)
    }

    fn exchange(&mut self, ins: [u8; 4]) -> Result<[u8; 4]> {
        let mut cmd = vec![INOUT, 0x03, 0x00];
        cmd.extend_from_slice(&ins);
        cmd.push(SEND_IMMEDIATE);
        self.link.write(&cmd)?;
        let r = self.link.read_exact(4)?;
        Ok([r[0], r[1], r[2], r[3]])
    }

    pub fn signature(&mut self) -> Result<[u8; 3]> {
        let mut s = [0; 3];
        for (i, b) in s.iter_mut().enumerate() {
            *b = self.exchange([0x28, i as u8, 0x00, 0x00])?[3];
        }
        Ok(s)
    }

    fn read_byte(&mut self, addr: u32) -> Result<u8> {
        Ok(self.exchange([0x20, (addr >> 8) as u8 & 0x1F, addr as u8, 0])?[3])
    }

    pub fn read(&mut self, len: u32, progress: Progress) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(len as usize);
        let mut a = 0;
        while a < len {
            let n = READ_BATCH.min(len - a);
            let mut cmd = Vec::with_capacity(n as usize * 7 + 1);
            for x in a..a + n {
                cmd.extend_from_slice(&[
                    INOUT,
                    0x03,
                    0x00,
                    0x20,
                    (x >> 8) as u8 & 0x1F,
                    x as u8,
                    0,
                ]);
            }
            cmd.push(SEND_IMMEDIATE);
            self.link.write(&cmd)?;
            let r = self.link.read_exact(n as usize * 4)?;
            out.extend(r.chunks(4).map(|c| c[3]));
            a += n;
            if !progress(a as u64, len as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(out)
    }

    /// Erase flash and lock bits; the part needs up to 500 ms.
    pub fn erase(&mut self) -> Result<()> {
        self.exchange([0xAC, 0x80, 0x00, 0x00])?;
        std::thread::sleep(Duration::from_millis(600));
        Ok(())
    }

    /// Program erased flash a page at a time; each page is polled until its
    /// last byte reads back.
    pub fn program(&mut self, data: &[u8], progress: Progress) -> Result<()> {
        for (i, page) in data.chunks(PAGE).enumerate() {
            let base = (i * PAGE) as u32;
            if page.iter().any(|&b| b != 0xFF) {
                let mut full = page.to_vec();
                full.resize(PAGE, 0xFF);
                let n = (2 + PAGE - 1) as u16;
                let mut cmd = vec![OUT, n as u8, (n >> 8) as u8, 0x50, (base >> 8) as u8 & 0x1F];
                cmd.extend_from_slice(&full);
                self.link.write(&cmd)?;
                let last = base + PAGE as u32 - 1;
                let want = full[PAGE - 1];
                let t = Instant::now();
                while self.read_byte(last)? != want {
                    if t.elapsed() > Duration::from_millis(100) {
                        return Err(Error::Chip(format!("page at 0x{base:04X} did not program")));
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            let done = (base as usize + page.len()) as u64;
            if !progress(done, data.len() as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(())
    }

    /// Let the target run (RST low).
    pub fn release(&mut self) -> Result<()> {
        self.gpio(0)
    }

    /// Fail unless the signature is that of `part`.
    pub fn check(&mut self, part: &At89Part) -> Result<()> {
        let sig = self.signature()?;
        if sig == part.signature {
            return Ok(());
        }
        let known = PARTS.iter().find(|p| p.signature == sig);
        Err(Error::Chip(match known {
            Some(k) => format!("the target is an {}, not an {}", k.name, part.name),
            None => format!(
                "signature {:02X} {:02X} {:02X} does not match the {}",
                sig[0], sig[1], sig[2], part.name
            ),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::{At89Target, Mpsse};

    #[test]
    fn read_erase_program() {
        let part = find("AT89S52(ISP)").unwrap();
        let mut emu = Mpsse::new(Box::new(At89Target::new(
            part.signature,
            part.flash as usize,
        )));
        let mut isp = At89Isp::enter(&mut emu).unwrap();
        isp.check(part).unwrap();
        assert!(isp.check(find("AT89S51(ISP)").unwrap()).is_err());
        let mut p = |_: u64, _: u64| true;
        let d = isp.read(part.flash, &mut p).unwrap();
        assert_eq!(
            d[..300],
            (0..300).map(crate::emu::pattern).collect::<Vec<_>>()[..]
        );
        isp.erase().unwrap();
        assert!(isp
            .read(part.flash, &mut p)
            .unwrap()
            .iter()
            .all(|&b| b == 0xFF));
        let data: Vec<u8> = (0..3000u32).map(|i| (i * 13 + 1) as u8).collect();
        isp.program(&data, &mut p).unwrap();
        let back = isp.read(part.flash, &mut p).unwrap();
        assert_eq!(&back[..3000], &data[..]);
        assert!(back[3000..].iter().all(|&b| b == 0xFF));
        isp.release().unwrap();
    }
}
