//! Chip families that run on a logic image inside the programmer
//! (Microwire, parallel flash, ...).
//!
//! The images are part of the vendor's Windows software (`LIB/ALGO_*.DAT`)
//! and are not distributed with this project. They are looked up in the
//! user's own copy of that software: `$RT809H_ALGO_DIR`,
//! `~/.local/share/rt809h/algos`, or a Wine installation.

use std::path::PathBuf;
use std::time::Duration;

use crate::ftdi::BitMode;
use crate::protocol::{Mcu, CMD_LOAD_ALGO, CMD_SET_RAILS};
use crate::spi::Progress;
use crate::{Error, Result};

/// Frame tail used while a logic image is active; the first byte is set
/// per image (see [`Profile::tail0`]).
pub const fn tail(t0: u8) -> [u8; 5] {
    [t0, 0x00, 0x00, 0x00, 0x1E]
}
pub const TAIL: [u8; 5] = tail(0xEE);
const TAIL_RAILS: [u8; 5] = [0xCD; 5];
const BLOCK: usize = 32 * 1024;

/// Rail code the vendor software sends where a part record keeps the default.
pub const RAIL_DEFAULT: u16 = 0x0294;

pub const CMD_PARAMS: u8 = 0x52;
pub const CMD_READ_ID: u8 = 0x61;
pub const CMD_READ: u8 = 0x65;
pub const CMD_PROGRAM: u8 = 0x7A;

/// Directories searched for logic images.
pub fn search_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(d) = std::env::var("RT809H_ALGO_DIR") {
        v.push(PathBuf::from(d));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        v.push(home.join(".local/share/rt809h/algos"));
        for prefix in [".wine/drive_c", ".local/share/rt809h-wine/ddrive"] {
            for sub in [
                "RT809H",
                "Program Files/RT809H",
                "Program Files (x86)/RT809H",
            ] {
                v.push(home.join(prefix).join(sub).join("LIB"));
            }
        }
    }
    v
}

/// Find `NAME` (without `.DAT`) in the search directories.
pub fn find_image(name: &str) -> Result<PathBuf> {
    let want = format!("{name}.DAT").to_ascii_uppercase();
    for d in search_dirs() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().to_ascii_uppercase() == want {
                    return Ok(e.path());
                }
            }
        }
    }
    Err(Error::Chip(format!(
        "This chip needs the programmer logic image {name}.DAT from the RT809H \
         Windows software. Copy its LIB folder to ~/.local/share/rt809h/algos \
         (or set RT809H_ALGO_DIR)."
    )))
}

/// Pad an image to whole 32 KiB blocks.
pub fn blocks(image: &[u8]) -> Vec<u8> {
    let mut v = image.to_vec();
    let n = v.len().div_ceil(BLOCK).max(1) * BLOCK;
    v.resize(n, 0xFF);
    v
}

impl Mcu {
    /// Upload a logic image (the MCU must be running `BASE`).
    pub fn load_image(&mut self, image: &[u8]) -> Result<()> {
        let data = blocks(image);
        let n = (data.len() / BLOCK) as u8;
        self.command(CMD_LOAD_ALGO, 0x55, 0xAA, [0xCD, 0xCD, 0xCD, 0xCD, n])?;
        let prev = self.ftdi.read_timeout;
        self.ftdi.read_timeout = Duration::from_secs(5);
        let r = (|| {
            for b in data.chunks(BLOCK) {
                self.ftdi.write(b)?;
                self.ftdi.read_exact(1)?;
            }
            Ok(())
        })();
        self.ftdi.read_timeout = prev;
        r
    }

    /// Rails in image mode: same layout as `56` in BASE mode.
    pub fn set_rails_words(&mut self, words: &[u16; 20]) -> Result<()> {
        let payload: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.command(CMD_SET_RAILS, 0x14, 0x00, TAIL_RAILS)?;
        self.ftdi.write(&payload)?;
        self.ftdi.read_exact(40)?;
        Ok(())
    }

