//! A Serial Wire Debug target with an STM32-like memory map, for testing the
//! SWD link and the STM32 flash routines without hardware.
//!
//! The debug port follows ADIv5: a line reset and the JTAG-to-SWD sequence
//! select the port, requests are checked for parity, stop and park bits,
//! AP reads are posted, sticky flags block AP traffic until cleared through
//! ABORT, and with overrun detection the data phase is always clocked. The
//! target changes SWDIO on the rising clock edge.
//!
//! The memory side models one flash controller of each generation (F1, F4,
//! G0) far enough to catch wrong unlock, erase and programming sequences:
//! locked registers ignore writes, programming over data that is not blank
//! fails on F1/G0, read protection turns flash reads into bus errors and is
//! applied from the option bytes at a system reset.

use super::{pattern, Chip};
use crate::stm32::Series;

const BSY_F1: u32 = 1;
const KEY1: u32 = 0x4567_0123;
const KEY2: u32 = 0xCDEF_89AB;
const OPTKEY1: u32 = 0x0819_2A3B;
const OPTKEY2: u32 = 0x4C5D_6E7F;
const FLASH: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// protocol error: wait for a line reset
    Lockout,
    /// after a line reset: wait for an idle bit
    Reset,
    Idle,
    /// clock `n` of a packet (the start bit is clock 0)
    Packet(u32),
}

pub struct SwdTarget {
    clk: bool,
    swd: bool,
    pending_switch: bool,
    hist: u16,
    ones: u32,
    phase: Phase,
    out: Option<bool>,
    req: u8,
    ack: u8,
    rdata: u32,
    wdata: u64,
    // DP
    dpidr: u32,
    ctrl: u32,
    select: u32,
    rdbuff: u32,
    // AP
    csw: u32,
    tar: u32,
    mem: Box<dyn Target>,
}

/// The chip behind the debug port: memory seen through the MEM-AP (AP 0)
/// and an optional vendor access port at AP 1.
trait Target: Send {
    /// a word at an aligned address; None = bus error
    fn read(&mut self, addr: u32) -> Option<u32>;
    /// false = bus error
    fn write(&mut self, addr: u32, size: u32, value: u32) -> bool;
    fn ap1_read(&mut self, _reg: u32) -> u32 {
        0
    }
    fn ap1_write(&mut self, _reg: u32, _value: u32) {}
    fn protect(&mut self);
    fn describe(&self) -> String;
}

const STICKYORUN: u32 = 1 << 1;
const STICKYERR: u32 = 1 << 5;
const WDATAERR: u32 = 1 << 7;

impl SwdTarget {
    pub fn stm32(series: Series, flash: usize) -> Self {
        let dpidr = if series == Series::G0 {
            0x0BC1_1477
        } else {
            0x1BA0_1477
        };
        Self::with(dpidr, Box::new(Stm32Model::new(series, flash)))
    }

    /// An nRF52 with its CTRL-AP; `flash` bytes in 4 KiB pages.
    pub fn nrf52(part: u32, flash: usize) -> Self {
        Self::with(0x2BA0_1477, Box::new(NrfModel::new(part, flash, 4096)))
    }

    /// An nRF51 (1 KiB pages, no CTRL-AP).
    pub fn nrf51(flash: usize) -> Self {
        Self::with(0x0BB1_1477, Box::new(NrfModel::new(0, flash, 1024)))
    }

    fn with(dpidr: u32, mem: Box<dyn Target>) -> Self {
        SwdTarget {
            clk: false,
            swd: false,
            pending_switch: false,
            hist: 0,
            ones: 0,
            phase: Phase::Lockout,
            out: None,
            req: 0,
            ack: 0,
            rdata: 0,
            wdata: 0,
            dpidr,
            ctrl: 0,
            select: 0,
            rdbuff: 0,
            csw: 0x0300_0040,
            tar: 0,
            mem,
        }
    }

    /// Turn on read protection (STM32 level 1, nRF APPROTECT / PALL).
    pub fn protect(&mut self) {
        self.mem.protect();
    }

