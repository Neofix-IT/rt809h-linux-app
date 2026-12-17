//! Protocol research tool: exposes the programmer's FTDI channels over TCP so
//! that a stand-in `ftd2xx.dll` (see tools/ftd2xx-bridge) can forward calls
//! from another host application. Every call is logged with its data, which
//! is how the MCU command set was documented.
//!
//! Wire format (little endian): request = op:u8 ch:u8 len:u32 payload,
//! response = status:u32 len:u32 payload.
//!
//! Compatibility fix: some host software sends the SPI socket command (`52`)
//! and the matching power-off (`01`) with mode byte bit 7 clear, which leaves
//! the socket disconnected. The same `52 00 00` frame is correct for the ISP
//! header, so a `52` is forwarded as sent and only re-sent with bit 7 set
//! when the host goes on to an SPI session (MPSSE on all pins) instead of
//! reopening the channel for ISP. Power-off frames are fixed on the way out
//! and the original is restored in the MCU's echo.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

use rt809h_core::emu;
use rt809h_core::ftdi::{self, Ftdi};
use rt809h_core::protocol::frame;

/// Set bit 7 of the mode byte in SPI `52`/`01` frames. Returns the frame to
/// send and, if it was changed, the original.
fn fix_spi_mode(p: &[u8]) -> Option<[u8; 10]> {
    if p.len() != 10 || p[0] != 0xAA || !matches!(p[1], 0x52 | 0x01) {
        return None;
    }
    if p[5..] != [1, 1, 1, 1, 1] || p[3] & 0x80 != 0 {
        return None;
    }
    Some(frame(p[1], p[2], p[3] | 0x80, [1, 1, 1, 1, 1]))
}

/// Send a routing frame on our own (MCU sync pulse first) and drop its echo.
fn resend_route(f: &mut Ftdi, frame: &[u8; 10]) -> rt809h_core::Result<()> {
    f.set_bitmode_raw(0xFF, 0x02)?;
    f.write(&[0x82, 0x00, 0x40])?;
    std::thread::sleep(Duration::from_millis(3));
    f.write(&[0x82, 0xFF, 0x00])?;
    f.set_bitmode_raw(0xFF, 0x00)?;
    std::thread::sleep(Duration::from_millis(50));
    f.write(frame)?;
    f.read_timeout(10, Duration::from_millis(500))?;
    Ok(())
}

/// Virtual chip behind a logic image. When `RT809H_IMGEMU` names a spec file,
/// the chip operations of an image (`61`, `65`, `6A`, `7A`, `85`) are answered
/// here instead of by the programmer, so the host software can be watched
/// programming and erasing a part that is not there. Spec lines:
/// `id=1e 52 ff` (first bytes of the `61` answer), `fill=ff` (blank value),
/// `mem=/path` (initial stream contents), `idlen=256` (size of the `61` answer),
/// `idfile=/path` (the `61` answer from a file), `answer=63:512[:/path]`
/// (frames of command `63` are answered here too: echo plus 512 bytes, from
/// the file or zeros; may be repeated).
/// Program data is written to `$RT809H_IMGEMU.prog`.
struct ImgEmu {
    spec: String,
    id: Vec<u8>,
    answers: Vec<(u8, Vec<u8>)>,
    id_len: usize,
    fill: u8,
    mem: Vec<u8>,
    mode: EmuMode,
    queue: VecDeque<u8>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum EmuMode {
    Idle,
    Read(usize),
    Program(usize),
}

impl ImgEmu {
    const CMDS: [u8; 5] = [0x61, 0x65, 0x6A, 0x7A, 0x85];

    fn load() -> Option<ImgEmu> {
        let spec = std::env::var("RT809H_IMGEMU").ok()?;
        let text = std::fs::read_to_string(&spec).ok()?;
        let mut e = ImgEmu {
            spec,
            id: vec![],
            answers: vec![],
            id_len: 256,
            fill: 0xFF,
            mem: vec![],
            mode: EmuMode::Idle,
            queue: VecDeque::new(),
        };
        for l in text.lines() {
            let Some((k, v)) = l.split_once('=') else {
                continue;
            };
            match k.trim() {
                "id" => {
                    e.id = v
                        .split_whitespace()
                        .filter_map(|b| u8::from_str_radix(b, 16).ok())
                        .collect()
                }
                "idlen" => e.id_len = v.trim().parse().unwrap_or(256),
                "idfile" => {
                    e.id = std::fs::read(v.trim()).unwrap_or_default();
                    e.id_len = e.id.len().max(1);
                }
                "answer" => {
                    let f: Vec<&str> = v.trim().splitn(3, ':').collect();
                    let cmd = f.first().and_then(|c| u8::from_str_radix(c, 16).ok());
                    let n = f.get(1).and_then(|n| n.parse::<usize>().ok());
                    if let (Some(cmd), Some(n)) = (cmd, n) {
                        let mut d = f
                            .get(2)
                            .and_then(|p| std::fs::read(p).ok())
                            .unwrap_or_default();
                        d.resize(n, 0);
                        e.answers.push((cmd, d));
                    }
                }
                "fill" => e.fill = u8::from_str_radix(v.trim(), 16).unwrap_or(0xFF),
                "mem" => e.mem = std::fs::read(v.trim()).unwrap_or_default(),
                _ => {}
            }
        }
        Some(e)
    }

