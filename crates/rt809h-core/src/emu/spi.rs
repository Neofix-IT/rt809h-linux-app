//! A 25-series SPI NOR flash on the socket's SPI routing (SCK = ADBUS0,
//! MOSI = ADBUS1, MISO = ADBUS2, CS# = ADBUS3), SPI mode 0: the chip takes
//! MOSI on the rising edge and shifts MISO out on the falling edge.
//!
//! Commands: RDID, RDSR, WRSR (with WREN or EWSR), WREN/WRDI, READ, FAST
//! READ, page program (wrapping in the page), 4 KiB / 32 KiB / 64 KiB and
//! chip erase. Block protection bits refuse erase and program over the
//! protected top fraction of the array, like most 25-series parts.

use std::collections::VecDeque;

use super::{pattern, Chip};

pub struct SpiFlash {
    mem: Vec<u8>,
    id: [u8; 3],
    page: usize,
    status: u8,
    ewsr: bool,
    clk: bool,
    cs: bool,
    /// bits of the byte being received
    inbits: u8,
    inbyte: u8,
    bitcount: u32,
    rx: Vec<u8>,
    out: u8,
    outbit: i8,
    queue: VecDeque<u8>,
    stream: Option<usize>,
    events: Vec<String>,
}

impl SpiFlash {
    pub fn new(size: usize, id: [u8; 3]) -> Self {
        SpiFlash {
            mem: (0..size).map(pattern).collect(),
            id,
            page: 256,
            status: 0,
            ewsr: false,
            clk: false,
            cs: true,
            inbits: 0,
            inbyte: 0,
            bitcount: 0,
            rx: Vec::new(),
            out: 0xFF,
            outbit: 7,
            queue: VecDeque::new(),
            stream: None,
            events: Vec::new(),
        }
    }

    /// Set the block protection bits (BP2..BP0) and SRWD as a chip fresh
    /// from a board might have them.
    pub fn with_status(mut self, status: u8) -> Self {
        self.status = status;
        self
    }

    pub fn memory(&self) -> &[u8] {
        &self.mem
    }

    fn addr(&self) -> usize {
        (u32::from_be_bytes([0, self.rx[1], self.rx[2], self.rx[3]]) as usize) % self.mem.len()
    }

    /// First protected address (BP bits protect the top 1/64 .. all).
    fn protected_from(&self) -> usize {
        let bp = (self.status >> 2) & 7;
        if bp == 0 {
            return self.mem.len();
        }
        let n = self.mem.len();
        if bp == 7 {
            0
        } else {
            n - (n >> (7 - bp)).max(1)
        }
    }

    /// A complete byte arrived from the host.
    fn byte(&mut self, b: u8) {
        self.rx.push(b);
        let cmd = self.rx[0];
        match (cmd, self.rx.len()) {
            (0x9F, 1) => self.queue.extend(self.id),
            (0x05, 1) => self.stream = None,
            (0x03, 4) => self.stream = Some(self.addr()),
            (0x0B, 5) => self.stream = Some(self.addr()),
            _ => {}
        }
    }

    fn next_out(&mut self) -> u8 {
        if let Some(b) = self.queue.pop_front() {
            return b;
        }
        match (self.rx.first(), self.stream) {
            (Some(0x05), _) => self.status,
            (Some(0x03 | 0x0B), Some(a)) => {
                self.stream = Some((a + 1) % self.mem.len());
                self.mem[a]
            }
            _ => 0xFF,
        }
    }

    /// CS# went high: execute write-type commands.
    fn end(&mut self) {
        let Some(&cmd) = self.rx.first() else {
            return;
        };
        let wel = self.status & 2 != 0;
        let n = self.rx.len();
        match cmd {
            0x06 => self.status |= 2,
            0x04 => self.status &= !2,
            0x50 => self.ewsr = true,
            0x01 if n >= 2 && (wel || self.ewsr) => {
                self.status = (self.rx[1] & 0xFC) | (self.status & 1);
                self.ewsr = false;
                self.events.push(format!("spi: status {:02X}", self.status));
            }
            0x02 if n > 4 && wel => {
                let a = self.addr();
                let base = a & !(self.page - 1);
                if a >= self.protected_from() {
                    self.events.push(format!("spi: program at {a:#x} refused"));
                } else {
                    for (i, &d) in self.rx[4..].iter().enumerate() {
                        let p = base | ((a + i) & (self.page - 1));
                        self.mem[p] &= d;
                    }
                }
                self.status &= !2;
            }
            0x20 | 0x52 | 0xD8 if n == 4 && wel => {
                let size = match cmd {
                    0x20 => 0x1000,
                    0x52 => 0x8000,
                    _ => 0x10000,
                };
                let a = self.addr() & !(size - 1);
                if a + size > self.protected_from() {
                    self.events.push(format!("spi: erase at {a:#x} refused"));
                } else {
                    self.mem[a..a + size].fill(0xFF);
                }
                self.status &= !2;
            }
            0xC7 | 0x60 if wel => {
                if self.protected_from() < self.mem.len() {
                    self.events.push("spi: chip erase refused".into());
                } else {
                    self.mem.fill(0xFF);
                }
                self.status &= !2;
            }
            _ => {}
        }
    }
}

impl Chip for SpiFlash {
    fn step(&mut self, level: u8, _dir: u8) -> bool {
        let clk = level & 1 != 0;
        let mosi = level & 2 != 0;
        let cs = level & 8 != 0;
        if cs != self.cs {
            self.cs = cs;
            if cs {
                self.end();
            } else {
                self.rx.clear();
                self.queue.clear();
                self.stream = None;
                self.inbits = 0;
                self.bitcount = 0;
                self.out = 0xFF;
                self.outbit = 7;
            }
        }
        if !cs {
            if clk && !self.clk {
                self.inbyte = self.inbyte << 1 | mosi as u8;
                self.inbits += 1;
                self.bitcount += 1;
                if self.inbits == 8 {
                    self.inbits = 0;
                    let b = self.inbyte;
                    self.byte(b);
                }
            } else if !clk && self.clk {
                if self.bitcount.is_multiple_of(8) {
                    self.out = self.next_out();
                    self.outbit = 7;
                } else {
                    self.outbit -= 1;
                }
            }
        }
        self.clk = clk;
        if cs {
            return true;
        }
        self.out >> self.outbit.max(0) & 1 != 0
    }

    fn describe(&self) -> String {
        format!("25-series SPI flash, {} KiB", self.mem.len() / 1024)
    }

    fn events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.events)
    }
}