    fn edge(&mut self, b: bool) {
        self.hist = self.hist >> 1 | (b as u16) << 15;
        self.ones = if b { self.ones + 1 } else { 0 };
        if self.ones >= 50 {
            if self.pending_switch {
                self.swd = true;
                self.pending_switch = false;
            }
            self.phase = Phase::Reset;
            self.out = None;
            return;
        }
        if !self.swd {
            if self.hist == 0xE79E {
                self.pending_switch = true;
            }
            return;
        }
        match self.phase {
            Phase::Lockout => {}
            Phase::Reset => {
                if !b {
                    self.phase = Phase::Idle;
                }
            }
            Phase::Idle => {
                if b {
                    self.req = 1;
                    self.phase = Phase::Packet(0);
                }
            }
            Phase::Packet(n) => {
                let n = n + 1;
                self.phase = Phase::Packet(n);
                self.packet(n, b);
            }
        }
    }

    fn packet(&mut self, n: u32, b: bool) {
        let read = self.req & 4 != 0;
        let ok = self.ack == 1;
        match n {
            1..=7 => {
                self.req |= (b as u8) << n;
                if n == 7 {
                    self.request();
                }
            }
            8..=10 => self.out = Some(self.ack >> (n - 8) & 1 != 0),
            11 if read && ok => self.out = Some(self.rdata & 1 != 0),
            11 => {
                self.out = None;
                if !ok && self.ctrl & 1 == 0 {
                    // without overrun detection there is no data phase
                    self.phase = Phase::Idle;
                }
            }
            12..=42 if read && ok => self.out = Some(self.rdata >> (n - 11) & 1 != 0),
            43 if read && ok => self.out = Some(self.rdata.count_ones() & 1 != 0),
            44 if read => self.out = None,
            13..=44 => self.wdata |= (b as u64) << (n - 13),
            45 => {
                if !read && ok {
                    let v = self.wdata as u32;
                    if (v.count_ones() & 1 != 0) != b {
                        self.ctrl |= WDATAERR;
                    } else {
                        self.write(v);
                    }
                }
                self.phase = Phase::Idle;
            }
            _ => {}
        }
    }

    /// Decode a complete request header, pick the ACK and fetch read data.
    fn request(&mut self) {
        let r = self.req;
        let parity = (r >> 1 & 1) ^ (r >> 2 & 1) ^ (r >> 3 & 1) ^ (r >> 4 & 1);
        if r & 1 == 0 || r >> 6 & 1 != 0 || r >> 7 & 1 == 0 || parity != r >> 5 & 1 {
            self.phase = Phase::Lockout;
            self.out = None;
            return;
        }
        let ap = r & 2 != 0;
        let read = r & 4 != 0;
        let reg = (r >> 3 & 3) << 2;
        self.wdata = 0;
        let sticky = self.ctrl & (STICKYERR | STICKYORUN | WDATAERR) != 0;
        let allowed = !ap && (read && reg != 0xC || !read && reg == 0);
        if sticky && !allowed {
            self.ack = 4;
            return;
        }
        self.ack = 1;
        if !read {
            return;
        }
        self.rdata = if ap {
            let v = self.rdbuff;
            self.rdbuff = self.ap_read(reg);
            v
        } else {
            match reg {
                0x0 => self.dpidr,
                0x4 => {
                    let req = self.ctrl & 0x5000_0000;
                    (self.ctrl & !0xA000_0000) | req << 1
                }
                _ => self.rdbuff,
            }
        };
    }

    fn step_tar(&mut self, size: u32) {
        if self.csw >> 4 & 3 == 1 {
            self.tar = (self.tar & !0x3FF) | (self.tar.wrapping_add(size) & 0x3FF);
        }
    }

    fn size(&self) -> u32 {
        1 << (self.csw & 7).min(2)
    }

    fn ap_read(&mut self, reg: u8) -> u32 {
        let addr = (self.select >> 4 & 0xF) << 4 | reg as u32;
        match self.select >> 24 {
            0 => {}
            1 => return self.mem.ap1_read(addr),
            _ => return 0,
        }
        match addr {
            0x00 => self.csw | 0x40,
            0x04 => self.tar,
            0x0C => {
                let size = self.size();
                let lane = (self.tar & 3) * 8;
                let v = match self.mem.read(self.tar & !3) {
                    Some(w) => match size {
                        4 => w,
                        2 => w & (0xFFFF << lane),
                        _ => w & (0xFF << lane),
                    },
                    None => {
                        self.ctrl |= STICKYERR;
                        0
                    }
                };
                self.step_tar(size);
                v
            }
            0xFC => 0x2477_0011,
            _ => 0,
        }
    }

