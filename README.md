# RT809H for Linux

A simple desktop app (and a CLI) for the **RT809H** universal programmer on
Linux. No Wine, no Windows software, no libusb: install it, plug in the
programmer and click **Detect**, **Read** or **Write**.

> **Unofficial project.** Not made, endorsed or supported by the manufacturer
> of the RT809H. Use at your own risk.

## The app

Start **RT809H Programmer** from your application menu (or run `rt809h-gui`).

- Finds the chip by itself, ramping the voltage safely from 1.8 V to 3.3 V
- Checks the socket contact first and tells you about loose pins or a chip
  that sits too high
- Shows where the chip goes in the ZIF socket and how to wire in-circuit
  parts
- Read, write with verify, erase, blank check, and a hex preview of the data
- Opens and saves raw binary, Intel HEX and S-record files

## Supported chips

| Family | Status |
|--------|--------|
| 25-series SPI NOR flash | tested |
| AVR over ISP (ATmega, ATtiny, AT90USB) | tested (ATmega328P) |
| AT89S51/S52/LS51/LS52 in circuit over their serial programming lines | tested on an emulated part |
| ATtiny4/5/9/10/102/104 over TPI | tested on an emulated part |
| AVR over UPDI (tinyAVR 0/1/2, megaAVR 0, AVR DA/DB/DD/DU/EA/EB) | tested (ATtiny212), other families untested |
| 24xx I²C EEPROMs and F-RAM, DDR3/DDR4 SPD, RTC EEPROMs, SFP module EEPROMs | tested (AT24C04N), others on an emulated chip |
| Laptop ECs: ENE KB9010/9012/9016/9018/9022/9026/9028/9052 (EDI), ITE IT8386/8586/8587/8987 and IT8xxx/IT5xxx (SMBus debug port) | untested, in circuit |
| 93xx Microwire, BR90xx, M35080, parallel NOR/EEPROM, EPROM (read), DS2431/DS2433 1-Wire (read) | experimental¹ |
| SPI NAND (also its OTP pages), 25xx/95xx SPI EEPROMs, OTP areas of 25-series flash | untested |
| Parallel NAND (TSOP48, BGA63, OneNAND), GAL/ATF PLDs | untested¹ |
| MCUs on logic images: PIC10/12/16/18, AT89/W78/W79 8051s, ATmega, S3F9454, TP280x, CS8955, MTV416 (read, erase, program) | untested¹ |
| STM32 F0/F1/F2/F3/F4/F7/G0/G4/L4 and GD32/APM32 F103 over SWD, nRF51/nRF52 over SWD | tested on an emulated target |
| AT45DB DataFlash, M45PE | untested |
| eMMC | not supported |

¹ These need the programmer logic files (`LIB/ALGO_*.DAT`) from the vendor's
Windows software: copy its `LIB` folder to `~/.local/share/rt809h/algos`. An
existing Wine install is found automatically.

Chips without an ID (EEPROMs, SPI NAND, parallel chips, MCUs) are picked
from the chip list. The RT809H has no UPDI or SWD port, so the app generates
both on the socket's SPI contacts. The Connection panel shows the wiring: one 1 kΩ resistor, and
the target runs from its own 3.3 V supply. Check AVR fuse values against the
datasheet before writing them, since wrong ones can lock the part out.

## Install

Get the package from the
[releases page](https://github.com/Neofix-IT/rt809h-linux-app/releases):

```bash
sudo apt install ./rt809h_*_amd64.deb      # Debian / Ubuntu
```

```bash
sudo pacman -U rt809h-*.pkg.tar.zst        # Arch / Manjaro / EndeavourOS
```

Re-plug the RT809H once afterwards. A portable tarball is there too: copy
its `60-rt809h.rules` to `/etc/udev/rules.d/`, then run `./rt809h-gui`.

## Command line

```bash
rt809h detect
rt809h read dump.bin
rt809h write firmware.bin                 # erase + program + verify
rt809h --chip AT24C02 read eeprom.bin     # parts without an ID
rt809h fuses --updi                       # identify an AVR over UPDI
rt809h -c ATmega328P fuses --low 0xFF --high 0xDE
rt809h -c ATtiny10 fuses --set 0=0xFF     # TPI configuration byte
rt809h --region bios write full-image.bin # only the BIOS region (Intel descriptor)
rt809h --offset 0x10000 --length 64k read part.bin
rt809h -c STM32F103x8 read app.bin        # SWD, four wires from the socket
rt809h i2c-scan                           # list the I²C devices that answer
```

`rt809h --help` lists every command and option.

## Development

```bash
cargo build --release && ./target/release/rt809h-gui
scripts/release.sh 0.2.0 --push           # tag a release; CI builds the packages
```

The RT809H is an FT2232H plus a microcontroller. The app drives both directly
over USB; the protocol, worked out from USB traffic, is in
[docs/PROTOCOL.md](docs/PROTOCOL.md).

## License

MIT
