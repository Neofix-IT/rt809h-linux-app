//! Full part list (names, makers, capacities, JEDEC IDs) for every chip the
//! RT809H handles, with the chip family each part belongs to. Only chip
//! specifications are stored here; see `data/vendor_chips.tsv`.

use std::sync::OnceLock;

use crate::chips::{self, Chip};
use crate::protocol::Voltage;
use crate::{avr, ene, i2c, image, ite, spi_eeprom, spi_nand};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Family {
    Spi,
    I2c,
    Microwire,
    ParallelNor,
    Eprom,
    Eeprom,
    Nand,
    Emmc,
    Mcu,
    Pld,
    OneWire,
}

impl Family {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "spi" => Family::Spi,
            "i2c" => Family::I2c,
            "mw" => Family::Microwire,
            "nor" => Family::ParallelNor,
            "eprom" => Family::Eprom,
            "eeprom" => Family::Eeprom,
            "nand" => Family::Nand,
            "emmc" => Family::Emmc,
            "mcu" => Family::Mcu,
            "pld" => Family::Pld,
            "1wire" => Family::OneWire,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Family::Spi => "SPI flash",
            Family::I2c => "I2C EEPROM",
            Family::Microwire => "Microwire EEPROM",
            Family::ParallelNor => "Parallel NOR flash",
            Family::Eprom => "EPROM",
            Family::Eeprom => "Parallel EEPROM",
            Family::Nand => "NAND flash",
            Family::Emmc => "eMMC",
            Family::Mcu => "Microcontroller",
            Family::Pld => "PLD",
            Family::OneWire => "1-Wire EEPROM",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VendorChip {
    pub family: Family,
    pub maker: &'static str,
    pub name: &'static str,
    /// capacity in bytes (NAND: pages including the spare area)
    pub size: u64,
    pub id: u32,
    /// programming algorithm reference (logic image name for families that
    /// need one)
    pub algo: &'static str,
    /// erase / program timeouts from the part record (image families)
    pub t_erase: u32,
    pub t_program: u32,
    /// write buffer / page sizes from the part record (image families)
    pub buffer: u32,
    pub page: u32,
    /// rail codes from the part record (logic level, control word, Vpp,
    /// Vcc); 0 where the record keeps the default
    pub level: u16,
    pub ctrl: u16,
    pub vpp: u16,
    pub vcc: u16,
    /// further record fields as `offset=value` pairs (hex, `;`-separated)
    pub extra: &'static str,
}

/// What the native driver does with a part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    /// 25-series SPI NOR flash with the standard command set.
    Spi(Chip),
    /// 24xx I2C EEPROM.
    I2c(i2c::EepromGeometry),
    /// Runs on a logic image inside the programmer.
    Image(&'static str, image::Setup),
    /// SPI NAND flash (raw pages, spare area included).
    SpiNand(SpiNandPart),
    /// 25xx/95xx SPI EEPROM of this many bytes.
    SpiEeprom(u32),
    /// AT45DB DataFlash.
    DataFlash(crate::dataflash::DataFlashPart),
    /// OTP area (security registers) of a 25-series flash.
    SpiOtp(crate::spi_otp::OtpPart),
    /// AVR microcontroller on the ISP header.
    Avr(&'static avr::AvrPart, avr::Memory),
    /// ENE embedded controller, in circuit over EDI.
    Ene(&'static ene::EnePart),
    /// ITE embedded controller, in circuit over its SMBus debug port.
    Ite(&'static ite::ItePart),
    /// STM32 (and compatible) microcontroller over SWD.
    Stm32(&'static crate::stm32::Stm32Part),
    /// Nordic nRF51/nRF52 over SWD.
    Nrf(&'static crate::nrf::NrfPart),
    /// AT89S51/S52 in circuit over their serial programming interface.
    At89(&'static crate::at89::At89Part),
}

impl Driver {
    /// Bytes read from / written to the part.
    pub fn size(&self) -> u32 {
        match self {
            Driver::Spi(c) => c.size,
            Driver::I2c(g) => g.size,
            Driver::SpiEeprom(n) => *n,
            Driver::DataFlash(d) => d.size,
            Driver::SpiOtp(o) => o.size(),
            Driver::Image(_, s) => s.buffer_size(),
            Driver::SpiNand(n) => n.geometry.size(),
            Driver::Avr(p, avr::Memory::Flash) => p.flash,
            Driver::Avr(p, avr::Memory::Eeprom) => p.eeprom as u32,
            Driver::Ene(p) => p.size,
            Driver::Ite(p) => p.size,
            Driver::Stm32(p) => p.flash,
            Driver::Nrf(p) => p.flash,
            Driver::At89(p) => p.flash,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpiNandPart {
    pub geometry: spi_nand::NandGeometry,
    pub voltage: Voltage,
    /// maker and device ID bytes, if the part has a known ID
    pub id: Option<[u8; 2]>,
}

impl VendorChip {
    pub fn driver(&self) -> Option<Driver> {
        if self.family == Family::Mcu && self.algo == "ARM_SWD" {
            return crate::stm32::find(self.name)
                .map(Driver::Stm32)
                .or_else(|| crate::nrf::find(self.name).map(Driver::Nrf));
        }
        if self.family == Family::Mcu && self.algo == "AT89_ISP" {
            return crate::at89::find(self.name).map(Driver::At89);
        }
        if self.family == Family::Mcu && matches!(self.algo, "ALGO_KB9012" | "ALGO_KB9052") {
            if let Some(p) = ene::find(self.name) {
                return Some(Driver::Ene(p));
            }
        }
        if self.family == Family::Mcu {
            if let Some(p) = ite::find(self.name) {
                return Some(Driver::Ite(p));
            }
            if let Some(p) = avr::find(self.name) {
                return Some(Driver::Avr(p, avr::Memory::Flash));
            }
        }
        let size32 = u32::try_from(self.size).unwrap_or(0);
        match self.family {
            Family::Spi if self.algo == "ALGO_45_1" && self.id != 0 && self.size > 0 => {
                Some(Driver::Spi(Chip {
                    family: chips::Family::PageErase,
                    ..self.as_spi_chip()
                }))
            }
            Family::Spi if self.algo.starts_with("ALGO_SPI_") && self.algo.contains("_OTP_") => {
                crate::spi_otp::Style::from_name(self.name, self.algo).map(|style| {
                    Driver::SpiOtp(crate::spi_otp::OtpPart {
                        style,
                        chip: self.as_spi_chip(),
                    })
                })
            }
            Family::Spi
                if ["25_", "ALGO_25_", "S25FL_"]
                    .iter()
                    .any(|p| self.algo.starts_with(p))
                    && self.id != 0
                    && self.size > 0 =>
            {
                Some(Driver::Spi(self.as_spi_chip()))
            }
            // generic 25-series parts whose record carries no ID: EEPROMs and
            // FRAM by their name, flash by the ID the chip reports
            Family::Spi if self.algo == "25_1" && self.id == 0 && size32 > 0 => {
                if spi_eeprom::is_eeprom_name(self.name) {
                    Some(Driver::SpiEeprom(size32))
                } else {
                    Some(Driver::Spi(self.as_spi_chip()))
                }
            }
            Family::Spi if self.algo.starts_with("ALGO_ISP_AT45DB") && self.buffer > 0 => {
                let id = [(self.id >> 16) as u8, (self.id >> 8) as u8];
                Some(Driver::DataFlash(crate::dataflash::DataFlashPart {
                    size: size32,
                    page: self.buffer,
                    id: (id != [0, 0]).then_some(id),
                }))
            }
            Family::Spi if self.algo == "ALGO_SPINAND_1" => {
                let ecc = self.name.contains("(ECC_EN)");
                let geometry = if self.name.contains("(OTP)") && size32 < 1 << 20 {
                    spi_nand::NandGeometry::otp(size32, self.buffer, ecc)?
                } else {
                    spi_nand::NandGeometry::from_raw(size32, self.buffer, ecc)?
                };
                let id = [(self.id >> 8) as u8, self.id as u8];
                Some(Driver::SpiNand(SpiNandPart {
                    geometry,
                    voltage: if spi_nand::low_voltage(self.name) {
                        Voltage::V1_8
                    } else {
                        Voltage::V3_3
                    },
                    id: (id != [0, 0]).then_some(id),
                }))
            }
            Family::Spi if self.algo.starts_with("SPI_95") => spi_eeprom::size_from_name(self.name)
                .or((size32 > 0).then_some(size32))
                .map(Driver::SpiEeprom),
            Family::I2c if self.algo.starts_with("24_") => {
                i2c::EepromGeometry::from_name(self.name).map(Driver::I2c)
            }
            Family::OneWire if self.algo == image::onewire::IMAGE && size32 > 0 => {
                let mut s = image::onewire::setup(size32, self.t_program)?;
                if self.buffer > 0 {
                    s.buffer = u16::try_from(self.buffer).ok()?;
                }
                if self.page > 0 {
                    s.page = self.page as u16;
                }
                Some(Driver::Image(self.algo, s))
            }
            Family::Spi | Family::I2c | Family::OneWire => None,
            Family::Nand if image::nand::is_image(self.algo) => self.nand_setup(size32),
            Family::Pld if image::pld::is_image(self.algo) => self
                .record_setup(size32)
                .map(|s| Driver::Image(self.algo, s)),
            Family::Mcu if image::mcu::is_image(self.algo) => self.mcu_setup(size32),
            _ => {
                let size = match self.family {
                    // 93xx records carry a placeholder size; BR90xx and M35xxx
                    // ones are right
                    Family::Microwire if self.algo == image::microwire::IMAGE => {
                        image::microwire::size_from_name(self.name)?
                    }
                    _ if size32 > 0 => size32,
                    _ => return None,
                };
                let mut s = image::Setup::new(
                    image::profile(self.algo)?,
                    size,
                    self.t_erase,
                    self.t_program,
                );
                if self.buffer > 0 {
                    s.buffer = u16::try_from(self.buffer).ok()?;
                }
                if self.page > 0 {
                    s.page = self.page as u16;
                }
                self.apply_rails(&mut s);
                Some(Driver::Image(self.algo, s))
            }
        }
    }

    /// A further field of the part record by its offset, if the record sets it.
    pub fn field(&self, offset: u32) -> Option<u32> {
        self.extra.split(';').find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (u32::from_str_radix(k, 16).ok()? == offset)
                .then(|| u32::from_str_radix(v, 16).ok())
                .flatten()
        })
    }

    /// Parallel NAND on a NAND logic image: the parameter block carries the
    /// page count, page size (spare area included), pages per block, bus
    /// code and two geometry codes from the part record.
    fn nand_setup(&self, size: u32) -> Option<Driver> {
        if self.buffer == 0 {
            return None;
        }
        let mut s = self.record_setup(size)?;
        s.count = size / self.buffer;
        s.block = self.field(0x118)? as u16;
        s.id = image::PartId::new(&((self.id >> 16) as u16).to_be_bytes());
        Some(Driver::Image(self.algo, s))
    }

    /// Microcontrollers on their logic images. A read streams the flash, then
    /// the data EEPROM (record page field) and the configuration bytes
    /// (fuses, lock bits; record 0xA8).
    fn mcu_setup(&self, size: u32) -> Option<Driver> {
        let mut s = self.record_setup(size)?;
        s.config = self.field(0xa8).unwrap_or(0) as u16;
        s.size = size + u32::from(s.page) + u32::from(s.config);
        s.tail[15] = self.field(0xac).unwrap_or(0) as u8;
        if self.algo.starts_with("ALGO_PIC18") {
            // flash, the 8 user ID bytes, configuration bytes (0xAC) and
            // EEPROM (0x132) at the addresses in 0x126, 0x12E and 0x12A
            let parts = [
                (0, self.field(0x118)?),
                (self.field(0x126)?, 8),
                (self.field(0x12e)?, self.field(0xac)?),
                (self.field(0x12a)?, self.field(0x132).unwrap_or(0)),
            ];
            // parts without EEPROM (PIC18F2410) end the buffer after the
            // configuration bytes
            if parts
                .iter()
                .any(|&(a, n)| n > 0 && u64::from(a) + u64::from(n) > u64::from(size))
            {
                return None;
            }
            s.size = parts.iter().map(|p| p.1).sum();
            s.layout = Some(image::Layout { size, parts });
        }
        // 8051 and AVR images answer `61` with the record ID least significant
        // byte first (AT89C2051: 21 1E); how the PIC images compare their
        // device ID word is not known
        if !self.algo.starts_with("ALGO_PIC") {
            s.id = image::PartId::from_word_le(self.id);
        }
        Some(Driver::Image(self.algo, s))
    }

    /// The parameter block as the part record sets it: capacity, timeouts,
    /// buffer, page, block and bus fields, the flag bytes at 38 and 39, and
    /// bytes 40..64 copied from record bytes 0x126..0x13E (byte 42 one above
    /// the record value).
    fn record_setup(&self, size: u32) -> Option<image::Setup> {
        if size == 0 {
            return None;
        }
        let mut s = image::Setup::new(
            image::profile_or_generic(self.algo),
            size,
            self.t_erase,
            self.t_program,
        );
        if self.buffer > 0 {
            s.buffer = u16::try_from(self.buffer).ok()?;
        }
        s.page = u16::try_from(self.page).ok()?;
        // block (0x118) and bus (0x11A) fields; PIC records start with a bus
        // field of 0, the others with 0x100, and a block field above 0xFFFF
        // runs into the bus field (PIC18F46K80: 0x10000 -> bus 1)
        let bus: u16 = if self.algo.starts_with("ALGO_PIC") {
            0
        } else {
            0x100
        };
        let [b0, b1, b2, b3] = self.overlay(0x118, [0, 0, bus as u8, (bus >> 8) as u8]);
        s.block = u16::from_le_bytes([b0, b1]);
        s.bus = u16::from_le_bytes([b2, b3]);
        let byte = |o| self.field(o).unwrap_or(0) & 0xFF;
        // PLD records mark PLCC variants with bit 2 of 0x125, which does not
        // reach the block (GAL22V10D@PLCC28: 7 -> 3); MCUs send the value as is
        let mode = if image::pld::is_image(self.algo) {
            byte(0x125) & 3
        } else {
            byte(0x125)
        };
        s.profile.flags36 = 1 | byte(0x124) << 16 | mode << 24;
        let mut region = self.record_bytes::<4>(0x126);
        if let Some(v) = self.field(0x128) {
            region[2] = (v + 1) as u8;
        }
        s.profile.flags40 = u32::from_le_bytes(region);
        s.tail = self.record_bytes(0x12a);
        self.apply_rails(&mut s);
        Some(s)
    }

    /// Record bytes `from..from + N` as the extra fields set them. A field
    /// covers two bytes, or more where its value needs them (PIC18F46K80:
    /// 0x118 = 0x10000 reaches 0x11A); a field at a higher offset (NAND 0x132
    /// and 0x133) keeps its own bytes.
    fn record_bytes<const N: usize>(&self, from: u32) -> [u8; N] {
        self.overlay(from, [0; N])
    }

    /// `base` with the record bytes `from..from + N` the extra fields set.
    fn overlay<const N: usize>(&self, from: u32, mut out: [u8; N]) -> [u8; N] {
        let mut fields: Vec<(u32, u32)> = self
            .extra
            .split(';')
            .filter_map(|kv| {
                let (k, v) = kv.split_once('=')?;
                Some((
                    u32::from_str_radix(k, 16).ok()?,
                    u32::from_str_radix(v, 16).ok()?,
                ))
            })
            .collect();
        fields.sort_unstable();
        for (off, v) in fields {
            let n = (4 - v.leading_zeros() as usize / 8).max(2);
            for (i, &b) in v.to_le_bytes()[..n].iter().enumerate() {
                if let Some(at) = (off + i as u32).checked_sub(from) {
                    if let Some(slot) = out.get_mut(at as usize) {
                        *slot = b;
                    }
                }
            }
        }
        out
    }

    /// Apply the rail codes of the part record on top of an image profile.
    /// The control word goes out one above the record value (`0x212` when
    /// the record has none), the other rails as recorded (`0x294` where the
    /// record keeps the default).
    fn apply_rails(&self, s: &mut image::Setup) {
        if self.level != 0 {
            s.profile.level = self.level;
        }
        s.profile.ctrl = if self.ctrl != 0 { self.ctrl + 1 } else { 0x212 };
        s.profile.vpp = if self.vpp != 0 {
            self.vpp
        } else {
            image::RAIL_DEFAULT
        };
        s.profile.vcc = if self.vcc != 0 {
            self.vcc
        } else {
            image::RAIL_DEFAULT
        };
    }

    pub fn supported(&self) -> bool {
        self.driver().is_some()
    }

    fn as_spi_chip(&self) -> Chip {
        let known = chips::CHIPS.iter().find(|c| c.id == self.id);
        Chip {
            vendor: if self.maker.is_empty() {
                known
                    .map(|c| c.vendor)
                    .unwrap_or_else(|| chips::manufacturer_name((self.id >> 16) as u8))
            } else {
                self.maker
            },
            name: self.name,
            id: self.id,
            size: u32::try_from(self.size).unwrap_or(0),
            voltage: known
                .map(|c| c.voltage)
                .unwrap_or_else(|| guess_voltage(self.id)),
            family: known.map(|c| c.family).unwrap_or(chips::Family::Standard),
        }
    }
}

/// Supply voltage for an SPI flash that is not in the curated table:
/// the 1.8 V product lines of the large vendors use their own ID ranges.
fn guess_voltage(id: u32) -> Voltage {
    let (mfr, kind) = ((id >> 16) as u8, (id >> 8) as u8);
    let low = matches!(
        (mfr, kind),
        (0xEF, 0x60)
            | (0xEF, 0x80)
            | (0xC2, 0x25)
            | (0xC2, 0x28)
            | (0xC8, 0x60)
            | (0xC8, 0x63)
            | (0x1C, 0x38)
            | (0x20, 0xBB)
            | (0x9D, 0x70)
    );
    if low {
        Voltage::V1_8
    } else {
        Voltage::V3_3
    }
}

static DATA: &str = include_str!("../data/vendor_chips.tsv");

fn hex16(v: Option<&str>) -> u16 {
    v.and_then(|v| u16::from_str_radix(v, 16).ok()).unwrap_or(0)
}

pub fn all() -> &'static [VendorChip] {
    static ALL: OnceLock<Vec<VendorChip>> = OnceLock::new();
    ALL.get_or_init(|| {
        DATA.lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .filter_map(|l| {
                let mut f = l.split('\t');
                Some(VendorChip {
                    family: Family::parse(f.next()?)?,
                    maker: f.next()?,
                    name: f.next()?,
                    size: f.next()?.parse().ok()?,
                    id: u32::from_str_radix(f.next()?, 16).ok()?,
                    algo: f.next().unwrap_or(""),
                    t_erase: f.next().and_then(|v| v.parse().ok()).unwrap_or(0),
                    t_program: f.next().and_then(|v| v.parse().ok()).unwrap_or(0),
                    buffer: f.next().and_then(|v| v.parse().ok()).unwrap_or(0),
                    page: f.next().and_then(|v| v.parse().ok()).unwrap_or(0),
                    level: hex16(f.next()),
                    ctrl: hex16(f.next()),
                    vpp: hex16(f.next()),
                    vcc: hex16(f.next()),
                    extra: f.next().unwrap_or(""),
                })
            })
            .chain(avr::all_parts().map(|p| VendorChip {
                family: Family::Mcu,
                maker: "Microchip (Atmel)",
                name: p.name,
                size: p.flash as u64,
                id: u32::from_be_bytes([0, p.signature[0], p.signature[1], p.signature[2]]),
                algo: match p.bus {
                    avr::Bus::Isp => "AVR_ISP",
                    avr::Bus::Updi(_) => "AVR_UPDI",
                    avr::Bus::Tpi => "AVR_TPI",
                },
                t_erase: 0,
                t_program: 0,
                buffer: p.page as u32,
                page: 0,
                level: 0,
                ctrl: 0,
                vpp: 0,
                vcc: 0,
                extra: "",
            }))
            .chain(
                crate::stm32::PARTS
                    .iter()
                    .map(|p| (p.maker(), p.name, p.flash))
                    .chain(
                        crate::nrf::PARTS
                            .iter()
                            .map(|p| ("Nordic Semiconductor", p.name, p.flash)),
                    )
                    .map(swd_part),
            )
            .chain(crate::at89::PARTS.iter().map(|p| VendorChip {
                algo: "AT89_ISP",
                id: u32::from_be_bytes([0, p.signature[0], p.signature[1], p.signature[2]]),
                buffer: 256,
                ..swd_part(("Atmel", p.name, p.flash))
            }))
            .collect()
    })
}

/// Part list entry of a microcontroller programmed over SWD.
fn swd_part((maker, name, flash): (&'static str, &'static str, u32)) -> VendorChip {
    VendorChip {
        family: Family::Mcu,
        maker,
        name,
        size: flash as u64,
        id: 0,
        algo: "ARM_SWD",
        t_erase: 0,
        t_program: 0,
        buffer: 0,
        page: 0,
        level: 0,
        ctrl: 0,
        vpp: 0,
        vcc: 0,
        extra: "",
    }
}

/// Case-insensitive search on maker and part name.
pub fn search(q: &str) -> Vec<&'static VendorChip> {
    let q = q.to_ascii_uppercase();
    all()
        .iter()
        .filter(|c| {
            q.is_empty()
                || c.name.to_ascii_uppercase().contains(&q)
                || c.maker.to_ascii_uppercase().contains(&q)
        })
        .collect()
}

/// Parts the native driver handles (computed once).
pub fn supported() -> &'static [&'static VendorChip] {
    static S: OnceLock<Vec<&'static VendorChip>> = OnceLock::new();
    S.get_or_init(|| all().iter().filter(|c| c.supported()).collect())
}

/// Like [`search`], limited to supported parts.
pub fn search_supported(q: &str) -> Vec<&'static VendorChip> {
    let q = q.to_ascii_uppercase();
    supported()
        .iter()
        .copied()
        .filter(|c| {
            q.is_empty()
                || c.name.to_ascii_uppercase().contains(&q)
                || c.maker.to_ascii_uppercase().contains(&q)
        })
        .collect()
}

/// Exact part name (case-insensitive), preferring supported entries.
pub fn find(name: &str) -> Option<&'static VendorChip> {
    let mut hits = all().iter().filter(|c| c.name.eq_ignore_ascii_case(name));
    let first = hits.next()?;
    Some(
        std::iter::once(first)
            .chain(hits)
            .find(|c| c.supported())
            .unwrap_or(first),
    )
}

/// (supported, total) part counts per family.
pub fn coverage() -> Vec<(Family, usize, usize)> {
    let mut v: Vec<(Family, usize, usize)> = Vec::new();
    for c in all() {
        let i = match v.iter().position(|e| e.0 == c.family) {
            Some(i) => i,
            None => {
                v.push((c.family, 0, 0));
                v.len() - 1
            }
        };
        v[i].2 += 1;
        if c.supported() {
            v[i].1 += 1;
        }
    }
    v.sort_by_key(|e| std::cmp::Reverse(e.2));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_nor_images_are_erased_before_programming() {
        for c in all().iter().filter(|c| c.family == Family::ParallelNor) {
            assert!(
                image::nor::is_flash(c.algo) || c.algo == "ALGO_W29EE512P",
                "{} on {}",
                c.name,
                c.algo
            );
        }
        assert!(!image::nor::is_flash("ALGO_EEPROM_1"));
    }

    #[test]
    fn loads_and_classifies() {
        assert!(all().len() > 20000);
        // every row of the list loads, including parts above 4 GiB
        let rows = DATA
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
            .count();
        assert_eq!(
            all().len()
                - avr::all_parts().count()
                - crate::stm32::PARTS.len()
                - crate::nrf::PARTS.len()
                - crate::at89::PARTS.len(),
            rows
        );
        let at89 = find("AT89S52(ISP)").unwrap();
        assert!(matches!(at89.driver(), Some(Driver::At89(p)) if p.flash == 8192));
        let st = find("STM32F103x8").unwrap();
        assert!(matches!(st.driver(), Some(Driver::Stm32(p)) if p.flash == 65536));
        let nrf = find("nRF52840").unwrap();
        assert!(matches!(nrf.driver(), Some(Driver::Nrf(p)) if p.flash == 1 << 20));
        assert!(all().iter().any(|c| c.size > u32::MAX as u64));
        let c = find("W25Q128BV@WSON8").unwrap();
        assert_eq!(c.id, 0xEF4018);
        assert!(matches!(c.driver(), Some(Driver::Spi(_))));
        let e = find("AT24C02D").unwrap();
        assert_eq!(e.driver().map(|d| d.size()), Some(256));
        let m = find("24LC1025@SOIC8").unwrap();
        assert!(matches!(m.driver(), Some(Driver::I2c(g)) if g.block_shift == 3));
        let n = find("SST39SF040").unwrap();
        assert_eq!(
            n.driver(),
            Some(Driver::Image(
                "ALGO_NOR_8_1",
                image::nor::setup(0x80000, 50000, 500)
            ))
        );
        let a = find("ATmega328P").unwrap();
        assert!(matches!(a.driver(), Some(Driver::Avr(p, _)) if p.flash == 32768));
        let br = find("BR9016F").unwrap();
        let Some(Driver::Image("ALGO_BR90XX", s)) = br.driver() else {
            panic!("no BR90 image driver")
        };
        assert_eq!(&s.params()[..4], &2048u32.to_le_bytes());
        assert_eq!(&s.params()[36..40], &[1, 0, 8, 1]);
        let m35 = find("M35080@SOIC8-150").unwrap();
        let Some(Driver::Image(_, s)) = m35.driver() else {
            panic!("no M35080 image driver")
        };
        assert_eq!((s.size, s.buffer, s.profile.vcc), (1024, 32, 0x2BC));
        assert!(matches!(
            find("GD25Q16C(4*256B OTP)").and_then(|c| c.driver()),
            Some(Driver::SpiOtp(o)) if o.size() == (2 << 20) + 1024 && o.chip.id == 0xC84015
        ));
        assert!(matches!(
            find("GD25LR256F(3*1024B OTP)@SOP8").and_then(|c| c.driver()),
            Some(Driver::SpiOtp(o)) if o.style.size() == 3072 && o.chip.size == 32 << 20
        ));
        assert!(matches!(
            find("W25N01GV(OTP)(ECC_EN)@SOP16").and_then(|c| c.driver()),
            Some(Driver::SpiNand(n)) if n.geometry.otp && n.geometry.pages == 10
        ));
        // DS2431: block as the vendor software sends it, memory plus the
        // register page in the stream
        let Some(Driver::Image(_, s)) = find("DS2431@TO-92").and_then(|c| c.driver()) else {
            panic!("no DS2431 image driver")
        };
        let want: [u8; 40] = [
            0x80, 0, 0, 0, 0, 0, 0xc6, 0, 0x12, 2, 0x11, 2, 0x94, 2, 0x94, 2, 0, 0, 0, 0, 0x40,
            0x1f, 0, 0, 8, 0, 0, 0, 0, 1, 0x10, 0, 0, 0, 0x10, 0, 1, 0, 0, 0,
        ];
        assert_eq!(&s.params()[..40], &want);
        assert_eq!(s.buffer_size(), 144);
        assert!(!image::writable("ALGO_DS2431"));
        // blocks of newly profiled images, as captured from the vendor software
        for (name, hex) in [
            ("LH28F320BFE-PBTL@TSOP48", "00 00 40 00 00 00 c8 00 8d 00 11 02 94 02 94 02 e8 fd 00 00 64 00 00 00 20 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00"),
            ("M27C322", "00 00 40 00 00 00 9e 00 8d 00 11 02 94 02 bc 02 00 00 00 00 32 00 00 00 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 85 00 8d 00"),
            ("AT49F1025@PLCC44", "00 00 02 00 00 00 a8 00 12 02 11 02 94 02 58 02 50 c3 00 00 f4 01 00 00 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 01 00 00 00 00"),
        ] {
            let Some(Driver::Image(_, s)) = find(name).and_then(|c| c.driver()) else {
                panic!("no image driver for {name}")
            };
            let want: Vec<u8> = hex
                .split(' ')
                .map(|b| u8::from_str_radix(b, 16).unwrap())
                .collect();
            assert_eq!(&s.params()[..44], &want[..], "{name}");
        }
        let t = find("ATtiny10").unwrap();
        assert!(matches!(t.driver(), Some(Driver::Avr(p, _)) if p.bus == avr::Bus::Tpi));
        // EN29GL064B: page and buffer fields of the record reach the block
        // exactly as the vendor software sent them
        let gl = find("EN29GL064B@TSOP48").unwrap();
        let Some(Driver::Image(_, s)) = gl.driver() else {
            panic!("no image driver")
        };
        let want: [u8; 40] = [
            0, 0, 0x80, 0, 0, 0, 0xc4, 0, 0x12, 2, 0x11, 2, 0x94, 2, 0x94, 2, 0, 0, 0, 0, 0xc8, 0,
            0, 0, 0x20, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0x10, 0, 1, 0, 0, 0,
        ];
        assert_eq!(&s.params()[..40], &want);
        // GAL16V8D: control word one above the record value, default Vcc
        let g = find("GAL16V8D@PLCC20").unwrap();
        assert_eq!((g.level, g.ctrl, g.vcc), (0x9B, 0x8C, 0));
        assert_eq!(g.field(0x124), Some(0x14));
        // 25-series parts without a record ID
        assert_eq!(
            find("25LC1024@SOIC8").unwrap().driver(),
            Some(Driver::SpiEeprom(131072))
        );
        assert!(
            matches!(find("EN25LF05@SOP8-200").and_then(|c| c.driver()), Some(Driver::Spi(c)) if c.size == 65536)
        );
        assert!(matches!(
            find("M45PE16-V@SO8").and_then(|c| c.driver()),
            Some(Driver::Spi(c)) if c.family == chips::Family::PageErase && c.geometry().sector_erase_only
        ));
        assert!(matches!(
            find("AT45DB041B@SOIC8").and_then(|c| c.driver()),
            Some(Driver::DataFlash(d)) if d.page == 264 && d.pages() == 2048 && d.id.is_none()
        ));
        assert!(matches!(
            find("AT45DB161D(PAGE 512B)@MLF8").and_then(|c| c.driver()),
            Some(Driver::DataFlash(d)) if d.page == 512 && d.id == Some([0x1F, 0x26])
        ));
        let m = find("93C46").unwrap();
        assert_eq!(
            m.driver(),
            Some(Driver::Image("ALGO_93_3_16", image::microwire::setup(128)))
        );
    }

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace()
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect()
    }

    #[test]
    fn nand_blocks_match_capture() {
        // parameter blocks the vendor software sent for these parts
        for (name, want) in [
            (
                "H27U518S2CTR@TSOP48",
                "00 00 02 00 00 00 c4 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 10 02 20 00 01 00 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 01 10 02 00",
            ),
            (
                "NAND01GW3B2BN@TSOP48",
                "00 00 01 00 00 00 c4 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 40 08 40 00 00 00 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 01 10 02 00",
            ),
            (
                "KFG1216U2A@BGA63",
                "00 80 00 00 00 00 c0 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 40 08 40 00 01 00 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 04 10 02 00",
            ),
            (
                "NM1281KSLAXAJ@BGA162",
                "00 00 02 00 00 00 dc 00 12 02 11 02 94 02 68 01 00 00 00 00 00 00 00 00 \
                 80 08 40 00 02 00 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 08 20 02 00",
            ),
        ] {
            let c = find(name).unwrap();
            let Some(Driver::Image(_, s)) = c.driver() else {
                panic!("{name}: no image driver")
            };
            let b = s.params();
            assert_eq!(&b[..56], &hex(want)[..], "{name}");
            assert!(b[56..].iter().all(|&x| x == 0), "{name}");
            assert_eq!(s.size as u64, c.size, "{name}");
        }
        let n = find("H27U518S2CTR@TSOP48").unwrap();
        let Some(Driver::Image(_, s)) = n.driver() else {
            unreachable!()
        };
        assert_eq!(s.id.unwrap().bytes(), [0xAD, 0x76]);
        assert!(!image::writable(n.algo));
    }

    #[test]
    fn pld_blocks_match_capture() {
        for (name, want) in [
            (
                "GAL16V8D@PLCC20",
                "92 08 00 00 00 00 9b 00 8d 00 11 02 94 02 94 02 6e 00 00 00 1e 00 00 00 \
                 40 00 00 00 00 01 00 00 00 00 10 00 01 00 14 00 00 00 79 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 01",
            ),
            (
                "GAL22V10D@PLCC28",
                "04 17 00 00 00 00 9b 00 8d 00 11 02 94 02 94 02 a0 00 00 00 2d 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 18 03 00 00 6f 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 05",
            ),
            (
                "ATF22V10C(UES)@PLCC28",
                "05 17 00 00 00 00 9b 00 8d 00 11 02 94 02 94 02 a0 00 00 00 41 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 18 03 00 00 8d 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 07",
            ),
        ] {
            let c = find(name).unwrap();
            let Some(Driver::Image(_, s)) = c.driver() else {
                panic!("{name}: no image driver")
            };
            let b = s.params();
            assert_eq!(&b[..64], &hex(want)[..], "{name}");
            assert!(b[64..].iter().all(|&x| x == 0), "{name}");
        }
    }

    #[test]
    fn mcu_blocks_match_capture() {
        // parameter blocks and read lengths (flash + EEPROM + configuration
        // bytes) of the vendor software for these parts
        for (name, want, len) in [
            (
                "AT89C2051@SOIC20",
                "00 08 00 00 00 00 9e 00 8d 00 11 02 94 02 94 02 00 00 00 00 d0 07 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                2048,
            ),
            (
                "AT89C52@PLCC44(2DIP40)",
                "00 20 00 00 00 00 9e 00 8d 00 11 02 94 02 94 02 00 00 00 00 d0 07 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                8192,
            ),
            (
                "AT89C55WD@PLCC44(2DIP40)",
                "00 50 00 00 00 00 9e 00 8d 00 11 02 94 02 94 02 00 00 00 00 d0 07 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                20480,
            ),
            (
                "AT89S8253@PLCC44(2DIP40)",
                "00 30 00 00 00 00 9e 00 8d 00 11 02 94 02 94 02 00 00 00 00 d0 07 00 00 \
                 08 00 00 00 00 01 40 08 01 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                14401,
            ),
            (
                "ATMEGA164@TQPF44",
                "00 40 00 00 00 00 9b 00 8d 00 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 80 00 00 40 00 01 00 02 10 00 10 00 01 00 2c 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 02 00 00 00 00 00 01 00 00 00 00",
                16912,
            ),
            (
                "CS8955HV@PLCC44",
                "80 00 01 00 00 00 c3 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
                65664,
            ),
            (
                "CS8955HN",
                "80 00 01 00 00 00 c3 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
                65664,
            ),
            (
                "MTV416MV@PLCC44",
                "80 00 02 00 00 00 c3 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
                131200,
            ),
            (
                "MTV415GMV@PLCC44(2DIP40)",
                "80 00 02 00 00 00 c3 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
                131200,
            ),
            (
                "PIC12F508",
                "00 20 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 00 00 00 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                8192,
            ),
            (
                "PIC12F683",
                "00 44 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 00 00 00 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17408,
            ),
            (
                "PIC16F1938@SOIC28",
                "00 c2 03 00 00 00 c2 00 b0 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 80 00 02 00 00 00 00 10 00 01 00 1c 01 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 02 00 00 00 00",
                246272,
            ),
            (
                "PIC16F506@SOIC14",
                "00 10 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 08 00 00 00 00 00 00 10 00 01 00 0e 03 00 08 00 00 00 00 00 00 \
                 fe 0f 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                4096,
            ),
            (
                "PIC16F54@SOIC18",
                "00 08 00 00 00 00 c2 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 04 00 00 00 00 00 00 10 00 01 00 12 01 00 04 00 00 00 00 00 00 \
                 fe 07 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                2048,
            ),
            (
                "PIC12F629@SOIC8",
                "00 43 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 08 00 01 00 00 00 00 10 00 01 00 08 01 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17152,
            ),
            (
                "PIC12F629@SOIC8(ISP)",
                "00 43 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 08 00 01 00 00 00 00 10 00 01 00 08 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17152,
            ),
            (
                "PIC16F648A@SOIC18",
                "00 44 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 20 00 02 00 00 00 00 10 00 01 00 12 01 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17408,
            ),
            (
                "PIC16F648A@SOIC18(ISP)",
                "00 44 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 20 00 02 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17408,
            ),
            (
                "PIC16F723A",
                "12 40 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 00 00 00 00 00 00 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                16402,
            ),
            (
                "PIC16F72@SOIC28",
                "10 40 00 00 00 00 a0 00 83 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 10 00 00 00 00 00 00 10 00 01 00 1c 01 00 40 00 00 00 00 00 00 \
                 0e 40 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                16400,
            ),
            (
                "PIC16F872@SOIC28",
                "80 42 00 00 00 00 c2 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 10 80 00 00 00 00 00 10 00 01 00 1c 01 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17024,
            ),
            (
                "PIC16F877A@PLCC44",
                "00 44 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 40 00 02 00 00 00 00 10 00 01 00 2c 04 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17408,
            ),
            (
                "PIC16F882@SOIC28",
                "00 43 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 10 00 01 00 00 00 00 10 00 01 00 1c 01 00 40 00 00 00 42 00 00 \
                 0e 40 00 00 00 00 00 00 00 00 00 02 00 00 00 00",
                17152,
            ),
            (
                "PIC16F84A@SOIC18",
                "80 42 00 00 00 00 a0 00 8d 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 08 80 00 00 00 00 00 10 00 01 00 12 01 00 40 00 00 00 42 00 00 \
                 0e 40 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                17024,
            ),
            (
                "PIC18F4520@DIP40",
                "00 01 f0 00 00 00 c2 00 b0 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 20 00 00 80 00 00 00 00 00 00 10 00 01 00 28 03 00 00 20 00 00 00 f0 00 \
                 00 00 30 00 00 01 00 00 00 00 00 0e 00 00 00 00",
                33046,
            ),
            (
                "PIC18F4520@DIP40(ISP)",
                "00 01 f0 00 00 00 c2 00 b0 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 20 00 00 80 00 00 00 00 00 00 10 00 01 00 28 00 00 00 20 00 00 00 f0 00 \
                 00 00 30 00 00 01 00 00 00 00 00 0e 00 00 00 00",
                33046,
            ),
            (
                "PIC18F46K80@DIP40",
                "00 04 f0 00 00 00 c2 00 b0 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 40 00 00 00 01 00 00 00 00 00 10 00 01 00 28 03 00 00 20 00 00 00 f0 00 \
                 00 00 30 00 00 04 00 00 00 00 00 0e 00 00 00 00",
                66582,
            ),
            (
                "PIC12F1822@SOIC8",
                "00 c2 03 00 00 00 c2 00 b0 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 10 00 02 00 00 00 00 10 00 01 00 08 01 00 00 01 00 00 e0 01 00 \
                 0e 00 01 00 00 00 00 00 00 00 00 02 00 00 00 00",
                246272,
            ),
            (
                "S3F9454@DIP16",
                "00 10 00 00 00 00 af 00 a1 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 10 02 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
                4096,
            ),
            (
                "S3F9454@DIP16(ISP)",
                "00 10 00 00 00 00 af 00 a1 00 11 02 94 02 94 02 c8 00 00 00 1e 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 10 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
                4096,
            ),
            (
                "TP2808AHC@PLCC44",
                "00 00 02 00 00 00 b4 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 00 00 10 00 01 00 2c 01 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00 00",
                131072,
            ),
            (
                "W78E365@PLCC44",
                "00 10 01 00 00 00 a0 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 01 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                69633,
            ),
            (
                "W78E365@PLCC44(2DIP40)",
                "00 10 01 00 00 00 a0 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 01 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                69633,
            ),
            (
                "W79E532@PLCC44",
                "00 10 02 00 00 00 a0 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 01 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                135169,
            ),
            (
                "W79E532@PLCC44(2DIP40)",
                "00 10 02 00 00 00 a0 00 12 02 11 02 94 02 94 02 00 00 00 00 00 00 00 00 \
                 08 00 00 00 00 01 00 00 01 00 10 00 01 00 00 00 00 00 00 00 00 00 00 00 \
                 00 00 00 00 00 00 00 00 00 00 00 01 00 00 00 00",
                135169,
            ),
        ] {
            let c = find(name).unwrap();
            let Some(Driver::Image(_, s)) = c.mcu_setup(c.size as u32) else {
                panic!("{name}: no image driver")
            };
            let b = s.params();
            assert_eq!(&b[..64], &hex(want)[..], "{name}");
            assert!(b[64..].iter().all(|&x| x == 0), "{name}");
            assert_eq!(s.size, len, "{name}");
            assert!(image::mcu::is_image(c.algo), "{name}");
        }
        let c = find("AT89C52@PLCC44(2DIP40)").unwrap();
        let Some(Driver::Image(_, s)) = c.driver() else {
            panic!("no image driver")
        };
        assert_eq!(s.id.unwrap().bytes(), [0xFF, 0x52, 0x1E]);
        assert!(image::writable(c.algo));
        assert!(image::writable("ALGO_PIC18F4XXX"));
        assert!(image::writable("ALGO_MTV416"));
        // PIC18: the stream lands at the hex-file addresses
        let c = find("PIC18F4520@DIP40").unwrap();
        let Some(Driver::Image(_, s)) = c.driver() else {
            panic!("no image driver")
        };
        let stream: Vec<u8> = (0..s.size).map(|i| (i % 251) as u8).collect();
        let buf = s.place(stream.clone());
        assert_eq!(buf.len() as u64, c.size);
        assert_eq!(&buf[..0x8000], &stream[..0x8000]);
        assert_eq!(&buf[0x20_0000..0x20_0008], &stream[0x8000..0x8008]);
        assert_eq!(&buf[0x30_0000..0x30_000E], &stream[0x8008..0x8016]);
        assert_eq!(&buf[0xF0_0000..], &stream[0x8016..]);
        assert_eq!(buf[0x8000], 0xFF);
        // and a buffer goes back to the stream for programming
        assert_eq!(s.buffer_size() as u64, c.size);
        assert_eq!(s.unplace(&buf), stream);
        assert_eq!(s.unplace(&buf[..0x100]).len(), s.size as usize);
        let c = find("PIC18F2410@DIP28").unwrap();
        let Some(Driver::Image(_, s)) = c.driver() else {
            panic!("no image driver")
        };
        assert_eq!(s.size, 0x4000 + 8 + 14);
        assert_eq!(s.place(vec![0; s.size as usize]).len(), 0x40_0000);
    }
}