    fn write(&mut self, v: u32) {
        let ap = self.req & 2 != 0;
        let reg = (self.req >> 3 & 3) << 2;
        if !ap {
            match reg {
                0x0 => {
                    if v & 4 != 0 {
                        self.ctrl &= !STICKYERR;
                    }
                    if v & 8 != 0 {
                        self.ctrl &= !WDATAERR;
                    }
                    if v & 16 != 0 {
                        self.ctrl &= !STICKYORUN;
                    }
                }
                0x4 => self.ctrl = (self.ctrl & 0xA2) | (v & 0x5000_0F01),
                0x8 => self.select = v,
                _ => {}
            }
            return;
        }
        let addr = (self.select >> 4 & 0xF) << 4 | reg as u32;
        match self.select >> 24 {
            0 => {}
            1 => return self.mem.ap1_write(addr, v),
            _ => return,
        }
        match addr {
            0x00 => self.csw = v & 0xFF00_0037,
            0x04 => self.tar = v,
            0x0C => {
                let size = self.size();
                let lane = (self.tar & 3) * 8;
                let val = match size {
                    4 => v,
                    2 => v >> lane & 0xFFFF,
                    _ => v >> lane & 0xFF,
                };
                if !self.mem.write(self.tar, size, val) {
                    self.ctrl |= STICKYERR;
                }
                self.step_tar(size);
            }
            _ => {}
        }
    }
}

impl Chip for SwdTarget {
    fn step(&mut self, level: u8, _dir: u8) -> bool {
        let clk = level & 1 != 0;
        let host = level & 2 != 0;
        if clk && !self.clk {
            self.edge(host);
        }
        self.clk = clk;
        if level & 8 != 0 {
            // the socket passes MISO only while CS# is low
            return true;
        }
        self.out.unwrap_or(host)
    }

    fn describe(&self) -> String {
        format!("SWD target, {}", self.mem.describe())
    }
}

/// nRF51/nRF52: NVMC flash controller, FICR identity, UICR, and on nRF52
/// the CTRL-AP that erases a protected chip.
struct NrfModel {
    part: u32,
    page: usize,
    flash: Vec<u8>,
    uicr: Vec<u8>,
    config: u32,
    busy: u32,
    protected: bool,
    erase_status: u32,
}

const NVMC: u32 = 0x4001_E000;

impl NrfModel {
    fn new(part: u32, size: usize, page: usize) -> Self {
        NrfModel {
            part,
            page,
            flash: (0..size).map(pattern).collect(),
            uicr: vec![0xFF; 0x400],
            config: 0,
            busy: 0,
            protected: false,
            erase_status: 0,
        }
    }

    fn nrf52(&self) -> bool {
        self.part != 0
    }

    fn erase_all(&mut self) {
        self.flash.fill(0xFF);
        self.uicr.fill(0xFF);
        self.busy = 3;
        if !self.nrf52() {
            // PALL lives in the UICR
            self.protected = false;
        }
    }
}

impl Target for NrfModel {
    fn read(&mut self, a: u32) -> Option<u32> {
        let n = self.flash.len() as u32;
        let word = |m: &[u8], i: usize| u32::from_le_bytes(m[i..i + 4].try_into().unwrap());
        if self.protected && self.nrf52() {
            // the MEM-AP is closed off completely
            return None;
        }
        if a < n {
            // nRF51 PALL: code memory reads as zero
            return Some(if self.protected {
                0
            } else {
                word(&self.flash, a as usize)
            });
        }
        if (0x1000_1000..0x1000_1400).contains(&a) {
            return Some(word(&self.uicr, (a - 0x1000_1000) as usize));
        }
        Some(match a {
            0x1000_0010 => self.page as u32,
            0x1000_0014 => n / self.page as u32,
            0x1000_0100 if self.nrf52() => self.part,
            0x1000_0110 if self.nrf52() => n / 1024,
            0xE000_ED00 => {
                if self.nrf52() {
                    0x410F_C241
                } else {
                    0x410C_C200
                }
            }
            _ if a == NVMC + 0x400 => {
                if self.busy > 0 {
                    self.busy -= 1;
                    0
                } else {
                    1
                }
            }
            _ if a == NVMC + 0x504 => self.config,
            _ => 0,
        })
    }

