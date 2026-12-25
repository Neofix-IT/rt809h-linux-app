# Changelog

## [Unreleased]

### Added
- STM32 over SWD (F0/F1/F3, F2/F4/F7, G0/G4/L4, plus GD32/APM32/CKS32 F103
  clones): identify, read, mass erase, program, remove read protection;
  four wires from the socket (tested on an emulated target only)
- nRF51/nRF52 over SWD: read, erase, program; protected nRF52 parts are
  recovered through their CTRL-AP (tested on an emulated target only)
- I²C memories outside the 24xx numbering: DDR3/DDR4 SPD EEPROMs with
  temperature sensor (DDR4 pages through EE1004 set-page commands), RTC
  EEPROMs at address 0x57 (MCP7941x, ISL12026), PCF85xx/PCA85xx, F-RAM
  companions, Xicor supervisors, SFP/QSFP/XFP module EEPROMs and more
  (tested on an emulated chip)
- Microchip EERAM (47C04/47L04/47C16/47L16): writes end with a STORE
  command so the data survives power-off
- `rt809h i2c-scan` lists the addresses of the I²C devices that answer
- Intel flash descriptor regions: `--region bios|me|gbe|...` limits SPI
  flash operations to one region (a write cuts it out of a full image),
  `rt809h regions` lists them, and the GUI logs them for read or loaded
  images
- SPI flash: `--offset`/`--length` limit read, write, verify, erase and blank
  to a range; a ranged write keeps the rest of the touched erase blocks
- GUI buffer tools: set bytes or text at an address, fill a range, find a
  byte string, start from a blank buffer
- AT89S51/S52/LS51/LS52 in circuit over their serial programming lines:
  read, erase, program (tested on an emulated part)
- ATtiny4/5/9/10/102/104 over TPI on the ISP lines: read, erase, program,
  configuration and lock byte (tested on an emulated part)
- 93x07/47/57/67 and AKM AK93C45/55/65/75 Microwire EEPROMs, ROHM BR90xx
  and ST M35080/M35160/M35128 on their logic images
- OTP areas of 25-series flash: the "(OTP)" entries read and write the main
  array followed by the security registers, the EON OTP sector or the
  Macronix secured OTP area, laid out as the vendor software saves them
  (tested on an emulated flash)
- OTP pages of SPI NAND
- DS2431/DS2433 1-Wire EEPROMs (read and verify)
- Logic-image profiles for AM29BL, AT49F1024, LH28F, MBM29F, MX29L, M2716
  and M27V322: every parallel NOR part of the list is now handled
- Erase and program for microcontrollers on all their logic images (AT89C/S,
  ATmega, W78/W79, S3F9454, TP280x, CS8955, MTV416, PIC12/PIC16/PIC18) and
  GAL/ATF
  PLDs, following the vendor's erase/program/verify sequence; fuses and lock
  bits are sent afterwards where the vendor does (untested on hardware)
- Intel HEX and Motorola S-record files (open and save); reads and loads
  show 16/32-bit byte sums and CRC-32
- AT45DB DataFlash (264/528/1056-byte and binary pages) and M45PE
  page-erase flash (untested on hardware)
- 25-series SPI parts without a record ID: 25AA/25LC/M95 EEPROMs and MB85
  FRAM by name, flash parts by the ID they report
- ITE embedded controllers (IT8386E, IT8586E, IT8587E, IT8987E, generic
  IT8xxx/IT5xxx) in circuit over their SMBus debug port (untested on hardware)
- More ENE embedded controllers over EDI: KB9010, KB9016, KB9018, KB9022,
  KB9026, KB9028, KB9052 (untested on hardware)
- Parallel NAND (TSOP48, BGA63, OneNAND, ...): read, verify, ID check,
  erase and program following the vendor's sequence
  (untested on hardware)
- GAL/ATF PLDs: read and verify, one byte per fuse (untested on hardware)
- Microcontrollers on their logic images: PIC10/12/16/18, AT89/W78/W79
  8051s, S3F9454, TP280x, CS8955 and MTV416: read and verify of flash, data
  EEPROM and configuration bytes; PIC18 data lands at its hex-file
  addresses (untested on hardware)

### Fixed
- Parallel NOR flash is erased before it is programmed, as the vendor
  software does (parallel EEPROMs and W29EE parts are written directly)
- Microchip 24xx1025/24xx515 I²C EEPROMs: the upper block was addressed
  through the wrong device address bit
- FM24V01/02/05/10 FRAMs were listed with 128/256 bytes; more 24xx names
  (09, 22A, 211, 515, AT24MAC402/602, ...) now get their sizes
- Microcontroller ID check compared the bytes in the wrong order
- Part list: the last part of each vendor record group had the capacity,
  ID or algorithm of the next part; NAND parts above 4 GiB were missing
- Parts on a shared logic image now use their own logic level and supply
  rail codes instead of those of the part the image was captured with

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
