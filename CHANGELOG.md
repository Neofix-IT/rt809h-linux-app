# Changelog

## [Unreleased]

## [0.3.0] - 2026-12-25

Only AT24C04N was newly confirmed on real hardware. Everything marked
*emulated* was tested against an emulated chip, everything marked *untested*
follows the vendor's sequence or the datasheet but has not met a real part yet.

### Added

**Microcontrollers and PLDs**
- STM32 over SWD (F0/F1/F2/F3/F4/F7/G0/G4/L4 and GD32/APM32/CKS32 F103):
  identify, read, mass erase, program, remove read protection; four wires
  from the socket (emulated)
- nRF51/nRF52 over SWD: read, erase, program; protected nRF52 parts are
  recovered through their CTRL-AP, which erases them (emulated)
- ATtiny4/5/9/10/102/104 over TPI: read, erase, program, configuration and
  lock byte (emulated)
- AT89S51/S52/LS51/LS52 in circuit over their serial programming lines:
  read, erase, program (emulated)
- PIC10/12/16/18, AT89/W78/W79 8051s, ATmega, S3F9454, TP280x, CS8955 and
  MTV416 on their logic images: read, verify, erase, program, configuration
  and lock bits where the vendor writes them (untested)
- GAL/ATF PLDs: read, verify, erase, program, one byte per fuse (untested)

**Embedded controllers, in circuit**
- ITE IT8386E, IT8586E, IT8587E, IT8987E and generic IT8xxx/IT5xxx over the
  SMBus debug port (untested)
- ENE KB9010, KB9016, KB9018, KB9022, KB9026, KB9028 and KB9052 over EDI
  (untested)

**Flash**
- Parallel NAND (TSOP48, BGA63, OneNAND, ...): read, verify, ID check, erase
  and program (untested)
- AT45DB DataFlash and M45PE page-erase flash (untested)
- OTP areas of 25-series flash: the "(OTP)" entries hold the main array
  followed by the security registers, the EON OTP sector or the Macronix
  secured OTP area (emulated); OTP pages of SPI NAND (untested)
- 25-series parts without a record ID: 25AA/25LC/M95 EEPROMs and MB85 FRAM by
  name, flash parts by the ID they report (untested)
- Parallel NOR and EPROM: AM29BL, AT49F1024, LH28F, MBM29F, MX29L, M2716 and
  M27V322 (untested)

**EEPROMs**
- I²C memories outside the 24xx numbering: DDR3/DDR4 SPD, RTC EEPROMs
  (MCP7941x, ISL12026), PCF85xx/PCA85xx, F-RAM companions, Xicor supervisors,
  SFP/QSFP/XFP modules and more (emulated)
- Microchip EERAM (47C04/47L04/47C16/47L16): writes end with a STORE command
  so the data survives power-off (emulated)
- 93x07/47/57/67 and AKM AK93C45/55/65/75 Microwire, ROHM BR90xx, ST
  M35080/M35160/M35128 (untested)
- DS2431/DS2433 1-Wire: read and verify (untested)

**App and command line**
- Intel HEX and Motorola S-record files; reads and loads show 16/32-bit byte
  sums and CRC-32
- Intel flash descriptor regions: `--region bios|me|gbe|...` limits SPI flash
  operations to one region, `rt809h regions` lists them, the GUI logs them
- `--offset` and `--length` limit SPI flash operations to a range; a ranged
  write keeps the rest of the touched erase blocks
- `rt809h i2c-scan` lists the I²C devices that answer
- GUI buffer tools: set bytes or text at an address, fill a range, find a
  byte string, start from a blank buffer

### Changed
- The activity log starts collapsed
- Write and erase are disabled for parts that can only be read

### Fixed
- Parallel NOR flash is erased before it is programmed
- Microchip 24xx1025/24xx515: the upper block was addressed through the wrong
  device address bit
- FM24V01/02/05/10 FRAMs were listed with 128/256 bytes; more 24xx names (09,
  22A, 211, 515, AT24MAC402/602, ...) now get their sizes
- Microcontroller ID check compared the bytes in the wrong order
- Part list: the last part of each record group had the capacity, ID or
  algorithm of the next part; NAND parts above 4 GiB were missing
- Parts on a shared logic image use their own logic level and supply rails
  instead of those of the part the image was captured with
- The window stays responsive while a file is opened or saved

## [0.2.0] - 2026-11-23

### Added
- Full part list: pick any chip by name in the GUI or with `--chip`
- 24xx I²C EEPROMs, 25xx/95xx SPI EEPROMs and SPI NAND drivers
- 93xx Microwire, parallel NOR/EEPROM and EPROM via programmer logic images
- AVR microcontrollers over the ISP header: flash, EEPROM and fuses
- AVR over UPDI (tinyAVR 0/1/2, megaAVR 0, AVR Dx/Ex) and a GUI fuse editor
- ENE KB9012 embedded controllers over EDI (untested on hardware)
- Connection diagrams: socket placement and in-circuit wiring per part

### Fixed
- Long MPSSE transfers no longer stall the USB link

### Changed
- Redesigned GUI: chip sidebar, operation tiles, progress with time left,
  confirmation before erase and write, coloured hex view with go-to-address,
  drag and drop, keyboard shortcuts (Ctrl+O, Ctrl+S, Ctrl+R, F5), light and
  dark theme

## [0.1.0] - 2026-11-21

### Added
- Pure Rust FT2232H driver and RT809H MCU protocol
- Socket contact check with orientation detection
- Chip auto-detection with 1.8 → 2.5 → 3.3 V ramping, SFDP fallback
- Read, write, verify, erase and blank check for 25-series SPI NOR flash
- GUI (`rt809h-gui`) and CLI (`rt809h`)
- Debian and Arch packages, udev rule, release workflow