    fn write(&mut self, a: u32, size: u32, v: u32) -> bool {
        if self.protected && self.nrf52() {
            return false;
        }
        let n = self.flash.len() as u32;
        let in_uicr = (0x1000_1000..0x1000_1400).contains(&a);
        if a < n || in_uicr {
            // programming only clears bits, one word at a time, with WEN
            if self.config != 1 || size != 4 || !a.is_multiple_of(4) {
                return true;
            }
            let (mem, i) = if in_uicr {
                (&mut self.uicr, (a - 0x1000_1000) as usize)
            } else {
                (&mut self.flash, a as usize)
            };
            for (k, b) in v.to_le_bytes().iter().enumerate() {
                mem[i + k] &= b;
            }
            self.busy = 1;
            return true;
        }
        match a {
            _ if a == NVMC + 0x504 => self.config = v & 3,
            _ if a == NVMC + 0x50C && v & 1 != 0 && self.config == 2 => self.erase_all(),
            _ => {}
        }
        true
    }

    fn ap1_read(&mut self, reg: u32) -> u32 {
        if !self.nrf52() {
            return 0;
        }
        match reg {
            0x08 => {
                if self.erase_status > 0 {
                    self.erase_status -= 1;
                    1
                } else {
                    0
                }
            }
            0x0C => !self.protected as u32,
            0xFC => 0x0288_0000,
            _ => 0,
        }
    }

    fn ap1_write(&mut self, reg: u32, v: u32) {
        if !self.nrf52() {
            return;
        }
        match reg {
            0x04 if v & 1 != 0 => {
                self.erase_all();
                self.erase_status = 3;
            }
            // RESET: a reset after ERASEALL comes up unprotected
            0x00 if v & 1 == 0 && self.uicr[0x208..0x20C] == [0xFF; 4] => {
                self.protected = false;
            }
            _ => {}
        }
    }

    fn protect(&mut self) {
        self.protected = true;
        if self.nrf52() {
            // UICR APPROTECT
            self.uicr[0x208..0x20C].copy_from_slice(&[0; 4]);
        } else {
            // UICR RBPCONF PALL
            self.uicr[0x005] = 0;
        }
    }

    fn describe(&self) -> String {
        format!(
            "nRF5 model ({}), {} KiB flash",
            if self.nrf52() { "nRF52" } else { "nRF51" },
            self.flash.len() / 1024
        )
    }
}

/// Memory map and flash controller of the modelled chip.
impl Target for Stm32Model {
    fn read(&mut self, addr: u32) -> Option<u32> {
        Stm32Model::read(self, addr)
    }

    fn write(&mut self, addr: u32, size: u32, value: u32) -> bool {
        Stm32Model::write(self, addr, size, value)
    }

    fn protect(&mut self) {
        self.opt_rdp = 0xBB;
        self.protected = true;
    }

    fn describe(&self) -> String {
        format!(
            "STM32 {:?} model, {} KiB flash",
            self.series,
            self.flash.len() / 1024
        )
    }
}

struct Stm32Model {
    series: Series,
    flash: Vec<u8>,
    /// read protection in effect (loaded from `opt_rdp` at reset)
    protected: bool,
    opt_rdp: u8,
    locked: bool,
    key: u8,
    opt_locked: bool,
    optkey: u8,
    cr: u32,
    sr: u32,
    busy: u32,
    pending: Option<(u32, u32)>,
    halted: bool,
    demcr: u32,
}

impl Stm32Model {
    fn new(series: Series, size: usize) -> Self {
        Stm32Model {
            series,
            flash: (0..size).map(pattern).collect(),
            protected: false,
            opt_rdp: if series == Series::F1 { 0xA5 } else { 0xAA },
            locked: true,
            key: 0,
            opt_locked: true,
            optkey: 0,
            cr: 0,
            sr: 0,
            busy: 0,
            pending: None,
            halted: false,
            demcr: 0,
        }
    }

    fn base(&self) -> u32 {
        if self.series == Series::F4 {
            0x4002_3C00
        } else {
            0x4002_2000
        }
    }

    /// (KEYR, OPTKEYR, SR, CR) offsets
    fn offsets(&self) -> (u32, u32, u32, u32) {
        match self.series {
            Series::F1 | Series::F4 => (4, 8, 0xC, 0x10),
            Series::G0 => (8, 0xC, 0x10, 0x14),
        }
    }

    fn bsy(&self) -> u32 {
        if self.series == Series::F1 {
            BSY_F1
        } else {
            1 << 16
        }
    }

    fn lock_bit(&self) -> u32 {
        if self.series == Series::F1 {
            1 << 7
        } else {
            1 << 31
        }
    }

    fn strt(&self) -> u32 {
        if self.series == Series::F1 {
            1 << 6
        } else {
            1 << 16
        }
    }

