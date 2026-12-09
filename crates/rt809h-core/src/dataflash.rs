//! Atmel/Adesto AT45DB DataFlash on the SPI socket routing.
//!
//! DataFlash pages carry 264/528/1056 bytes ("DataFlash" page size) unless
//! the part was set to binary (256/512/1024) pages; bit 0 of the status
//! register tells which. In DataFlash mode an address is the page number
//! shifted above the byte-in-page bits. The whole array reads with one
//! continuous read; pages are programmed through SRAM buffer 1 with the
//! built-in page erase (`82`), so writes need no separate erase. The command
//! set follows the AT45DB datasheets.

use std::time::{Duration, Instant};

use crate::spi::{Progress, SpiBus};
use crate::{Error, Result};

const STATUS: u8 = 0xD7;
const CONT_READ: u8 = 0x03;
const BUF1_PROGRAM_ERASE: u8 = 0x82;
const BLOCK_ERASE: u8 = 0x50;
const RDID: u8 = 0x9F;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataFlashPart {
    /// bytes in the array (pages × page size)
    pub size: u32,
    /// page size the part is expected to use (264, 256, 528, ...)
    pub page: u32,
    /// maker and device ID bytes (`1F 24` for an AT45DB041D), if known
    pub id: Option<[u8; 2]>,
}

impl DataFlashPart {
    pub fn pages(&self) -> u32 {
        self.size / self.page.max(1)
    }

    /// Bits of the byte-in-page field of an address.
    fn page_bits(&self) -> u32 {
        if self.page.is_power_of_two() {
            self.page.trailing_zeros()
        } else {
            32 - (self.page - 1).leading_zeros()
        }
    }

    fn address(&self, page: u32, byte: u32) -> [u8; 3] {
        let a = page << self.page_bits() | byte;
        [(a >> 16) as u8, (a >> 8) as u8, a as u8]
    }
}

pub struct DataFlash<'a> {
    bus: SpiBus<'a>,
    part: DataFlashPart,
}

impl<'a> DataFlash<'a> {
    /// Check that a DataFlash answers in the page mode of `part`.
    pub fn new(mut bus: SpiBus<'a>, part: DataFlashPart) -> Result<Self> {
        let s = bus.transfer(&[STATUS], 1)?[0];
        if s == 0xFF || s == 0x00 {
            return Err(Error::Chip("No DataFlash answers".into()));
        }
        let binary = s & 0x01 != 0;
        if binary != part.page.is_power_of_two() {
            return Err(Error::Chip(format!(
                "the chip uses {} pages; pick the {} variant of this part",
                if binary {
                    "binary (256/512/1024-byte)"
                } else {
                    "264/528/1056-byte"
                },
                if binary { "\"PAGE 256B\"" } else { "standard" }
            )));
        }
        if let Some(want) = part.id {
            let id = bus.transfer(&[RDID], 2)?;
            if id[..] != want[..] {
                return Err(Error::Chip(format!(
                    "chip ID {:02X} {:02X} does not match ({:02X} {:02X})",
                    id[0], id[1], want[0], want[1]
                )));
            }
        }
        Ok(DataFlash { bus, part })
    }

    pub fn status(&mut self) -> Result<u8> {
        Ok(self.bus.transfer(&[STATUS], 1)?[0])
    }

    fn wait(&mut self, timeout: Duration) -> Result<()> {
        let t = Instant::now();
        loop {
            let s = self.status()?;
            if s & 0x80 != 0 {
                return Ok(());
            }
            if t.elapsed() > timeout {
                return Err(Error::Timeout(format!("DataFlash busy (status {s:02X})")));
            }
        }
    }

    pub fn read(&mut self, progress: Progress) -> Result<Vec<u8>> {
        let a = self.part.address(0, 0);
        let total = self.part.size as u64;
        self.bus.read_stream(
            &[CONT_READ, a[0], a[1], a[2]],
            self.part.size as usize,
            |n| progress(n as u64, total),
        )
    }

    /// Program the array from `data` (shorter data leaves the rest alone);
    /// each page is erased by the chip as part of its program cycle.
    pub fn write(&mut self, data: &[u8], progress: Progress) -> Result<()> {
        let page = self.part.page as usize;
        let total = data.len() as u64;
        for (i, chunk) in data.chunks(page).enumerate() {
            let mut cmd = vec![BUF1_PROGRAM_ERASE];
            cmd.extend_from_slice(&self.part.address(i as u32, 0));
            cmd.extend_from_slice(chunk);
            self.bus.write_batch(&[&cmd])?;
            self.wait(Duration::from_millis(100))?;
            if !progress(((i + 1) * page).min(data.len()) as u64, total) {
                return Err(Error::Cancelled);
            }
        }
        Ok(())
    }

    /// Erase the whole array with block (8-page) erases.
    pub fn erase(&mut self, progress: Progress) -> Result<()> {
        let blocks = self.part.pages().div_ceil(8);
        for b in 0..blocks {
            let a = self.part.address(b * 8, 0);
            self.bus.write_batch(&[&[BLOCK_ERASE, a[0], a[1], a[2]]])?;
            self.wait(Duration::from_millis(200))?;
            if !progress((b + 1) as u64, blocks as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addressing() {
        let p = DataFlashPart {
            size: 540672,
            page: 264,
            id: None,
        };
        assert_eq!(p.pages(), 2048);
        // AT45DB041: page in A18..A9, byte in A8..A0
        assert_eq!(p.address(1, 0), [0, 2, 0]);
        assert_eq!(p.address(2047, 263), [0x0F, 0xFF, 0x07]);
        let b = DataFlashPart {
            size: 524288,
            page: 256,
            id: None,
        };
        assert_eq!(b.address(3, 0), [0, 3, 0]);
        let big = DataFlashPart {
            size: 8650752,
            page: 1056,
            id: None,
        };
        assert_eq!(big.page_bits(), 11);
    }
}