    /// Send the 256-byte chip parameter block; returns the status byte.
    pub fn set_params(&mut self, block: &[u8; 256], tail: [u8; 5]) -> Result<u8> {
        self.command(CMD_PARAMS, 0x00, 0x00, tail)?;
        self.ftdi.write(block)?;
        Ok(self.ftdi.read_exact(1)?[0])
    }

    /// ID read of the active image (`61`): 256 bytes, ID bytes first.
    pub fn image_read_id(&mut self, tail: [u8; 5]) -> Result<Vec<u8>> {
        self.command(CMD_READ_ID, 0x00, 0x00, tail)?;
        self.ftdi.read_exact(256)
    }

    /// Stream `len` bytes for a read-type command.
    pub fn image_read(
        &mut self,
        cmd: u8,
        tail: [u8; 5],
        len: usize,
        progress: Progress,
    ) -> Result<Vec<u8>> {
        self.command(cmd, 0x00, 0x00, tail)?;
        let prev = self.ftdi.read_timeout;
        self.ftdi.read_timeout = Duration::from_secs(10);
        let mut out = Vec::with_capacity(len);
        let r = (|| {
            while out.len() < len {
                let n = (len - out.len()).min(65536);
                out.extend(self.ftdi.read_exact(n)?);
                if !progress(out.len() as u64, len as u64) {
                    return Err(Error::Cancelled);
                }
            }
            Ok(())
        })();
        self.ftdi.read_timeout = prev;
        r.map(|_| out)
    }

    /// Program the whole chip; the MCU answers `AA 55` when done.
    ///
    /// NAND images take the whole chip page by page and the vendor software
    /// reads no answer afterwards; with `answer_optional` a missing `AA 55`
    /// is accepted (the verify pass shows the result).
    pub fn image_program(
        &mut self,
        tail: [u8; 5],
        data: &[u8],
        answer_optional: bool,
        progress: Progress,
    ) -> Result<()> {
        self.command(CMD_PROGRAM, 0x00, 0x00, tail)?;
        for (i, c) in data.chunks(65536).enumerate() {
            self.ftdi.write(c)?;
            if !progress((i * 65536 + c.len()) as u64, data.len() as u64) {
                return Err(Error::Cancelled);
            }
        }
        if answer_optional {
            return match self.ftdi.read_timeout(2, Duration::from_secs(5)) {
                Ok(r) if !r.is_empty() && r[..] != [0xAA, 0x55] => {
                    Err(Error::Chip(format!("programming failed (status {r:02X?})")))
                }
                _ => Ok(()),
            };
        }
        let prev = self.ftdi.read_timeout;
        self.ftdi.read_timeout = Duration::from_secs(60);
        let r = self.ftdi.read_exact(2);
        self.ftdi.read_timeout = prev;
        match r?.as_slice() {
            [0xAA, 0x55] => Ok(()),
            other => Err(Error::Chip(format!(
                "programming failed (status {other:02X?})"
            ))),
        }
    }

    /// Program the configuration / lock bytes (`9A`, after the verify pass
    /// on images that keep them apart); the image answers with as many bytes,
    /// the bytes it wrote (`FF` where a byte has no fuse behind it).
    pub fn image_write_config(&mut self, tail: [u8; 5], config: &[u8]) -> Result<Vec<u8>> {
        self.command(mcu::CMD_CONFIG, 0x00, 0x00, tail)?;
        self.ftdi.write(config)?;
        let prev = self.ftdi.read_timeout;
        self.ftdi.read_timeout = Duration::from_secs(10);
        let r = self.ftdi.read_exact(config.len());
        self.ftdi.read_timeout = prev;
        r
    }

    /// Start a whole-chip erase and wait for the image's one-byte reply.
    ///
    /// The image waits up to the part's erase timeout (units of 10 ms) and
    /// answers `AA`; the caller should confirm the result with a blank check.
    pub fn image_erase(&mut self, setup: &Setup) -> Result<u8> {
        self.command(nor::CMD_ERASE, 0x00, 0x00, setup.tail())?;
        let wait = Duration::from_millis(setup.t_erase as u64 * 10 + 10_000);
        match self.ftdi.read_timeout(1, wait)?.first() {
            Some(&b) => Ok(b),
            None => Err(Error::Chip("no answer to the erase command".into())),
        }
    }