    fn unprotected_value(&self) -> u8 {
        if self.series == Series::F1 {
            0xA5
        } else {
            0xAA
        }
    }

    fn reset(&mut self) {
        self.protected = self.opt_rdp != self.unprotected_value();
        self.locked = true;
        self.opt_locked = true;
        self.key = 0;
        self.optkey = 0;
        self.cr = 0;
        self.pending = None;
        self.halted = self.demcr & 1 != 0;
    }

    fn read(&mut self, a: u32) -> Option<u32> {
        let n = self.flash.len() as u32;
        if (FLASH..FLASH + n).contains(&a) {
            if self.protected {
                return None;
            }
            let i = (a - FLASH) as usize;
            return Some(u32::from_le_bytes(self.flash[i..i + 4].try_into().unwrap()));
        }
        let kb = n / 1024;
        let (_, _, sr, cr) = self.offsets();
        let base = self.base();
        Some(match (self.series, a) {
            (_, 0xE000_ED00) => match self.series {
                Series::F1 => 0x411F_C231,
                Series::F4 => 0x410F_C241,
                Series::G0 => 0x410C_C601,
            },
            (_, 0xE000_EDF0) => (self.halted as u32) << 17 | 1,
            (Series::F1, 0xE004_2000) => 0x2000_0410,
            (Series::F4, 0xE004_2000) => 0x1000_0413,
            (Series::G0, 0x4001_5800) => 0x2000_0460,
            (Series::G0, 0xE004_2000) => return None,
            (Series::F1, 0x1FFF_F7E0) => kb,
            (Series::F4, 0x1FFF_7A20) => kb << 16,
            (Series::G0, 0x1FFF_75E0) => kb,
            _ if a == base + sr => {
                if self.busy > 0 {
                    self.busy -= 1;
                    self.sr | self.bsy()
                } else {
                    self.sr
                }
            }
            _ if a == base + cr => {
                let mut v = self.cr;
                if self.locked {
                    v |= self.lock_bit();
                }
                match self.series {
                    Series::F1 if !self.opt_locked => v |= 1 << 9,
                    Series::G0 if self.opt_locked => v |= 1 << 30,
                    _ => {}
                }
                v
            }
            (Series::F4, 0x4002_3C14) => {
                (self.opt_rdp as u32) << 8 | 0x0FFF_00EC | self.opt_locked as u32
            }
            (Series::G0, 0x4002_2020) => 0xFFFF_FE00 | self.opt_rdp as u32,
            _ => 0,
        })
    }

    fn mass_erase(&mut self) {
        self.flash.fill(0xFF);
        self.busy = 3;
    }

    /// Returns false for a bus error.
    fn write(&mut self, a: u32, size: u32, v: u32) -> bool {
        let n = self.flash.len() as u32;
        let base = self.base();
        let (keyr, optkeyr, sr, cr) = self.offsets();
        if (FLASH..FLASH + n).contains(&a) {
            self.program(a, size, v);
            return true;
        }
        match a {
            0xE000_EDF0 if v >> 16 == 0xA05F => self.halted = v & 2 != 0,
            0xE000_EDFC => self.demcr = v,
            0xE000_ED0C if v >> 16 == 0x05FA && v & 4 != 0 => self.reset(),
            _ if a == base + keyr => {
                match (self.key, v) {
                    (0, KEY1) => self.key = 1,
                    (1, KEY2) => {
                        self.key = 2;
                        self.locked = false;
                    }
                    // a wrong key locks the controller until reset
                    _ => {
                        self.key = 9;
                        self.locked = true;
                        return false;
                    }
                }
            }
            _ if a == base + optkeyr => {
                let (k1, k2) = if self.series == Series::F1 {
                    (KEY1, KEY2)
                } else {
                    (OPTKEY1, OPTKEY2)
                };
                if self.locked {
                    return false;
                }
                match (self.optkey, v) {
                    (0, x) if x == k1 => self.optkey = 1,
                    (1, x) if x == k2 => {
                        self.optkey = 2;
                        self.opt_locked = false;
                    }
                    _ => {
                        self.optkey = 9;
                        return false;
                    }
                }
            }
            _ if a == base + sr => self.sr &= !(v & 0xFFFF),
            _ if a == base + cr => self.control(v),
            0x4002_3C14 if self.series == Series::F4 && !self.opt_locked => {
                if v & 1 != 0 {
                    self.opt_locked = true;
                }
                if v & 2 != 0 {
                    let rdp = (v >> 8) as u8;
                    if self.protected && rdp == 0xAA {
                        self.mass_erase();
                    }
                    self.opt_rdp = rdp;
                    self.busy = 3;
                }
            }
            0x4002_2020 if self.series == Series::G0 && !self.opt_locked => {
                // held until OPTSTRT
                self.pending = Some((a, v));
            }
            0x1FFF_F800 if self.series == Series::F1 => {
                // the option byte must be erased (FF) before it is written
                if self.cr & (1 << 4) == 0 || self.opt_locked || size != 2 || self.opt_rdp != 0xFF {
                    self.sr |= 1 << 2;
                } else {
                    self.opt_rdp = v as u8;
                    self.busy = 1;
                }
            }
            _ => {}
        }
        true
    }

