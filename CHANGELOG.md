# Changelog

## [Unreleased]

### Added
- ITE embedded controllers (IT8386E, IT8586E, IT8587E, IT8987E, generic
  IT8xxx/IT5xxx) in circuit over their SMBus debug port (untested on hardware)
- More ENE embedded controllers over EDI: KB9010, KB9016, KB9018, KB9022,
  KB9026, KB9052 (untested on hardware)
- Parallel NAND (TSOP48, BGA63, OneNAND, ...): read, verify and ID check
  (untested on hardware)
- GAL/ATF PLDs: read and verify, one byte per fuse (untested on hardware)
- Microcontrollers on their logic images: PIC10/12/16/18, AT89/W78/W79
  8051s, S3F9454, TP280x, CS8955 and MTV416: read and verify of flash, data
  EEPROM and configuration bytes; PIC18 data lands at its hex-file
  addresses (untested on hardware)

### Fixed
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
