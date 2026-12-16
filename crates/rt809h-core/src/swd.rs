//! ARM Serial Wire Debug on the MPSSE engine.
//!
//! The RT809H has no debug port, so SWD runs on the socket's SPI routing,
//! wired like the UPDI link: SCK (flash pin 6) drives SWCLK, MOSI (flash
//! pin 5) drives SWDIO through 1 kΩ and MISO (flash pin 2) reads SWDIO
//! directly. While the target drives SWDIO the host keeps sending ones, which
//! the target overrides through the resistor. Data goes out on the falling
//! clock edge and is sampled on the rising edge (as the target changes its
//! output on the rising edge, a sample sees the bit of the previous clock).
//!
//! Every transaction is packed into 48 clocks (46 protocol clocks plus two
//! idle clocks), so many of them can be queued in one USB transfer and their
//! acknowledgements checked afterwards. The protocol follows the ARM Debug
//! Interface v5 specification (SW-DP, MEM-AP).

use crate::i2c::Link;
use crate::{Error, Result};

/// DP registers (address bits A[3:2])
pub mod dp {
    pub const DPIDR: u8 = 0x0;
    pub const ABORT: u8 = 0x0;
    pub const CTRL_STAT: u8 = 0x4;
    pub const SELECT: u8 = 0x8;
    pub const RDBUFF: u8 = 0xC;
}

/// MEM-AP registers (bank 0)
pub mod ap {
    pub const CSW: u8 = 0x0;
    pub const TAR: u8 = 0x4;
    pub const DRW: u8 = 0xC;
}

const ACK_OK: u8 = 1;
const ACK_WAIT: u8 = 2;
const ACK_FAULT: u8 = 4;

/// CSW: 32-bit accesses, single auto-increment, privileged data access.
const CSW_WORD: u32 = 0x2300_0012;
/// CSW: 16-bit accesses, single auto-increment.
const CSW_HALF: u32 = 0x2300_0011;
/// The address auto-increment of a MEM-AP may wrap at 1 KiB boundaries.
const TAR_WRAP: u32 = 0x400;
/// CTRL/STAT bits
const ORUNDETECT: u32 = 1 << 0;
const STICKYORUN: u32 = 1 << 1;
const STICKYERR: u32 = 1 << 5;
/// Transactions per USB transfer.
const BATCH: usize = 512;

// MPSSE
const OUT_BYTES: u8 = 0x19; // out on -ve edge, LSB first
const IO_BYTES: u8 = 0x39; // out on -ve edge, in on +ve edge, LSB first
const GPIO_LOW: u8 = 0x80;
const DIR: u8 = 0x0B;
/// SWDIO high, SWCLK low, CS low (the socket passes MISO only while CS# is low)
const IDLE: u8 = 0x02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Read,
    Write(u32),
}

#[derive(Debug, Clone, Copy)]
struct Txn {
    ap: bool,
    reg: u8,
    op: Op,
}

impl Txn {
    fn request(&self) -> u8 {
        let a = (self.reg >> 2) & 3;
        let ap = self.ap as u8;
        let rnw = matches!(self.op, Op::Read) as u8;
        let parity = (ap ^ rnw ^ (a & 1) ^ (a >> 1)) & 1;
        // start, APnDP, RnW, A2, A3, parity, stop (0), park (1)
        1 | ap << 1 | rnw << 2 | (a & 1) << 3 | (a >> 1) << 4 | parity << 5 | 1 << 7
    }

    /// The 48 host clocks of the transaction, as 6 bytes LSB first.
    fn encode(&self) -> [u8; 6] {
        let mut bits = [true; 48];
        let req = self.request();
        for (i, b) in bits.iter_mut().take(8).enumerate() {
            *b = req >> i & 1 != 0;
        }
        if let Op::Write(v) = self.op {
            for i in 0..32 {
                bits[13 + i] = v >> i & 1 != 0;
            }
            bits[45] = v.count_ones() & 1 != 0;
        }
        bits[46] = false;
        bits[47] = false;
        let mut out = [0u8; 6];
        for (i, b) in bits.iter().enumerate() {
            if *b {
                out[i / 8] |= 1 << (i % 8);
            }
        }
        out
    }
}