    /// End of an image-mode operation.
    pub fn image_finish(&mut self) -> Result<()> {
        self.ftdi.set_bitmode(0xFF, BitMode::Mpsse)?;
        self.ftdi.write(&[0x82, 0x00, 0x80])?;
        std::thread::sleep(Duration::from_millis(60));
        self.ftdi.write(&[0x82, 0xFF, 0x00])?;
        self.ftdi.set_bitmode(0xFF, BitMode::Reset)?;
        self.ftdi.reset()?;
        self.ftdi.purge()?;
        Ok(())
    }
}

/// Rail words and flags that are fixed for every part using one logic image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile {
    /// rail table words 1, 2, 15 and 18/19 (logic level, control, Vpp, Vcc)
    pub level: u16,
    pub ctrl: u16,
    pub vpp: u16,
    pub vcc: u16,
    /// parameter block u32 at 36 and at 40
    pub flags36: u32,
    pub flags40: u32,
    /// first tail byte of image-mode frames
    pub tail0: u8,
}

/// Everything an image-mode part is driven with: the image profile plus the
/// part's own capacity, timeouts and buffer/page sizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub profile: Profile,
    /// bytes a whole-chip read streams
    pub size: u32,
    /// capacity field of the parameter block (bytes; NAND: pages)
    pub count: u32,
    pub t_erase: u32,
    pub t_program: u32,
    /// buffer field (NAND: page size including the spare area)
    pub buffer: u16,
    /// pages per block (NAND)
    pub block: u16,
    /// bus field (`0x100` unless the record sets it; NAND: bus width code)
    pub bus: u16,
    /// page / sector field of the part record (0 for most parts; MCU:
    /// data EEPROM bytes after the flash)
    pub page: u16,
    /// configuration bytes after the EEPROM in a read (MCU fuses and lock bits)
    pub config: u16,
    /// bytes 44..64 of the parameter block (geometry codes and address
    /// limits of some images)
    pub tail: [u8; 20],
    /// expected first ID bytes where the image reports them
    pub id: Option<PartId>,
    /// where the pieces of a read stream go in the part's buffer; `None`
    /// when the stream is the buffer
    pub layout: Option<Layout>,
}

/// Buffer size and the (address, length) of each piece of a read stream, in
/// stream order. PIC18 images stream flash, user ID, configuration and
/// EEPROM back to back; the buffer keeps them at their hex-file addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub size: u32,
    pub parts: [(u32, u32); 4],
}

/// Up to four ID bytes an image reads back first in its `61` answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartId {
    bytes: [u8; 4],
    len: u8,
}

impl PartId {
    /// The ID bytes, or `None` for an empty (all zero) or too long ID.
    pub fn new(id: &[u8]) -> Option<Self> {
        if id.is_empty() || id.len() > 4 || id.iter().all(|&b| b == 0) {
            return None;
        }
        let mut bytes = [0; 4];
        bytes[..id.len()].copy_from_slice(id);
        Some(PartId {
            bytes,
            len: id.len() as u8,
        })
    }

    /// The significant bytes of an ID word, least significant first, at
    /// least two (`0x1E52FF` -> FF 52 1E): the order MCU images answer in.
    pub fn from_word_le(id: u32) -> Option<Self> {
        let b = id.to_le_bytes();
        let len = 4 - b.iter().rev().take_while(|&&x| x == 0).count();
        Self::new(&b[..len.max(2)])
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }
}

impl Setup {
    pub fn new(profile: Profile, size: u32, t_erase: u32, t_program: u32) -> Self {
        Setup {
            profile,
            size,
            count: size,
            t_erase,
            t_program,
            buffer: 8,
            block: 0,
            bus: 0x100,
            page: 0,
            config: 0,
            tail: [0; 20],
            id: None,
            layout: None,
        }
    }

    /// The part's buffer from a whole-chip read stream (unused space 0xFF).
    pub fn place(&self, stream: Vec<u8>) -> Vec<u8> {
        let Some(l) = &self.layout else {
            return stream;
        };
        let mut buf = vec![0xFF; l.size as usize];
        let mut at = 0;
        for &(addr, len) in &l.parts {
            let (a, n) = (addr as usize, len as usize);
            if let (Some(dst), Some(src)) = (buf.get_mut(a..a + n), stream.get(at..at + n)) {
                dst.copy_from_slice(src);
            }
            at += n;
        }
        buf
    }