    fn control(&mut self, v: u32) {
        if v & self.lock_bit() != 0 {
            self.locked = true;
            self.opt_locked = true;
            self.key = 0;
            self.optkey = 0;
            self.cr = 0;
            return;
        }
        if self.locked {
            return;
        }
        let strt = self.strt();
        let mer = match self.series {
            Series::F1 => 1 << 2,
            _ => (1 << 2) | (1 << 15),
        };
        match self.series {
            Series::F1 => {
                if v & strt != 0 && v & mer != 0 {
                    self.mass_erase();
                }
                // option byte erase: protected parts erase their flash too
                if v & strt != 0 && v & (1 << 5) != 0 && !self.opt_locked {
                    if self.protected {
                        self.flash.fill(0xFF);
                    }
                    self.opt_rdp = 0xFF;
                    self.busy = 3;
                }
                if v & (1 << 9) == 0 {
                    self.opt_locked = true;
                }
            }
            Series::F4 => {
                if v & strt != 0 && v & mer != 0 {
                    self.mass_erase();
                }
            }
            Series::G0 => {
                if v & strt != 0 && v & mer != 0 {
                    self.mass_erase();
                }
                if v & (1 << 17) != 0 && !self.opt_locked {
                    if let Some((_, optr)) = self.pending.take() {
                        let rdp = optr as u8;
                        if self.protected && rdp == 0xAA {
                            self.flash.fill(0xFF);
                        }
                        self.opt_rdp = rdp;
                    }
                    self.busy = 3;
                }
                if v & (1 << 27) != 0 {
                    self.reset();
                    return;
                }
            }
        }
        self.cr = v & !strt & !(1 << 17);
    }

    fn program(&mut self, a: u32, size: u32, v: u32) {
        let i = (a - FLASH) as usize;
        if self.locked || self.cr & 1 == 0 {
            // programming sequence error
            self.sr |= if self.series == Series::F1 {
                1 << 2
            } else {
                1 << 7
            };
            return;
        }
        if self.protected {
            self.sr |= 1 << 4;
            return;
        }
        match self.series {
            Series::F1 => {
                let old = u16::from_le_bytes([self.flash[i], self.flash[i + 1]]);
                if size != 2 || (old != 0xFFFF && v != 0) {
                    self.sr |= 1 << 2;
                    return;
                }
                self.flash[i..i + 2].copy_from_slice(&(v as u16).to_le_bytes());
            }
            Series::F4 => {
                if size != 4 || self.cr >> 8 & 3 != 2 {
                    self.sr |= 1 << 6;
                    return;
                }
                for (k, b) in v.to_le_bytes().iter().enumerate() {
                    self.flash[i + k] &= b;
                }
            }
            Series::G0 => {
                if size != 4 {
                    self.sr |= 1 << 6;
                    return;
                }
                match self.pending.take() {
                    None if a.is_multiple_of(8) => {
                        self.pending = Some((a, v));
                        return;
                    }
                    None => {
                        self.sr |= 1 << 5;
                        return;
                    }
                    Some((first, w0)) if first + 4 == a => {
                        let j = (first - FLASH) as usize;
                        if self.flash[j..j + 8].iter().any(|&b| b != 0xFF) {
                            self.sr |= 1 << 3;
                            return;
                        }
                        self.flash[j..j + 4].copy_from_slice(&w0.to_le_bytes());
                        self.flash[j + 4..j + 8].copy_from_slice(&v.to_le_bytes());
                    }
                    Some(_) => {
                        self.sr |= 1 << 7;
                        return;
                    }
                }
            }
        }
        self.busy = 1;
    }
}