    /// Handle a host write; returns a log line if the write was consumed.
    fn handles(&self, cmd: u8) -> bool {
        Self::CMDS.contains(&cmd) || self.answers.iter().any(|a| a.0 == cmd)
    }

    fn write(&mut self, p: &[u8]) -> Option<String> {
        if p.len() == 10 && p[0] == 0xAA && !self.handles(p[1]) {
            // any other frame goes to the programmer
            self.mode = EmuMode::Idle;
            self.queue.clear();
            return None;
        }
        if p.len() == 10 && p[0] == 0xAA {
            let mut echo = p.to_vec();
            echo[0] = 0x55;
            self.queue.clear();
            self.queue.extend(echo);
            self.mode = EmuMode::Idle;
            match p[1] {
                0x61 => {
                    let mut r = self.id.clone();
                    r.resize(self.id_len, 0);
                    self.queue.extend(r);
                }
                0x65 | 0x6A => self.mode = EmuMode::Read(0),
                0x7A => {
                    self.mode = EmuMode::Program(0);
                    let _ = std::fs::write(format!("{}.prog", self.spec), b"");
                }
                0x85 => {
                    let f = self.fill;
                    self.mem.iter_mut().for_each(|b| *b = f);
                    self.queue.push_back(0xAA);
                }
                c => {
                    if let Some((_, d)) = self.answers.iter().find(|a| a.0 == c) {
                        self.queue.extend(d.iter().copied());
                    }
                }
            }
            return Some(format!("EMU frame {:02x}", p[1]));
        }
        if let EmuMode::Program(pos) = self.mode {
            if self.mem.len() < pos + p.len() {
                self.mem.resize(pos + p.len(), self.fill);
            }
            self.mem[pos..pos + p.len()].copy_from_slice(p);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .append(true)
                .open(format!("{}.prog", self.spec))
            {
                let _ = f.write_all(p);
            }
            self.mode = EmuMode::Program(pos + p.len());
            return Some(format!("EMU program data at {pos:#x} (+{})", p.len()));
        }
        None
    }

    /// Bytes for a host read, if the virtual chip answers it.
    fn read(&mut self, n: usize) -> Option<Vec<u8>> {
        if !self.queue.is_empty() {
            let k = n.min(self.queue.len());
            return Some(self.queue.drain(..k).collect());
        }
        match self.mode {
            EmuMode::Read(pos) => {
                let out = (pos..pos + n)
                    .map(|i| self.mem.get(i).copied().unwrap_or(self.fill))
                    .collect();
                self.mode = EmuMode::Read(pos + n);
                Some(out)
            }
            EmuMode::Program(_) => {
                self.mode = EmuMode::Idle;
                Some([0xAA, 0x55].into_iter().cycle().take(n).collect())
            }
            EmuMode::Idle => None,
        }
    }