    /// The whole-chip stream for a buffer laid out by [`Setup::place`].
    pub fn unplace(&self, buf: &[u8]) -> Vec<u8> {
        let Some(l) = &self.layout else {
            let mut s = buf.to_vec();
            s.resize(self.size as usize, 0xFF);
            return s;
        };
        let mut stream = Vec::with_capacity(self.size as usize);
        for &(addr, len) in &l.parts {
            let (a, n) = (addr as usize, len as usize);
            let at = stream.len();
            stream.resize(at + n, 0xFF);
            let have = buf.len().saturating_sub(a).min(n);
            if have > 0 {
                stream[at..at + have].copy_from_slice(&buf[a..a + have]);
            }
        }
        stream
    }

    /// Buffer bytes of the part (the stream size unless regions are placed
    /// apart).
    pub fn buffer_size(&self) -> u32 {
        self.layout.map_or(self.size, |l| l.size)
    }

    /// Frame tail for image-mode commands.
    pub fn tail(&self) -> [u8; 5] {
        tail(self.profile.tail0)
    }

    /// Rail table for `56`.
    pub fn rails(&self) -> [u16; 20] {
        let p = &self.profile;
        let mut w = [0x0211u16; 20];
        w[0] = 0x0010;
        w[1] = p.level;
        w[2] = p.ctrl;
        w[15] = p.vpp;
        w[18] = p.vcc;
        w[19] = p.vcc;
        w
    }

    /// The 256-byte parameter block for `52`.
    pub fn params(&self) -> [u8; 256] {
        let p = &self.profile;
        let mut b = [0u8; 256];
        let mut put = |o: usize, v: &[u8]| b[o..o + v.len()].copy_from_slice(v);
        put(0, &self.count.to_le_bytes());
        for (o, v) in [
            (6, p.level),
            (8, p.ctrl),
            (10, 0x0211),
            (12, p.vpp),
            (14, p.vcc),
        ] {
            put(o, &v.to_le_bytes());
        }
        put(16, &self.t_erase.to_le_bytes());
        put(20, &self.t_program.to_le_bytes());
        put(24, &self.buffer.to_le_bytes());
        put(26, &self.block.to_le_bytes());
        put(28, &self.bus.to_le_bytes());
        put(30, &self.page.to_le_bytes());
        put(32, &self.config.to_le_bytes());
        put(34, &0x10u16.to_le_bytes());
        put(36, &p.flags36.to_le_bytes());
        put(40, &p.flags40.to_le_bytes());
        put(44, &self.tail);
        b
    }
}

/// Microwire (93xx) EEPROMs on the `ALGO_93_3_16` image.
pub mod microwire {
    use super::Setup;

    pub const IMAGE: &str = "ALGO_93_3_16";

    pub fn setup(size: u32) -> Setup {
        Setup::new(super::profile(IMAGE).unwrap(), size, 0, 0)
    }

    /// Capacity from a 93xx part number ("93C46" -> 128, "93LC86" -> 2048).
    pub fn size_from_name(name: &str) -> Option<u32> {
        let base = name.split(['@', '(']).next()?.to_ascii_uppercase();
        let i = base.find("93")?;
        let rest = &base[i + 2..];
        let letters = rest.chars().take_while(|c| c.is_ascii_alphabetic()).count();
        let d: String = rest[letters..].chars().take(2).collect();
        // AKM numbers its parts one lower than the industry series
        if base.starts_with("AK93") {
            return Some(match d.as_str() {
                "45" => 128,
                "55" => 256,
                "65" => 512,
                "75" => 1024,
                _ => return None,
            });
        }
        // the x7 parts (one address bit fewer) have the size of their x6
        // siblings; the image finds the address width itself
        Some(match d.as_str() {
            "06" | "07" => 32,
            "46" | "47" => 128,
            "56" | "57" => 256,
            "66" | "67" => 512,
            "76" => 1024,
            "86" => 2048,
            _ => return None,
        })
    }
}