fn bit(reply: &[u8], i: usize) -> bool {
    reply[i / 8] >> (i % 8) & 1 != 0
}

/// Acknowledgement and (for reads) data of one transaction reply.
fn decode(reply: &[u8], op: Op) -> std::result::Result<Option<u32>, u8> {
    let ack = (9..12).fold(0u8, |a, i| a | (bit(reply, i) as u8) << (i - 9));
    if ack != ACK_OK {
        return Err(ack);
    }
    if op != Op::Read {
        return Ok(None);
    }
    let v = (0..32).fold(0u32, |a, i| a | (bit(reply, 12 + i) as u32) << i);
    if (v.count_ones() & 1 != 0) != bit(reply, 44) {
        return Err(0xFF);
    }
    Ok(Some(v))
}

fn ack_error(ack: u8, what: &str) -> Error {
    Error::Chip(match ack {
        ACK_WAIT => format!("SWD target busy (WAIT) at {what}; try a lower clock"),
        ACK_FAULT => format!("SWD fault at {what} (memory protected or unavailable)"),
        0xFF => format!("SWD parity error at {what}"),
        7 => format!("no SWD answer at {what}; check SWDIO, SWCLK, GND and power"),
        a => format!("SWD protocol error at {what} (ACK {a:03b})"),
    })
}

/// An SWD link to one debug port.
pub struct Swd<'a> {
    link: &'a mut dyn Link,
    pub dpidr: u32,
    select: Option<u32>,
    csw: Option<u32>,
}

impl<'a> Swd<'a> {
    /// Switch the debug port to SWD, read its ID and power up the debug
    /// domain. `hz` is the SWCLK frequency.
    pub fn connect(link: &'a mut dyn Link, hz: u32) -> Result<Self> {
        let div = (30_000_000 / hz.max(1)).saturating_sub(1).min(0xFFFF) as u16;
        link.write(&[
            0x8A,
            0x97,
            0x8D,
            0x85,
            0x86,
            div as u8,
            (div >> 8) as u8,
            GPIO_LOW,
            IDLE,
            DIR,
        ])?;
        let mut s = Swd {
            link,
            dpidr: 0,
            select: None,
            csw: None,
        };
        s.reconnect()?;
        Ok(s)
    }

    /// Select SWD again and power up the debug domain, as after a target
    /// reset that also reset the debug port.
    pub fn reconnect(&mut self) -> Result<()> {
        let s = self;
        s.forget();
        s.line_reset()?;
        s.dpidr = s.dp_read(dp::DPIDR).map_err(|_| {
            Error::Chip(
                "no SWD target answers; check SWDIO (pin 2 + 1 kΩ to pin 5), \
                 SWCLK (pin 6), GND and the target supply"
                    .into(),
            )
        })?;
        // clear sticky errors, power up debug and system domains; overrun
        // detection makes the port expect the data phase even after a WAIT
        // or FAULT, which keeps the fixed 48-clock framing of a batch intact
        s.dp_write(dp::ABORT, 0x1E)?;
        s.dp_write(dp::CTRL_STAT, 0x5000_0000 | ORUNDETECT)?;
        for _ in 0..100 {
            if s.dp_read(dp::CTRL_STAT)? & 0xA000_0000 == 0xA000_0000 {
                return Ok(());
            }
        }
        Err(Error::Chip("SWD debug power-up not acknowledged".into()))
    }

    /// Line reset, JTAG-to-SWD switch, line reset, idle.
    fn line_reset(&mut self) -> Result<()> {
        let mut seq = vec![0xFF; 7];
        seq.extend_from_slice(&[0x9E, 0xE7]);
        seq.extend_from_slice(&[0xFF; 7]);
        seq.push(0x00);
        let n = seq.len() - 1;
        let mut c = vec![OUT_BYTES, n as u8, (n >> 8) as u8];
        c.extend_from_slice(&seq);
        self.link.write(&c)
    }

