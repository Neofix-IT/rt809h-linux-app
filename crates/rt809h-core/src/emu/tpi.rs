//! An ATtiny4/5/9/10 on its TPI lines: TPICLK = ADBUS0, TPIDATA = MOSI
//! (ADBUS1, through a resistor) and MISO (ADBUS2), RESET = ADBUS3 (low =
//! programming). Frames are received on the rising and sent on the falling
//! clock edge; answers follow after the guard time set in TPIPCR.

use super::{pattern, Chip};

const KEY: [u8; 8] = [0xFF, 0x88, 0xD8, 0xCD, 0x45, 0xAB, 0x89, 0x12];

pub struct TpiTarget {
    flash: Vec<u8>,
    config: u8,
    lock: u8,
    sig: [u8; 3],
    nvmen: bool,
    nvmcmd: u8,
    busy: u8,
    pr: u16,
    gt: u8,
    latch: u8,
    reset: bool,
    clk: bool,
    idle: u32,
    /// frame being received: bits so far
    rx: Vec<bool>,
    /// instruction waiting for operand bytes
    pending: Option<(u8, Vec<u8>)>,
    /// frame being sent: idle bits first, then the frame
    tx: Vec<bool>,
    drive_low: bool,
    events: Vec<String>,
}

impl TpiTarget {
    pub fn new(sig: [u8; 3], size: usize) -> Self {
        TpiTarget {
            flash: (0..size).map(pattern).collect(),
            config: 0xFF,
            lock: 0xFF,
            sig,
            nvmen: false,
            nvmcmd: 0,
            busy: 0,
            pr: 0,
            gt: 0,
            latch: 0xFF,
            reset: true,
            clk: false,
            idle: 0,
            rx: Vec::new(),
            pending: None,
            tx: Vec::new(),
            drive_low: false,
            events: Vec::new(),
        }
    }

    fn reply(&mut self, b: u8) {
        let guard = [128, 64, 32, 16, 8, 4, 2, 0][self.gt as usize & 7] + 2;
        let mut bits = vec![true; guard];
        bits.push(false);
        let mut p = false;
        for i in 0..8 {
            let v = b >> i & 1 != 0;
            p ^= v;
            bits.push(v);
        }
        bits.extend([p, true, true]);
        // sent from the last bit, so reverse
        bits.reverse();
        self.tx = bits;
    }

    fn load(&mut self, a: u16) -> u8 {
        match a {
            0x4000.. => self
                .flash
                .get((a - 0x4000) as usize)
                .copied()
                .unwrap_or(0xFF),
            0x3F00 => self.lock,
            0x3F40 => self.config,
            0x3FC0..=0x3FC2 => self.sig[(a - 0x3FC0) as usize],
            _ => 0xFF,
        }
    }

    fn store(&mut self, a: u16, v: u8) {
        if !self.nvmen {
            return;
        }
        match self.nvmcmd {
            0x10 if a >= 0x4000 => {
                self.flash.fill(0xFF);
                self.config = 0xFF;
                self.lock = 0xFF;
                self.events.push("tpi: chip erase".into());
                self.busy = 3;
            }
            0x14 if (0x3F40..0x3F80).contains(&a) => {
                self.config = 0xFF;
                self.busy = 3;
            }
            0x1D if a & 1 == 0 => self.latch = v,
            0x1D => {
                let lo = self.latch;
                match a - 1 {
                    0x3F40 => self.config &= lo,
                    w if w >= 0x4000 => {
                        let i = (w - 0x4000) as usize;
                        if i + 1 < self.flash.len() {
                            self.flash[i] &= lo;
                            self.flash[i + 1] &= v;
                        }
                    }
                    _ => {}
                }
                self.latch = 0xFF;
                self.busy = 2;
            }
            _ => {}
        }
    }

    fn frame(&mut self, b: u8) {
        if let Some((ins, mut ops)) = self.pending.take() {
            ops.push(b);
            let need = if ins == 0xE0 { 8 } else { 1 };
            if ops.len() < need {
                self.pending = Some((ins, ops));
                return;
            }
            match ins {
                0xE0 => {
                    self.nvmen = ops == KEY;
                }
                0x68 => self.pr = (self.pr & 0xFF00) | b as u16,
                0x69 => self.pr = (self.pr & 0x00FF) | (b as u16) << 8,
                0x60 | 0x64 => {
                    let a = self.pr;
                    self.store(a, b);
                    if ins == 0x64 {
                        self.pr = self.pr.wrapping_add(1);
                    }
                }
                0xC2 => self.gt = b & 7,
                0xC0..=0xCF => {}
                i if i & 0x90 == 0x90 => {
                    let a = (i & 0x0F) | ((i >> 1) & 0x30);
                    if a == 0x33 {
                        self.nvmcmd = b;
                    }
                }
                _ => {}
            }
            return;
        }
        match b {
            0x20 | 0x24 => {
                let v = self.load(self.pr);
                if b == 0x24 {
                    self.pr = self.pr.wrapping_add(1);
                }
                self.reply(v);
            }
            0x80..=0x8F => {
                let v = match b & 0x0F {
                    0x00 => (self.nvmen as u8) << 1,
                    0x02 => self.gt,
                    0x0F => 0x80,
                    _ => 0,
                };
                self.reply(v);
            }
            i if i & 0x90 == 0x10 => {
                let a = (i & 0x0F) | ((i >> 1) & 0x30);
                let v = if a == 0x32 {
                    if self.busy > 0 {
                        self.busy -= 1;
                        0x80
                    } else {
                        0
                    }
                } else {
                    0
                };
                self.reply(v);
            }
            _ => self.pending = Some((b, Vec::new())),
        }
    }
}

impl Chip for TpiTarget {
    fn step(&mut self, level: u8, _dir: u8) -> bool {
        let clk = level & 1 != 0;
        let mosi = level & 2 != 0;
        let reset = level & 8 != 0;
        if reset != self.reset {
            self.reset = reset;
            self.nvmen = false;
            self.idle = 0;
            self.rx.clear();
            self.tx.clear();
            self.pending = None;
            self.gt = 0;
            self.drive_low = false;
        }
        if !reset {
            if clk && !self.clk && self.tx.is_empty() {
                if self.rx.is_empty() {
                    if mosi {
                        self.idle += 1;
                    } else if self.idle >= 16 {
                        self.rx.push(false);
                    }
                } else {
                    self.rx.push(mosi);
                    if self.rx.len() == 12 {
                        let f = std::mem::take(&mut self.rx);
                        let data = (0..8).fold(0u8, |a, i| a | (f[1 + i] as u8) << i);
                        let parity = (0..8).fold(false, |p, i| p ^ f[1 + i]);
                        if f[9] == parity && f[10] && f[11] {
                            self.frame(data);
                        } else {
                            self.events.push("tpi: frame error".into());
                        }
                    }
                }
            } else if !clk && self.clk {
                match self.tx.pop() {
                    Some(b) => self.drive_low = !b,
                    None => self.drive_low = false,
                }
            }
        }
        self.clk = clk;
        mosi && !self.drive_low
    }

    fn describe(&self) -> String {
        format!("ATtiny on TPI, {} bytes flash", self.flash.len())
    }

    fn events(&mut self) -> Vec<String> {
        std::mem::take(&mut self.events)
    }
}