/// DS2431/DS2433 1-Wire EEPROMs on the `ALGO_DS2431` image. Its read
/// stream is the memory followed by the 16-byte register page (protection
/// and copy-protection bytes at 0x80).
pub mod onewire {
    use super::Setup;

    pub const IMAGE: &str = "ALGO_DS2431";
    pub const REGISTERS: u32 = 16;

    pub fn setup(memory: u32, t_program: u32) -> Option<Setup> {
        let mut s = Setup::new(super::profile(IMAGE)?, memory, 0, t_program);
        s.size = memory + REGISTERS;
        Some(s)
    }
}

/// Parallel NOR flash (29/39/49-series) on the `ALGO_NOR_*` images.
pub mod nor {
    use super::Setup;

    /// Command that erases the whole chip; the MCU answers with a status.
    pub const CMD_ERASE: u8 = 0x85;

    /// Flash images, whose parts must be erased before programming
    /// (parallel EEPROMs and the self-erasing W29EE page writes are not).
    pub fn is_flash(image: &str) -> bool {
        [
            "ALGO_NOR_",
            "ALGO_S29",
            "ALGO_TE28F",
            "ALGO_JS28F",
            "ALGO_AB28F",
            "ALGO_LH28F",
            "ALGO_N28F",
            "ALGO_M28W",
            "ALGO_29LV",
            "ALGO_PL127J",
            "ALGO_AT49F",
            "ALGO_MX29L",
            "ALGO_MBM29F",
            "ALGO_AM29BL",
            "ALGO_FWH_",
        ]
        .iter()
        .any(|p| image.starts_with(p))
    }

    pub fn setup(size: u32, t_erase: u32, t_program: u32) -> Setup {
        Setup::new(
            super::profile("ALGO_NOR_8_1").unwrap(),
            size,
            t_erase,
            t_program,
        )
    }
}

/// Parallel NAND flash on the `ALGO_NAND_*` / `ALGO_ONENAND_*` images.
pub mod nand {
    pub fn is_image(image: &str) -> bool {
        ["ALGO_NAND_", "ALGO_ONENAND_", "ALGO_MUXONENAND_"]
            .iter()
            .any(|p| image.starts_with(p))
    }
}

/// Microcontrollers on their own logic images (8051, AVR, ...): read,
/// verify, erase and program flash, data EEPROM and configuration bytes in
/// one stream.
pub mod mcu {
    /// Images whose parameter block and erase / program sequence (ID check
    /// `61`, erase `85`, program `7A` with the read stream, verify `6A`) were
    /// checked against the vendor software.
    pub const IMAGES: &[&str] = &[
        "ALGO_AT89C2051",
        "ALGO_AT89C52",
        "ALGO_AT89C55WD",
        "ALGO_AT89S8253",
        "ALGO_ATMEL_ATMEGA",
        "ALGO_PIC12F508",
        "ALGO_PIC12F683",
        "ALGO_PIC16F527",
        "ALGO_PIC16F54",
        "ALGO_PIC16F616",
        "ALGO_PIC16F19XX",
        "ALGO_PIC16F648A",
        "ALGO_PIC16F723A",
        "ALGO_PIC16F7X",
        "ALGO_PIC16F87X",
        "ALGO_PIC16F87XA",
        "ALGO_PIC16F88X",
        "ALGO_PIC16F8X",
        "ALGO_PIC18F4XXX",
        "ALGO_PIC18FXXK80",
        "ALGO_PIC1XF182X",
        "ALGO_CS8955",
        "ALGO_CS8955_40",
        "ALGO_MTV416",
        "ALGO_MTV416_40",
        "ALGO_S3F9454",
        "ALGO_TP280X",
        "ALGO_W78E65",
        "ALGO_W78E65_40",
        "ALGO_W79E632",
        "ALGO_W79E632_40",
    ];

    pub fn is_image(image: &str) -> bool {
        IMAGES.contains(&image)
    }