    /// Change the SWCLK frequency.
    pub fn set_clock(&mut self, hz: u32) -> Result<()> {
        let div = (30_000_000 / hz.max(1)).saturating_sub(1).min(0xFFFF) as u16;
        self.link.write(&[0x86, div as u8, (div >> 8) as u8])
    }

    /// Run transactions; returns the values of the reads in order. Batches
    /// with AP accesses end with a CTRL/STAT read, as a failed memory access
    /// shows only as a sticky flag there (AP reads are posted).
    fn run(&mut self, txns: &[Txn]) -> Result<Vec<u32>> {
        let check = txns.iter().any(|t| t.ap);
        let mut all = txns.to_vec();
        if check {
            all.push(Txn {
                ap: false,
                reg: dp::CTRL_STAT,
                op: Op::Read,
            });
        }
        let mut values = Vec::new();
        for chunk in all.chunks(BATCH) {
            let n = chunk.len() * 6 - 1;
            let mut c = vec![IO_BYTES, n as u8, (n >> 8) as u8];
            for t in chunk {
                c.extend_from_slice(&t.encode());
            }
            c.push(0x87);
            self.link.write(&c)?;
            let reply = self.link.read_exact(chunk.len() * 6)?;
            for (t, r) in chunk.iter().zip(reply.chunks(6)) {
                match decode(r, t.op) {
                    Ok(Some(v)) => values.push(v),
                    Ok(None) => {}
                    Err(ack) => {
                        let what = format!(
                            "{} {} {:X}",
                            if t.ap { "AP" } else { "DP" },
                            if t.op == Op::Read { "read" } else { "write" },
                            t.reg
                        );
                        // a WAIT or FAULT leaves a sticky flag; clear it
                        if ack == ACK_WAIT || ack == ACK_FAULT {
                            let _ = self.clear_errors();
                        }
                        return Err(ack_error(ack, &what));
                    }
                }
            }
        }
        if check {
            let stat = values.pop().unwrap_or(0);
            if stat & (STICKYERR | STICKYORUN) != 0 {
                let _ = self.clear_errors();
                return Err(ack_error(ACK_FAULT, "memory access"));
            }
        }
        Ok(values)
    }

    fn clear_errors(&mut self) -> Result<()> {
        let t = Txn {
            ap: false,
            reg: dp::ABORT,
            op: Op::Write(0x1E),
        };
        let mut c = vec![IO_BYTES, 5, 0];
        c.extend_from_slice(&t.encode());
        c.push(0x87);
        self.link.write(&c)?;
        self.link.read_exact(6)?;
        Ok(())
    }

    pub fn dp_read(&mut self, reg: u8) -> Result<u32> {
        Ok(self.run(&[Txn {
            ap: false,
            reg,
            op: Op::Read,
        }])?[0])
    }

    pub fn dp_write(&mut self, reg: u8, v: u32) -> Result<()> {
        self.run(&[Txn {
            ap: false,
            reg,
            op: Op::Write(v),
        }])
        .map(|_| ())
    }

    /// Read register `reg` (bank included) of access port `apsel`.
    pub fn ap_read(&mut self, apsel: u8, reg: u8) -> Result<u32> {
        let sel = (apsel as u32) << 24 | (reg & 0xF0) as u32;
        self.select = Some(sel);
        let q = [
            Txn {
                ap: false,
                reg: dp::SELECT,
                op: Op::Write(sel),
            },
            Txn {
                ap: true,
                reg: reg & 0xC,
                op: Op::Read,
            },
            Txn {
                ap: false,
                reg: dp::RDBUFF,
                op: Op::Read,
            },
        ];
        match self.run(&q) {
            Ok(v) => Ok(v[1]),
            Err(e) => {
                self.forget();
                Err(e)
            }
        }
    }

