use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
use rt809h_core::ifd;
use rt809h_core::session::first_difference;
use rt809h_core::vendor_db::{self, Driver};
use rt809h_core::{DetectedChip, Error, Programmer, Result, Voltage};

#[derive(Parser)]
#[command(
    name = "rt809h",
    version,
    about = "RT809H programmer for flash memories, EEPROMs and microcontrollers"
)]
struct Cli {
    /// Chip supply voltage (auto ramps 1.8 -> 2.5 -> 3.3 V and then uses the
    /// chip's rated voltage).
    #[arg(long, short = 'v', value_enum, default_value_t = Volt::Auto, global = true)]
    voltage: Volt,
    /// Skip the socket contact check.
    #[arg(long, global = true)]
    no_contact_check: bool,
    /// SPI clock in MHz for data transfers.
    #[arg(long, default_value_t = 10, global = true)]
    mhz: u32,
    /// Part name (see `rt809h chips`). Required for I2C EEPROMs, which
    /// cannot be identified automatically.
    #[arg(long, short = 'c', global = true)]
    chip: Option<String>,
    /// Memory of a microcontroller to work on.
    #[arg(long, value_enum, default_value_t = Mem::Flash, global = true)]
    memory: Mem,
    /// SPI flash: start address of read, write, verify, erase and blank
    /// (e.g. 0x10000). Writes keep the rest of the touched erase blocks.
    #[arg(long, value_parser = parse_u32, global = true)]
    offset: Option<u32>,
    /// SPI flash: number of bytes from --offset (default: to the end, or
    /// the file size when writing or verifying).
    #[arg(long, value_parser = parse_u32, global = true)]
    length: Option<u32>,
    /// SPI flash: work on one region of the Intel flash descriptor on the
    /// chip (bios, me, gbe, fd, pd, ec, ...). A write takes a region-sized
    /// file or a full image, from which the region is cut.
    #[arg(long, global = true, conflicts_with_all = ["offset", "length"])]
    region: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Mem {
    Flash,
    Eeprom,
}

#[derive(Clone, Copy, ValueEnum, PartialEq)]
enum Volt {
    Auto,
    #[value(name = "1.8")]
    V18,
    #[value(name = "2.5")]
    V25,
    #[value(name = "3.3")]
    V33,
}

impl Volt {
    fn get(self) -> Option<Voltage> {
        match self {
            Volt::Auto => None,
            Volt::V18 => Some(Voltage::V1_8),
            Volt::V25 => Some(Voltage::V2_5),
            Volt::V33 => Some(Voltage::V3_3),
        }
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the connected programmer.
    Info,
    /// Check that every chip pin touches the socket.
    Contact,
    /// Identify the chip in the socket.
    Detect,
    /// Read the whole chip into a file (.hex/.s19 for Intel HEX / S-records).
    Read { file: PathBuf },
    /// Erase, program and verify the chip from a file.
    Write {
        file: PathBuf,
        /// Do not verify after programming.
        #[arg(long)]
        no_verify: bool,
        /// Do not erase before programming (chip must already be blank).
        #[arg(long)]
        no_erase: bool,
    },
    /// Compare the chip with a file.
    Verify { file: PathBuf },
    /// Erase the whole chip.
    Erase,
    /// Check whether the chip is blank (all 0xFF).
    Blank,
    /// Show (or program) the fuse and lock bytes of an AVR. Without --chip
    /// the part is identified by its signature (over ISP, or UPDI with
    /// --updi).
    Fuses {
        /// Talk UPDI instead of ISP when no --chip is given.
        #[arg(long)]
        updi: bool,
        /// UPDI parts: program fuse N (0 = WDTCFG … 8 = BOOTEND/BOOTSIZE),
        /// e.g. --set 1=0x00. May be repeated.
        #[arg(long, value_parser = parse_fuse)]
        set: Vec<(usize, u8)>,
        /// New low fuse byte, e.g. 0xE2.
        #[arg(long, value_parser = parse_byte)]
        low: Option<u8>,
        /// New high fuse byte.
        #[arg(long, value_parser = parse_byte)]
        high: Option<u8>,
        /// New extended fuse byte.
        #[arg(long, value_parser = parse_byte)]
        extended: Option<u8>,
        /// New lock byte.
        #[arg(long, value_parser = parse_byte)]
        lock: Option<u8>,
    },
    /// List the addresses of the I2C devices that answer.
    I2cScan,
    /// List the regions of the Intel flash descriptor in a file, or on the
    /// SPI flash in the socket.
    Regions { file: Option<PathBuf> },
    /// List supported chips (optionally filtered).
    Chips {
        filter: Option<String>,
        /// Also list parts the native driver does not handle yet.
        #[arg(long)]
        all: bool,
        /// Show how many parts of each family are supported.
        #[arg(long)]
        stats: bool,
    },
}

fn parse_byte(s: &str) -> std::result::Result<u8, String> {
    let t = s.trim_start_matches("0x").trim_start_matches("0X");
    u8::from_str_radix(t, 16).map_err(|_| format!("{s} is not a hex byte"))
}

fn parse_fuse(s: &str) -> std::result::Result<(usize, u8), String> {
    let (i, v) = s
        .split_once('=')
        .ok_or_else(|| format!("{s}: expected N=0xVV"))?;
    let i = i
        .trim()
        .parse()
        .map_err(|_| format!("{i} is not a fuse number"))?;
    Ok((i, parse_byte(v)?))
}

fn run_fuses(cli: &Cli) -> Result<()> {
    let Cmd::Fuses {
        updi,
        ref set,
        low,
        high,
        extended,
        lock,
    } = cli.cmd
    else {
        unreachable!()
    };
    let isp_args = [low, high, extended, lock].iter().any(Option::is_some);
    let mut p = Programmer::connect_with_log(Box::new(|m| eprintln!("{m}")))?;
    let part = match target(cli)? {
        Some(Driver::Avr(part, _)) => part,
        Some(_) => {
            return Err(Error::Chip(
                "Fuses exist on AVR microcontrollers only".into(),
            ))
        }
        None if !isp_args && set.is_empty() => {
            if updi {
                println!("{}", p.updi_identify()?);
            } else {
                println!("{}", p.avr_identify()?);
            }
            return Ok(());
        }
        None => {
            return Err(Error::Chip(
                "Name the part with --chip to program fuses".into(),
            ))
        }
    };
    if part.bus == rt809h_core::avr::Bus::Tpi {
        if isp_args {
            return Err(Error::Chip(format!(
                "{} has one configuration byte; use --set 0=0xVV",
                part.name
            )));
        }
        let f = if set.is_empty() {
            p.avr_read_fuses(part)?
        } else {
            p.avr_write_fuses(part, set)?
        };
        let bytes: Vec<String> = f
            .fuses
            .iter()
            .map(|(_, name, v)| format!("{name} 0x{v:02X}"))
            .collect();
        println!("{}: {}, lock {}", part.name, bytes.join(", "), f.lock);
        return Ok(());
    }
    if let rt809h_core::avr::Bus::Updi(_) = part.bus {
        if isp_args {
            return Err(Error::Chip(format!(
                "{} has numbered fuses; use --set N=0xVV",
                part.name
            )));
        }
        if set.is_empty() {
            println!("{}", p.updi_identify()?);
            return Ok(());
        }
        let f = p.with_avr(part, |l| {
            let u = l.updi()?;
            for &(i, v) in set {
                u.write_fuse(part, i, v)?;
            }
            u.fuses()
        })?;
        let f: Vec<String> = f.iter().map(|b| format!("{b:02X}")).collect();
        println!("{}: fuses {}", part.name, f.join(" "));
        return Ok(());
    }
    if !set.is_empty() {
        return Err(Error::Chip(format!(
            "{} has low/high/extended fuses; use --low/--high/--extended",
            part.name
        )));
    }
    if extended.is_some() && part.fuses < 3 {
        return Err(Error::Chip(format!("{} has no extended fuse", part.name)));
    }
    let f = p.with_avr(part, |l| {
        let i = l.isp()?;
        i.write_fuses(low, high, extended, lock)?;
        i.fuses(part.fuses)
    })?;
    println!("{}: {f}", part.name);
    Ok(())
}

fn bar(msg: &str) -> ProgressBar {
    let b = ProgressBar::new(1);
    b.set_style(
        ProgressStyle::with_template(
            "{msg:10} [{bar:40}] {percent:>3}% {bytes}/{total_bytes} {binary_bytes_per_sec}",
        )
        .unwrap()
        .progress_chars("=> "),
    );
    b.set_message(msg.to_string());
    b
}

fn progress(b: &ProgressBar) -> impl FnMut(u64, u64) -> bool + '_ {
    move |done, total| {
        b.set_length(total);
        b.set_position(done);
        true
    }
}

fn target(cli: &Cli) -> Result<Option<Driver>> {
    let Some(name) = &cli.chip else {
        return Ok(None);
    };
    let c = vendor_db::find(name)
        .ok_or_else(|| Error::Chip(format!("Unknown part {name}; see `rt809h chips {name}`")))?;
    let d = c.driver().map(|d| match (d, cli.memory) {
        (Driver::Avr(p, _), Mem::Eeprom) => Driver::Avr(p, rt809h_core::avr::Memory::Eeprom),
        (d, _) => d,
    });
    d.map(Some).ok_or_else(|| {
        Error::Chip(format!(
            "{} ({}) is not supported by the native driver yet",
            c.name,
            c.family.label()
        ))
    })
}

fn prepare(cli: &Cli) -> Result<(Programmer, DetectedChip)> {
    let mut p = Programmer::connect_with_log(Box::new(|m| eprintln!("{m}")))?;
    p.spi_hz = cli.mhz.clamp(1, 30) * 1_000_000;
    if !cli.no_contact_check {
        let v = cli.voltage.get().unwrap_or(Voltage::V1_8);
        if let Some(problem) = p.check_contact_8pin(v)? {
            return Err(Error::Chip(problem));
        }
        eprintln!("Contact check OK");
    }
    let chip = match target(cli)? {
        Some(Driver::Spi(c)) => p.detect_as(&c)?,
        _ => p.detect(cli.voltage.get())?,
    };
    Ok((p, chip))
}

/// Commands for parts without an ID: I2C/SPI EEPROMs, SPI NAND and the
/// families that run on a logic image.
fn run_part(cli: &Cli, d: &Driver) -> Result<()> {
    if cli.offset.is_some() || cli.length.is_some() || cli.region.is_some() {
        return Err(Error::Chip(
            "--offset, --length and --region work on SPI NOR flash only".into(),
        ));
    }
    let mut p = Programmer::connect_with_log(Box::new(|m| eprintln!("{m}")))?;
    p.spi_hz = cli.mhz.clamp(1, 30) * 1_000_000;
    let eight_pin = !matches!(
        d,
        Driver::Image(..)
            | Driver::Avr(..)
            | Driver::Ene(..)
            | Driver::Ite(..)
            | Driver::Stm32(..)
            | Driver::Nrf(..)
            | Driver::At89(..)
    );
    if eight_pin && !cli.no_contact_check {
        let v = match d {
            Driver::SpiNand(n) => n.voltage,
            Driver::SpiOtp(o) => o.chip.voltage,
            _ => Voltage::V3_3,
        };
        if let Some(problem) = p.check_contact_8pin(v)? {
            return Err(Error::Chip(problem));
        }
        eprintln!("Contact check OK");
    }
    let read = |p: &mut Programmer, msg: &str| -> Result<Vec<u8>> {
        let b = bar(msg);
        let r = p.part_read(d, &mut progress(&b))?;
        b.finish();
        Ok(r)
    };
    let mut note = |m: String| eprintln!("{m}");
    match &cli.cmd {
        Cmd::Detect => println!("{}", p.part_check(d)?),
        Cmd::Read { file } => {
            let data = read(&mut p, "Reading")?;
            rt809h_core::filefmt::save(file, &data)?;
            println!(
                "Saved {} bytes to {} ({})",
                data.len(),
                file.display(),
                rt809h_core::filefmt::checksums(&data)
            );
        }
        Cmd::Write {
            file, no_verify, ..
        } => {
            let data = rt809h_core::filefmt::load(file)?;
            let b = bar("Writing");
            p.part_write(d, &data, &mut progress(&b), &mut note)?;
            b.finish();
            if !no_verify {
                let back = read(&mut p, "Verifying")?;
                if let Some(off) = first_difference(&data, &back[..data.len()]) {
                    return Err(Error::Chip(format!("Verify failed at 0x{off:X}")));
                }
            }
            println!("Done");
        }
        Cmd::Verify { file } => {
            let data = rt809h_core::filefmt::load(file)?;
            let back = read(&mut p, "Verifying")?;
            let n = data.len().min(back.len());
            match first_difference(&data[..n], &back[..n]) {
                None => println!("Verify OK"),
                Some(off) => return Err(Error::Chip(format!("Mismatch at 0x{off:X}"))),
            }
        }
        Cmd::Erase => {
            let b = bar("Erasing");
            p.part_erase(d, &mut progress(&b), &mut note)?;
            b.finish();
            println!("Erased");
        }
        Cmd::Blank => match read(&mut p, "Reading")?.iter().position(|&x| x != 0xFF) {
            None => println!("Chip is blank"),
            Some(off) => return Err(Error::Chip(format!("Not blank at 0x{off:X}"))),
        },
        _ => unreachable!(),
    }
    Ok(())
}

fn run(cli: Cli) -> Result<()> {
    if matches!(cli.cmd, Cmd::Fuses { .. }) {
        return run_fuses(&cli);
    }
    if !matches!(cli.cmd, Cmd::Chips { .. } | Cmd::Info | Cmd::Contact) {
        match target(&cli)? {
            Some(Driver::Spi(_)) | None => {}
            Some(d) => return run_part(&cli, &d),
        }
    }
    match &cli.cmd {
        Cmd::Fuses { .. } => unreachable!(),
        Cmd::Chips { filter, all, stats } => {
            if *stats {
                let (mut sup, mut tot) = (0, 0);
                for (f, s, t) in vendor_db::coverage() {
                    println!(
                        "{:<20} {:>6} / {:<6} {:>5.1}%",
                        f.label(),
                        s,
                        t,
                        100.0 * s as f64 / t as f64
                    );
                    sup += s;
                    tot += t;
                }
                println!(
                    "{:<20} {:>6} / {:<6} {:>5.1}%",
                    "Total",
                    sup,
                    tot,
                    100.0 * sup as f64 / tot as f64
                );
                return Ok(());
            }
            let q = filter.as_deref().unwrap_or("");
            for c in vendor_db::search(q)
                .into_iter()
                .filter(|c| *all || c.supported())
            {
                let size = c.driver().map(|d| d.size() as u64).unwrap_or(c.size);
                println!(
                    "{:<20} {:<28} {:<18} {:>9}{}",
                    c.maker,
                    c.name,
                    c.family.label(),
                    if size >= 1024 {
                        format!("{} KiB", size / 1024)
                    } else {
                        format!("{size} B")
                    },
                    if c.supported() {
                        ""
                    } else {
                        "  (not supported yet)"
                    }
                );
            }
        }
        Cmd::I2cScan => {
            let mut p = Programmer::connect()?;
            let found = p.i2c_scan()?;
            if found.is_empty() {
                println!("No I2C device answers");
            }
            for a in found {
                let hint = match a {
                    0x50..=0x57 => "  EEPROM / SPD",
                    0x30..=0x37 => "  SPD write protection",
                    0x18..=0x1F => "  SPD temperature sensor",
                    0x68 | 0x6F => "  RTC",
                    _ => "",
                };
                println!("0x{a:02X} (write address 0x{:02X}){hint}", a << 1);
            }
        }
        Cmd::Info => {
            let mut p = Programmer::connect()?;
            println!("Programmer: {}", p.info.label);
            println!("Logic:      {}", p.info.algorithm);
            let s = p.supply_raw()?;
            println!("Supply ADC: {} {} {}", s[0], s[1], s[2]);
        }
        Cmd::Contact => {
            let mut p = Programmer::connect()?;
            let v = cli.voltage.get().unwrap_or(Voltage::V1_8);
            let r = p.contact_test(v)?;
            println!("Pins with contact: {:?}", r.connected_pins());
            match p.check_contact_8pin(v)? {
                Some(problem) => return Err(Error::Chip(problem)),
                None => println!("8-pin chip: contact OK"),
            }
        }
        Cmd::Detect => {
            let (_, c) = prepare(&cli)?;
            println!("Chip:    {}", c.name());
            println!("JEDEC:   {}", c.id);
            println!(
                "Size:    {} bytes ({} KiB)",
                c.geometry.size,
                c.geometry.size / 1024
            );
            println!("Voltage: {}", c.voltage);
        }
        Cmd::Regions { file } => {
            let head = match file {
                Some(f) => rt809h_core::filefmt::load(f)?,
                None => {
                    let (mut p, c) = prepare(&cli)?;
                    descriptor_head(&mut p, &c)?
                }
            };
            let regions = ifd::parse(&head).ok_or_else(|| {
                Error::Chip("No Intel flash descriptor at the start of the image".into())
            })?;
            for r in regions {
                println!("{r}");
            }
        }
        Cmd::Read { file } => {
            let (mut p, c) = prepare(&cli)?;
            let (at, len) = chip_range(&cli, &mut p, &c, None)?.unwrap_or((0, c.geometry.size));
            let b = bar("Reading");
            let data = p.with_flash(&c, |f| f.read(at, len, &mut progress(&b)))?;
            b.finish();
            rt809h_core::filefmt::save(file, &data)?;
            println!(
                "Saved {} bytes to {} ({})",
                data.len(),
                file.display(),
                rt809h_core::filefmt::checksums(&data)
            );
        }
        Cmd::Write {
            file,
            no_verify,
            no_erase,
        } => {
            let mut data = rt809h_core::filefmt::load(file)?;
            let (mut p, c) = prepare(&cli)?;
            if let Some((at, len)) = chip_range(&cli, &mut p, &c, Some(data.len()))? {
                let len = if cli.region.is_some() {
                    data = region_data(data, at, len, c.geometry.size)?;
                    data.len() as u32
                } else {
                    len
                };
                data.resize(len as usize, 0xFF);
                p.with_flash(&c, |f| {
                    let b = bar("Writing");
                    f.update(at, &data, &mut progress(&b))?;
                    b.finish();
                    if !no_verify {
                        let b = bar("Verifying");
                        let back = f.read(at, len, &mut progress(&b))?;
                        b.finish();
                        if let Some(off) = first_difference(&data, &back) {
                            return Err(Error::Chip(format!(
                                "Verify failed at 0x{:X}",
                                at as usize + off
                            )));
                        }
                    }
                    Ok(())
                })?;
                println!("Done");
                return Ok(());
            }
            if data.len() as u64 > c.geometry.size as u64 {
                return Err(Error::Chip(format!(
                    "File is {} bytes but the chip holds {}",
                    data.len(),
                    c.geometry.size
                )));
            }
            p.with_flash(&c, |f| {
                if !no_erase {
                    let b = bar("Erasing");
                    if data.len() as u32 == c.geometry.size {
                        f.erase_chip(&mut progress(&b))?;
                    } else {
                        f.erase_range(0, data.len() as u32, &mut progress(&b))?;
                    }
                    b.finish();
                }
                let b = bar("Writing");
                f.program(0, &data, &mut progress(&b))?;
                b.finish();
                if !no_verify {
                    let b = bar("Verifying");
                    let back = f.read(0, data.len() as u32, &mut progress(&b))?;
                    b.finish();
                    if let Some(off) = first_difference(&data, &back) {
                        return Err(Error::Chip(format!("Verify failed at 0x{off:X}")));
                    }
                }
                Ok(())
            })?;
            println!("Done");
        }
        Cmd::Verify { file } => {
            let mut data = rt809h_core::filefmt::load(file)?;
            let (mut p, c) = prepare(&cli)?;
            let (at, len) =
                chip_range(&cli, &mut p, &c, Some(data.len()))?.unwrap_or((0, c.geometry.size));
            if cli.region.is_some() {
                data = region_data(data, at, len, c.geometry.size)?;
            }
            let len = len.min(data.len() as u32);
            let b = bar("Verifying");
            let back = p.with_flash(&c, |f| f.read(at, len, &mut progress(&b)))?;
            b.finish();
            match first_difference(&data, &back) {
                None => println!("Verify OK"),
                Some(off) => {
                    return Err(Error::Chip(format!(
                        "Mismatch at 0x{:X}",
                        at as usize + off
                    )))
                }
            }
        }
        Cmd::Erase => {
            let (mut p, c) = prepare(&cli)?;
            if let Some((at, len)) = chip_range(&cli, &mut p, &c, None)? {
                let b = bar("Erasing");
                let ff = vec![0xFF; len as usize];
                p.with_flash(&c, |f| f.update(at, &ff, &mut progress(&b)))?;
                b.finish();
                println!("Erased 0x{at:X}..0x{:X}", at + len);
                return Ok(());
            }
            let b = bar("Erasing");
            p.with_flash(&c, |f| f.erase_chip(&mut progress(&b)))?;
            b.finish();
            println!("Erased");
        }
        Cmd::Blank => {
            let (mut p, c) = prepare(&cli)?;
            let (at, len) = chip_range(&cli, &mut p, &c, None)?.unwrap_or((0, c.geometry.size));
            let b = bar("Reading");
            let data = p.with_flash(&c, |f| f.read(at, len, &mut progress(&b)))?;
            b.finish();
            match data.iter().position(|&x| x != 0xFF) {
                None => println!("Chip is blank"),
                Some(off) => {
                    return Err(Error::Chip(format!(
                        "Not blank at 0x{:X}",
                        at as usize + off
                    )))
                }
            }
        }
    }
    Ok(())
}

/// The first 4 KiB of the flash, where an Intel descriptor sits.
fn descriptor_head(p: &mut Programmer, c: &DetectedChip) -> Result<Vec<u8>> {
    let n = 4096.min(c.geometry.size);
    p.with_flash(c, |f| f.read(0, n, &mut |_, _| true))
}

/// Range of --region (looked up in the descriptor on the chip) or of
/// --offset / --length; None for the whole chip.
fn chip_range(
    cli: &Cli,
    p: &mut Programmer,
    c: &DetectedChip,
    file: Option<usize>,
) -> Result<Option<(u32, u32)>> {
    if let Some(name) = &cli.region {
        let head = descriptor_head(p, c)?;
        let regions = ifd::parse(&head).ok_or_else(|| {
            Error::Chip("No Intel flash descriptor at the start of the chip".into())
        })?;
        let r = ifd::find(&regions, name).ok_or_else(|| {
            let have: Vec<&str> = regions.iter().map(|r| r.name()).collect();
            Error::Chip(format!(
                "The descriptor has no {name} region (it has {})",
                have.join(", ")
            ))
        })?;
        if r.limit >= c.geometry.size {
            return Err(Error::Chip(format!(
                "Region {} ends past the chip (0x{:X})",
                r.name(),
                c.geometry.size
            )));
        }
        eprintln!("Region {r}");
        return Ok(Some((r.base, r.len())));
    }
    if cli.offset.is_some() || cli.length.is_some() {
        return range(cli, c.geometry.size, file).map(Some);
    }
    Ok(None)
}

/// The part of `data` for a region at `at`: a full image is cut, a smaller
/// file is taken as the region's content (from its start).
fn region_data(data: Vec<u8>, at: u32, len: u32, chip: u32) -> Result<Vec<u8>> {
    if data.len() as u64 == chip as u64 {
        return Ok(data[at as usize..(at + len) as usize].to_vec());
    }
    if data.len() as u64 > len as u64 {
        return Err(Error::Chip(format!(
            "File is {} bytes: neither the region (0x{len:X}) nor the whole chip (0x{chip:X})",
            data.len()
        )));
    }
    Ok(data)
}

/// Address range from --offset / --length within a chip of `size` bytes;
/// `file` is the length of the data to write or compare.
fn range(cli: &Cli, size: u32, file: Option<usize>) -> Result<(u32, u32)> {
    let at = cli.offset.unwrap_or(0);
    let left = size.checked_sub(at).filter(|&n| n > 0).ok_or_else(|| {
        Error::Chip(format!(
            "offset 0x{at:X} is past the end of the chip (0x{size:X})"
        ))
    })?;
    let len = cli.length.or(file.map(|n| n as u32)).unwrap_or(left);
    if len == 0 || len > left {
        return Err(Error::Chip(format!(
            "0x{len:X} bytes from 0x{at:X} do not fit the chip (0x{size:X})"
        )));
    }
    Ok((at, len))
}

fn parse_u32(s: &str) -> std::result::Result<u32, String> {
    let s = s.trim();
    let (digits, radix) = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(h) => (h, 16),
        None => (s, 10),
    };
    let (digits, mul) = match digits.strip_suffix(['k', 'K']) {
        Some(d) if radix == 10 => (d, 1024),
        _ => match digits.strip_suffix(['m', 'M']) {
            Some(d) if radix == 10 => (d, 1024 * 1024),
            _ => (digits, 1),
        },
    };
    u32::from_str_radix(digits, radix)
        .ok()
        .and_then(|v| v.checked_mul(mul))
        .ok_or_else(|| format!("not a number: {s}"))
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            if matches!(e, Error::Usb(_) | Error::NotFound) {
                eprintln!("Is the programmer plugged in and the udev rule installed?");
            }
            ExitCode::FAILURE
        }
    }
}