    /// Images that program the configuration / lock bytes (the end of the
    /// stream) once more with `9A` after the verify pass.
    pub const CONFIG_AFTER_WRITE: &[&str] = &[
        "ALGO_AT89S8253",
        "ALGO_ATMEL_ATMEGA",
        "ALGO_W78E65",
        "ALGO_W78E65_40",
        "ALGO_W79E632",
        "ALGO_W79E632_40",
    ];

    pub const CMD_CONFIG: u8 = 0x9A;

    /// Every image's erase and program sequence was captured from the
    /// vendor software.
    pub fn writable(image: &str) -> bool {
        is_image(image)
    }

    pub fn config_after_write(image: &str) -> bool {
        CONFIG_AFTER_WRITE.contains(&image)
    }
}

/// GAL / ATF PLDs on the `ALGO_GAL16V8D` and `ALGO_ATF22V10C` images; a read
/// returns one byte per fuse (`01` = intact).
pub mod pld {
    pub fn is_image(image: &str) -> bool {
        matches!(image, "ALGO_GAL16V8D" | "ALGO_ATF22V10C")
    }
}

/// Profile for images without a captured one: the rails come from the part
/// record, the remaining fields are the same for every captured image.
pub const GENERIC: Profile = p(0x00C2, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE);

pub fn profile_or_generic(image: &str) -> Profile {
    profile(image).unwrap_or(GENERIC)
}

/// Profile of a logic image, as the vendor software programs it for every
/// part using that image (captured per image; see docs/PROTOCOL.md).
pub fn profile(image: &str) -> Option<Profile> {
    let image = image.trim_end_matches(".DAT");
    PROFILES.iter().find(|(n, _)| *n == image).map(|&(_, p)| p)
}

const fn p(level: u16, ctrl: u16, vpp: u16, vcc: u16, f36: u32, f40: u32, t0: u8) -> Profile {
    Profile {
        level,
        ctrl,
        vpp,
        vcc,
        flags36: f36,
        flags40: f40,
        tail0: t0,
    }
}