    /// Write register `reg` (bank included) of access port `apsel`.
    pub fn ap_write(&mut self, apsel: u8, reg: u8, v: u32) -> Result<()> {
        let sel = (apsel as u32) << 24 | (reg & 0xF0) as u32;
        self.select = Some(sel);
        let q = [
            Txn {
                ap: false,
                reg: dp::SELECT,
                op: Op::Write(sel),
            },
            Txn {
                ap: true,
                reg: reg & 0xC,
                op: Op::Write(v),
            },
            Txn {
                ap: false,
                reg: dp::RDBUFF,
                op: Op::Read,
            },
        ];
        self.run(&q).map(|_| ()).inspect_err(|_| self.forget())
    }

    /// Transactions that select AP 0 bank 0 and set CSW, if not done yet.
    fn setup(&mut self, csw: u32, q: &mut Vec<Txn>) {
        if self.select != Some(0) {
            q.push(Txn {
                ap: false,
                reg: dp::SELECT,
                op: Op::Write(0),
            });
            self.select = Some(0);
        }
        if self.csw != Some(csw) {
            q.push(Txn {
                ap: true,
                reg: ap::CSW,
                op: Op::Write(csw),
            });
            self.csw = Some(csw);
        }
    }

    fn forget(&mut self) {
        self.select = None;
        self.csw = None;
    }

    /// Read `words` 32-bit words from `addr` (word aligned).
    pub fn read_words(&mut self, addr: u32, words: usize) -> Result<Vec<u32>> {
        let mut q = Vec::new();
        self.setup(CSW_WORD, &mut q);
        let mut a = addr;
        let end = addr + words as u32 * 4;
        while a < end {
            let n = ((TAR_WRAP - a % TAR_WRAP).min(end - a) / 4) as usize;
            q.push(Txn {
                ap: true,
                reg: ap::TAR,
                op: Op::Write(a),
            });
            // AP reads are posted: each returns the previous result
            for _ in 0..n {
                q.push(Txn {
                    ap: true,
                    reg: ap::DRW,
                    op: Op::Read,
                });
            }
            q.push(Txn {
                ap: false,
                reg: dp::RDBUFF,
                op: Op::Read,
            });
            a += n as u32 * 4;
        }
        let r = self.run(&q);
        if r.is_err() {
            self.forget();
        }
        // drop the stale first result of each block
        let raw = r?;
        let mut out = Vec::with_capacity(words);
        let mut a = addr;
        let mut i = 0;
        while a < end {
            let n = ((TAR_WRAP - a % TAR_WRAP).min(end - a) / 4) as usize;
            out.extend_from_slice(&raw[i + 1..i + 1 + n]);
            i += n + 1;
            a += n as u32 * 4;
        }
        Ok(out)
    }

    pub fn read32(&mut self, addr: u32) -> Result<u32> {
        Ok(self.read_words(addr, 1)?[0])
    }

