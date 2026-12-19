//! An AT89S51/S52 in serial programming mode on the ISP lines (SCK =
//! ADBUS0, MOSI = ADBUS1, MISO = ADBUS2, RST = ADBUS3). SPI mode 0: the part
//! takes MOSI on the rising edge and shifts MISO out on the falling edge.
//! Instructions: Programming Enable, Chip Erase, byte read/write, page
//! read/write and signature read.

use super::{pattern, Chip};

pub struct At89Target {
    mem: Vec<u8>,
    sig: [u8; 3],
    enabled: bool,
    rst: bool,
    clk: bool,
    inbyte: u8,
    inbits: u8,
    rx: Vec<u8>,
    /// byte shifted out during the next byte time
    next: u8,
    out: u8,
    outbit: u8,
    /// page read: next address
    stream: Option<usize>,
    events: Vec<String>,
}

impl At89Target {
    pub fn new(sig: [u8; 3], size: usize) -> Self {
        At89Target {
            mem: (0..size).map(pattern).collect(),
            sig,
            enabled: false,
            rst: false,
            clk: false,
            inbyte: 0,
            inbits: 0,
            rx: Vec::new(),
            next: 0xFF,
            out: 0xFF,
            outbit: 0,
            stream: None,
            events: Vec::new(),
        }
    }

    fn addr(&self) -> usize {
        ((((self.rx[1] & 0x1F) as usize) << 8) | self.rx[2] as usize) % self.mem.len()
    }

    /// A byte arrived; returns the byte to shift out next.
    fn byte(&mut self, b: u8) -> u8 {
        self.rx.push(b);
        let n = self.rx.len();
        let cmd = self.rx[0];
        if !self.enabled && cmd != 0xAC {
            self.rx.clear();
            return 0xFF;
        }
        match (cmd, n) {
            (0x30, 2) => {
                let a = (((self.rx[1] & 0x1F) as usize) << 8) % self.mem.len();
                self.stream = Some(a + 1);
                return self.mem[a];
            }
            (0x30, _) if n >= 2 + 256 => {
                self.rx.clear();
                self.stream = None;
            }
            (0x30, _) => {
                let a = self.stream.unwrap_or(0) % self.mem.len();
                self.stream = Some(a + 1);
                return self.mem[a];
            }
            (0x50, _) if n == 2 + 256 => {
                let base = (((self.rx[1] & 0x1F) as usize) << 8) % self.mem.len();
                for (i, &d) in self.rx[2..].iter().enumerate() {
                    self.mem[base + i] &= d;
                }
                self.events
                    .push(format!("at89: page 0x{base:04x} programmed"));
                self.rx.clear();
            }
            (0x50, _) => {}
            (_, 3) => {
                return match cmd {
                    0xAC if self.rx[1] == 0x53 => 0x69,
                    0x20 => self.mem[self.addr()],
                    0x28 => self.sig.get(self.rx[1] as usize & 3).copied().unwrap_or(0),
                    _ => 0xFF,
                }
            }
            (_, 4) => {
                match (cmd, self.rx[1]) {
                    (0xAC, 0x53) => self.enabled = true,
                    (0xAC, b1) if b1 & 0xE0 == 0x80 => {
                        self.mem.fill(0xFF);
                        self.events.push("at89: chip erase".into());
                    }
                    (0x40, _) => {
                        let a = self.addr();
                        self.mem[a] &= self.rx[3];
                    }
                    _ => {}
                }
                self.rx.clear();
            }
            _ => {}
        }
        0xFF
    }
}

impl Chip for At89Target {
    fn step(&mut self, level: u8, _dir: u8) -> bool {
        let clk = level & 1 != 0;
        let mosi = level & 2 != 0;
        let rst = level & 8 != 0;
        if rst != self.rst {
            self.rst = rst;
            self.enabled = false;
            self.rx.clear();
            self.inbits = 0;
            self.out = 0xFF;
            self.next = 0xFF;
            self.outbit = 0;
        }
        if rst {
            if clk && !self.clk {
                self.inbyte = self.inbyte << 1 | mosi as u8;
                self.inbits += 1;
                if self.inbits == 8 {
                    self.inbits = 0;
                    let b = self.inbyte;
                    self.next = self.byte(b);
                }
            } else if !clk && self.clk {
                if self.inbits == 0 {
                    self.out = self.next;
                    self.outbit = 0;
                } else {
                    self.outbit += 1;
                }
            }
        }
        self.clk = clk;
        rst && (self.out << self.outbit) & 0x80 != 0
    }

    fn describe(&self) -> String {
        format!(
            "AT89S5x in serial programming mode, {} KiB",
            self.mem.len() / 1024
        )
    }

    fn events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.events)
    }
}