static PROFILES: &[(&str, Profile)] = &[
    (
        "ALGO_27_8",
        p(0x00C0, 0x008D, 0x0294, 0x0294, 0x1, 0x8D0000, 0xEE),
    ),
    (
        "ALGO_29LV651_48_16BIT",
        p(0x00C4, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_93_3_16",
        p(0x009E, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_DS2431",
        p(0x00C6, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_AM29BL_S56_16BIT",
        p(0x00C4, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_AT49F1024",
        p(0x00A8, 0x0212, 0x0294, 0x0258, 0x0100_0001, 0x0, 0xEE),
    ),
    (
        "ALGO_LH28F_2_16BIT",
        p(0x00C8, 0x008D, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_LH28F_3_16BIT",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_LH28F_56_16BIT",
        p(0x00CD, 0x00A6, 0x0294, 0x0220, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_LH28F_TOP_56_16BIT",
        p(0x00CD, 0x00A6, 0x0294, 0x0220, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_M2716",
        p(0x009E, 0x000D, 0x0294, 0x02C6, 0x1, 0x80, 0xEE),
    ),
    (
        "ALGO_M27V322",
        p(0x009E, 0x008D, 0x0294, 0x02BC, 0x1, 0x8D_0085, 0xEE),
    ),
    (
        "ALGO_MBM29F_48_16BIT",
        p(0x00A8, 0x008D, 0x0294, 0x0258, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_MX29L_48_16BIT",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_BR90XX",
        p(0x009E, 0x0212, 0x0294, 0x0294, 0x0108_0001, 0x0, 0xEE),
    ),
    (
        "ALGO_M35080",
        p(0x009E, 0x0212, 0x0294, 0x02BC, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_AB28F_44_16BIT",
        p(0x00A8, 0x008D, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_AM27C2048",
        p(0x009E, 0x0085, 0x0294, 0x02C6, 0x1, 0x80, 0xEE),
    ),
    (
        "ALGO_CAT1023",
        p(0x009E, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_EEPROM_1",
        p(0x009E, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_FM18W08",
        p(0x009E, 0x0212, 0x0294, 0x02BC, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_FWH_LPC",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x82000001, 0x0, 0xEE),
    ),
    (
        "ALGO_JS28F512M_56_16BIT",
        p(0x00C4, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_JS28F_P33_56_16BIT",
        p(0x00DC, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_JS28F_P33_BGA64_16BIT",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_LH28F_1_16BIT",
        p(0x00C2, 0x008D, 0x0294, 0x0258, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_LH28F_4_16BIT",
        p(0x00C2, 0x008D, 0x0294, 0x0258, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_M2732A",
        p(0x009E, 0x0083, 0x0294, 0x02C6, 0x1, 0x94, 0xEE),
    ),
    (
        "ALGO_M27C1001",
        p(0x009E, 0x0083, 0x0294, 0x02C6, 0x1, 0x80, 0xEE),
    ),
    (
        "ALGO_M27C128",
        p(0x009E, 0x0088, 0x0294, 0x02C6, 0x1, 0x94, 0xEE),
    ),
    (
        "ALGO_M27C256",
        p(0x009E, 0x0085, 0x0294, 0x02C6, 0x1, 0x85, 0xEE),
    ),
    (
        "ALGO_M27C4001",
        p(0x009E, 0x0085, 0x0294, 0x02C6, 0x1, 0x85, 0xEE),
    ),
    (
        "ALGO_M27C4002",
        p(0x009E, 0x0083, 0x0294, 0x02C6, 0x1, 0x80, 0xEE),
    ),
    (
        "ALGO_M27C512",
        p(0x009E, 0x0083, 0x0294, 0x02C6, 0x1, 0x94, 0xEE),
    ),
    (
        "ALGO_M27C801",
        p(0x009E, 0x0083, 0x0294, 0x02C6, 0x1, 0x8D0080, 0xEE),
    ),
    (
        "ALGO_M28W_64_16BIT",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_N28F010",
        p(0x00A8, 0x008D, 0x0294, 0x02BC, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_NOR_16_1",
        p(0x00C8, 0x008D, 0x0294, 0x0294, 0x80000001, 0x0, 0xEE),
    ),
    (
        "ALGO_NOR_8_1",
        p(0x00A8, 0x0212, 0x0294, 0x0258, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_PL127J_56_16BIT",
        p(0x00C4, 0x0295, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_S29AL_64_16BIT",
        p(0x00C4, 0x008D, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_S29GL_48_8BIT",
        p(0x00C4, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_S29GL_56_16BIT",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_S29GL_56_1_16BIT",
        p(0x00C8, 0x008D, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_S29GL_56_8BIT",
        p(0x00C4, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_S29GL_DD_56_16BIT",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_TE28F_48_16BIT",
        p(0x00C4, 0x00D3, 0x0294, 0x0294, 0x1, 0x0, 0xEE),
    ),
    (
        "ALGO_TE28F_56_16BIT",
        p(0x00C8, 0x0212, 0x0294, 0x0294, 0x1, 0x0, 0x00),
    ),
    (
        "ALGO_W27C010",
        p(0x009E, 0x008D, 0x0294, 0x02BC, 0x1, 0x8D0000, 0xEE),
    ),
    (
        "ALGO_W27C257",
        p(0x009E, 0x008D, 0x0294, 0x02BC, 0x1, 0x790000, 0xEE),
    ),
    (
        "ALGO_W27C512",
        p(0x009E, 0x008D, 0x0294, 0x02BC, 0x1, 0x8D0000, 0xEE),
    ),
    (
        "ALGO_W29EE512P",
        p(0x00A8, 0x0212, 0x0294, 0x0258, 0x1, 0x0, 0xEE),
    ),
];

/// Images whose whole read/write flow has been checked on hardware with
/// this driver. The others use rails and parameters captured from the
/// vendor software for a representative part of the same image.
pub const VERIFIED: &[&str] = &["ALGO_93_3_16"];

pub fn verified(image: &str) -> bool {
    VERIFIED.contains(&image.trim_end_matches(".DAT"))
}

/// UV/OTP EPROM images: the programming voltage differs per part and is not
/// part of the captured profile, so these parts are read-only here. NAND
/// images are read-only until their erase and program flows are captured.
pub fn writable(image: &str) -> bool {
    read_only_reason(image, false).is_none()
}

fn is_eprom(image: &str) -> bool {
    ["ALGO_M27", "ALGO_AM27", "ALGO_W27", "ALGO_MX27", "ALGO_27_"]
        .iter()
        .any(|p| image.starts_with(p))
}

/// Why programming / erasing a part on this image is refused, if it is.
pub fn read_only_reason(image: &str, erase: bool) -> Option<&'static str> {
    if is_eprom(image) {
        Some(if erase {
            "EPROMs are erased with UV light"
        } else {
            "Programming EPROMs is not supported (the programming voltage of each part is \
             not known); reading and verifying work"
        })
    } else if image == onewire::IMAGE {
        Some(
            "Erasing and programming 1-Wire EEPROMs is not supported yet (the register page in the \
             buffer could write-protect the part for good); reading and verifying work",
        )
    } else {
        None
    }
}

/// True if the image file can be found (does not touch the hardware).
pub fn image_available(name: &str) -> bool {
    find_image(name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microwire_block_matches_capture() {
        // 93C46 parameter block as sent by the vendor software
        let want: [u8; 40] = [
            0x80, 0, 0, 0, 0, 0, 0x9e, 0, 0x12, 2, 0x11, 2, 0x94, 2, 0x94, 2, 0, 0, 0, 0, 0, 0, 0,
            0, 8, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0x10, 0, 1, 0, 0, 0,
        ];
        let b = microwire::setup(128).params();
        assert_eq!(&b[..40], &want);
        assert!(b[40..].iter().all(|&x| x == 0));
    }

    #[test]
    fn nor_block_matches_capture() {
        // SST39SF040 parameter block as sent by the vendor software
        let want: [u8; 40] = [
            0, 0, 8, 0, 0, 0, 0xa8, 0, 0x12, 2, 0x11, 2, 0x94, 2, 0x58, 2, 0x50, 0xc3, 0, 0, 0xf4,
            1, 0, 0, 8, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0x10, 0, 1, 0, 0, 0,
        ];
        let s = nor::setup(0x80000, 50000, 500);
        assert_eq!(&s.params()[..40], &want);
        let r = s.rails();
        assert_eq!((r[1], r[15], r[18], r[19]), (0xA8, 0x294, 0x258, 0x258));
    }

    #[test]
    fn gl_block_matches_capture() {
        // EN29GL064B (8-bit bus) parameter block as sent by the vendor software
        let want: [u8; 40] = [
            0, 0, 0x80, 0, 0, 0, 0xc4, 0, 0x12, 2, 0x11, 2, 0x94, 2, 0x94, 2, 0, 0, 0, 0, 0xc8, 0,
            0, 0, 0x20, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0x10, 0, 1, 0, 0, 0,
        ];
        let mut s = Setup::new(profile("ALGO_S29GL_48_8BIT").unwrap(), 0x80_0000, 0, 200);
        s.buffer = 32;
        s.page = 0x100;
        assert_eq!(&s.params()[..40], &want);
    }

    #[test]
    fn microwire_sizes() {
        assert_eq!(microwire::size_from_name("93C46@SOIC8"), Some(128));
        assert_eq!(microwire::size_from_name("93LC86B"), Some(2048));
        assert_eq!(microwire::size_from_name("AT93C66A"), Some(512));
        // sizes the vendor software sends for the x7 parts
        assert_eq!(microwire::size_from_name("KM93C07"), Some(32));
        assert_eq!(microwire::size_from_name("ST93C47C(8BIT)"), Some(128));
        assert_eq!(microwire::size_from_name("AT93C57(16BIT)"), Some(256));
        assert_eq!(microwire::size_from_name("KM93C67(8BIT)"), Some(512));
        assert_eq!(microwire::size_from_name("AK93C45AF@SOIC8"), Some(128));
        assert_eq!(microwire::size_from_name("AK93C75A@(ISP)"), Some(1024));
        assert_eq!(microwire::size_from_name("AK93C10A@(ISP)"), None);
    }

    #[test]
    fn padding() {
        assert_eq!(blocks(&[1, 2, 3]).len(), 32768);
        assert_eq!(blocks(&vec![0; 180124]).len(), 6 * 32768);
    }
}