    /// Read `len` bytes from `addr` (both multiples of 4).
    pub fn read_bytes(
        &mut self,
        addr: u32,
        len: usize,
        progress: crate::spi::Progress,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let n = (len - out.len()).min(16 * 1024);
            let w = self.read_words(addr + out.len() as u32, n / 4)?;
            out.extend(w.iter().flat_map(|v| v.to_le_bytes()));
            if !progress(out.len() as u64, len as u64) {
                return Err(Error::Cancelled);
            }
        }
        Ok(out)
    }

    /// Write 32-bit words from `addr` (word aligned).
    pub fn write_words(&mut self, addr: u32, data: &[u32]) -> Result<()> {
        let mut q = Vec::new();
        self.setup(CSW_WORD, &mut q);
        let mut a = addr;
        for (i, v) in data.iter().enumerate() {
            if i == 0 || a.is_multiple_of(TAR_WRAP) {
                q.push(Txn {
                    ap: true,
                    reg: ap::TAR,
                    op: Op::Write(a),
                });
            }
            q.push(Txn {
                ap: true,
                reg: ap::DRW,
                op: Op::Write(*v),
            });
            a += 4;
        }
        // RDBUFF completes once the last write has
        q.push(Txn {
            ap: false,
            reg: dp::RDBUFF,
            op: Op::Read,
        });
        let r = self.run(&q).map(|_| ());
        if r.is_err() {
            self.forget();
        }
        r
    }

    pub fn write32(&mut self, addr: u32, v: u32) -> Result<()> {
        self.write_words(addr, &[v])
    }

    /// Write 16-bit halfwords from `addr` (halfword aligned).
    pub fn write_halfwords(&mut self, addr: u32, data: &[u16]) -> Result<()> {
        let mut q = Vec::new();
        self.setup(CSW_HALF, &mut q);
        let mut a = addr;
        for (i, v) in data.iter().enumerate() {
            if i == 0 || a.is_multiple_of(TAR_WRAP) {
                q.push(Txn {
                    ap: true,
                    reg: ap::TAR,
                    op: Op::Write(a),
                });
            }
            // halfwords travel on their byte lanes of the 32-bit data bus
            let lane = if a & 2 != 0 {
                (*v as u32) << 16
            } else {
                *v as u32
            };
            q.push(Txn {
                ap: true,
                reg: ap::DRW,
                op: Op::Write(lane),
            });
            a += 2;
        }
        q.push(Txn {
            ap: false,
            reg: dp::RDBUFF,
            op: Op::Read,
        });
        let r = self.run(&q).map(|_| ());
        if r.is_err() {
            self.forget();
        }
        r
    }

    /// Stop the core (and keep it stopped across a reset).
    pub fn halt(&mut self) -> Result<()> {
        // DHCSR: DBGKEY | C_HALT | C_DEBUGEN
        self.write32(0xE000_EDF0, 0xA05F_0003)?;
        // DEMCR: VC_CORERESET, so a reset stops at the first instruction
        self.write32(0xE000_EDFC, 0x0000_0001)
    }

    /// Reset the system and let it run.
    pub fn reset_run(&mut self) -> Result<()> {
        self.write32(0xE000_EDFC, 0)?;
        self.write32(0xE000_EDF0, 0xA05F_0000)?;
        // AIRCR: VECTKEY | SYSRESETREQ; the port may not answer the write
        let _ = self.write32(0xE000_ED0C, 0x05FA_0004);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_bytes() {
        // well-known request bytes: DPIDR read A5, CTRL/STAT write A9,
        // SELECT write B1, RDBUFF read BD, DRW read 9F, TAR write 8B
        let r = |ap, reg, read: bool| {
            Txn {
                ap,
                reg,
                op: if read { Op::Read } else { Op::Write(0) },
            }
            .request()
        };
        assert_eq!(r(false, dp::DPIDR, true), 0xA5);
        assert_eq!(r(false, dp::CTRL_STAT, false), 0xA9);
        assert_eq!(r(false, dp::SELECT, false), 0xB1);
        assert_eq!(r(false, dp::RDBUFF, true), 0xBD);
        assert_eq!(r(true, ap::DRW, true), 0x9F);
        assert_eq!(r(true, ap::TAR, false), 0x8B);
    }

    #[test]
    fn decode_reply() {
        // ACK OK, data 0x2BA01477 with its parity bit
        let v: u32 = 0x2BA0_1477;
        let mut bits = [false; 48];
        bits[9] = true;
        for i in 0..32 {
            bits[12 + i] = v >> i & 1 != 0;
        }
        bits[44] = v.count_ones() & 1 != 0;
        let mut r = [0u8; 6];
        for (i, b) in bits.iter().enumerate() {
            if *b {
                r[i / 8] |= 1 << (i % 8);
            }
        }
        assert_eq!(decode(&r, Op::Read), Ok(Some(v)));
        r[5] ^= 1 << 4; // flip the parity bit
        assert_eq!(decode(&r, Op::Read), Err(0xFF));
    }
}