    fn available(&self) -> Option<u32> {
        match self.mode {
            _ if !self.queue.is_empty() => Some(self.queue.len() as u32),
            EmuMode::Read(_) => Some(65536),
            EmuMode::Program(_) => Some(2),
            EmuMode::Idle => None,
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn main() {
    let addr = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "0.0.0.0:9809".into());
    let listener = TcpListener::bind(&addr).unwrap();
    eprintln!("bridge listening on {addr}");
    for s in listener.incoming() {
        let s = s.unwrap();
        eprintln!("client connected");
        if let Err(e) = serve(s) {
            eprintln!("client ended: {e}");
        }
    }
}

fn load_vchip() -> Option<emu::Mpsse> {
    let path = std::env::var("RT809H_EMU").ok()?;
    let spec = std::fs::read_to_string(path).ok()?;
    emu::from_spec(spec.trim()).map(emu::Mpsse::new)
}

fn serve(mut s: TcpStream) -> std::io::Result<()> {
    s.set_nodelay(true)?;
    let mut chans: [Option<Ftdi>; 2] = [None, None];
    // (echo as the MCU will send it, echo the host expects)
    let mut echo_fix: Option<([u8; 10], [u8; 10])> = None;
    let t0 = Instant::now();
    // virtual chip (see emu.rs), configured by the file named in RT809H_EMU
    let mut vchip: Option<emu::Mpsse> = None;
    let mut bitmode: u8 = 0;
    // virtual chip behind a logic image (see ImgEmu)
    let mut imgemu: Option<ImgEmu> = None;
    // corrected `52` frame to send if an SPI session follows
    let mut pending_spi: Option<[u8; 10]> = None;
    loop {
        let mut hdr = [0u8; 6];
        s.read_exact(&mut hdr)?;
        let (op, ch) = (hdr[0], (hdr[1] & 1) as usize);
        let len = u32le(&hdr[2..]) as usize;
        let mut p = vec![0u8; len];
        s.read_exact(&mut p)?;
        let ts = t0.elapsed().as_secs_f64();
        let mut out: Vec<u8> = Vec::new();
        let mut status: u32 = 0;
        let res: rt809h_core::Result<()> = (|| {
            match op {
                1 => {
                    let devs = ftdi::list_devices()?;
                    out.push(devs.len() as u8);
                    if let Some(d) = devs.first() {
                        let sn = d.serial.clone().unwrap_or_default();
                        let pr = d.product.clone().unwrap_or_default();
                        out.extend_from_slice(sn.as_bytes());
                        out.push(0);
                        out.extend_from_slice(pr.as_bytes());
                        out.push(0);
                    }
                }
                2 => {
                    let devs = ftdi::list_devices()?;
                    let d = devs.first().ok_or(rt809h_core::Error::NotFound)?;
                    chans[ch] = None;
                    chans[ch] = Some(Ftdi::open_channel(d, ch as u8)?);
                    println!("{ts:9.4} [{ch}] OPEN");
                }
                3 => {
                    pending_spi = None;
                    chans[ch] = None;
                    println!("{ts:9.4} [{ch}] CLOSE");
                }
                0x10 => {
                    // log-only message from the shim
                    println!("{ts:9.4} [{ch}] NOTE {}", String::from_utf8_lossy(&p));
                }
                _ => {
                    let f = chans[ch]
                        .as_mut()
                        .ok_or_else(|| rt809h_core::Error::Usb("not open".into()))?;
                    match op {
                        4 => {
                            pending_spi = None;
                            f.reset()?;
                            println!("{ts:9.4} [{ch}] RESET_DEVICE");
                        }
                        5 => {
                            let m = u32le(&p);
                            if m & 1 != 0 {
                                f.purge()?;
                            }
                            println!("{ts:9.4} [{ch}] PURGE mask={m}");
                        }
                        6 => {
                            if let Some(fixed) = pending_spi.take().filter(|_| p == [0xFF, 0x02]) {
                                resend_route(f, &fixed)?;
                                println!("{ts:9.4} [{ch}] FIX SPI route -> {}", hex(&fixed));
                            }
                            bitmode = p[1];
                            f.set_bitmode_raw(p[0], p[1])?;
                            println!(
                                "{ts:9.4} [{ch}] SETBITMODE mask=0x{:02x} mode=0x{:02x}",
                                p[0], p[1]
                            );
                        }
                        7 => {
                            f.set_latency(p[0])?;
                            println!("{ts:9.4} [{ch}] LATENCY {}", p[0]);
                        }
                        8 if bitmode == 0
                            && (imgemu.as_ref().is_some_and(|e| e.mode != EmuMode::Idle)
                                || (p.len() == 10
                                    && p[0] == 0xAA
                                    && (ImgEmu::CMDS.contains(&p[1])
                                        || imgemu.as_ref().is_some_and(|e| e.handles(p[1]))))) =>
                        {
                            if imgemu.is_none() || (p.len() == 10 && p[0] == 0xAA && p[1] == 0x61) {
                                imgemu = ImgEmu::load();
                            }
                            let note = imgemu.as_mut().and_then(|e| e.write(&p));
                            match note {
                                Some(n) => {
                                    out.extend_from_slice(&(p.len() as u32).to_le_bytes());
                                    let shown = if p.len() > 64 { &p[..64] } else { &p[..] };
                                    println!("{ts:9.4} [{ch}] {n}");
                                    println!("{ts:9.4} [{ch}] WRITE {}: {}", p.len(), hex(shown));
                                }
                                None => {
                                    f.write(&p)?;
                                    out.extend_from_slice(&(p.len() as u32).to_le_bytes());
                                    println!("{ts:9.4} [{ch}] WRITE {}: {}", p.len(), hex(&p));
                                }
                            }
                        }
                        8 => {
                            if bitmode == 0 && p.len() == 10 && p[0] == 0xAA {
                                match p[1] {
                                    0x52 => {
                                        vchip = load_vchip();
                                        if let Some(v) = &vchip {
                                            println!("{ts:9.4} [{ch}] EMU {}", v.describe());
                                        }
                                    }
                                    0x01 => vchip = None,
                                    _ => {}
                                }
                            } else if bitmode == 2 {
                                if let Some(v) = vchip.as_mut() {
                                    v.feed(&p);
                                    for e in v.events() {
                                        println!("{ts:9.4} [{ch}] EMU {e}");
                                    }
                                }
                            }
                            pending_spi = None;
                            let fixed = fix_spi_mode(&p);
                            if let (Some(x), 0x52) = (fixed, p.get(1).copied().unwrap_or(0)) {
                                pending_spi = Some(x);
                                f.write(&p)?;
                            } else if let Some(fixed) = fixed {
                                let mut want: [u8; 10] = p[..].try_into().unwrap();
                                want[0] = 0x55;
                                let mut got = fixed;
                                got[0] = 0x55;
                                echo_fix = Some((got, want));
                                println!("{ts:9.4} [{ch}] FIX mode byte -> {}", hex(&fixed));
                                f.write(&fixed)?;
                            } else {
                                f.write(&p)?;
                            }
                            out.extend_from_slice(&(p.len() as u32).to_le_bytes());
                            println!("{ts:9.4} [{ch}] WRITE {}: {}", p.len(), hex(&p));
                        }
                        9 if imgemu.as_ref().is_some_and(|e| e.available().is_some()) => {
                            let n = u32le(&p) as usize;
                            let d = imgemu.as_mut().and_then(|e| e.read(n)).unwrap_or_default();
                            let shown = if d.len() > 64 { &d[..64] } else { &d[..] };
                            println!(
                                "{ts:9.4} [{ch}] READ {}/{}: {} (emu)",
                                d.len(),
                                n,
                                hex(shown)
                            );
                            out = d;
                        }
                        9 => {
                            let n = u32le(&p) as usize;
                            let to = u32le(&p[4..]);
                            let mut d =
                                f.read_timeout(n, Duration::from_millis(to.max(1) as u64))?;
                            if let Some(v) = vchip.as_mut().filter(|_| bitmode == 2) {
                                for b in d.iter_mut() {
                                    match v.replies.pop_front() {
                                        Some(x) => *b = x,
                                        None => break,
                                    }
                                }
                            }
                            if let Some((got, want)) = echo_fix {
                                if d.len() >= 10 && d[..10] == got {
                                    d[..10].copy_from_slice(&want);
                                    echo_fix = None;
                                }
                            }
                            println!("{ts:9.4} [{ch}] READ {}/{}: {}", d.len(), n, hex(&d));
                            out = d;
                        }
                        10 if imgemu.as_ref().is_some_and(|e| e.available().is_some()) => {
                            let n = imgemu.as_ref().and_then(|e| e.available()).unwrap_or(0);
                            out.extend_from_slice(&n.to_le_bytes());
                        }
                        10 => {
                            let n = f.poll_available()?;
                            out.extend_from_slice(&(n as u32).to_le_bytes());
                        }
                        11 => {
                            let v = f.get_bitmode()?;
                            out.push(v);
                            println!("{ts:9.4} [{ch}] GETBITMODE -> 0x{v:02x}");
                        }
                        12 => {
                            let a = u32le(&p) as u16;
                            let v = f.read_eeprom_word(a)?;
                            out.extend_from_slice(&v.to_le_bytes());
                            println!("{ts:9.4} [{ch}] READEE {a} -> 0x{v:04x}");
                        }
                        _ => {
                            println!("{ts:9.4} [{ch}] unknown op {op}");
                        }
                    }
                }
            }
            Ok(())
        })();
        if let Err(e) = res {
            println!("{ts:9.4} [{ch}] op {op} ERROR {e}");
            status = 4; // FT_IO_ERROR
            out.clear();
        }
        let mut resp = Vec::with_capacity(8 + out.len());
        resp.extend_from_slice(&status.to_le_bytes());
        resp.extend_from_slice(&(out.len() as u32).to_le_bytes());
        resp.extend_from_slice(&out);
        s.write_all(&resp)?;
    }
}
