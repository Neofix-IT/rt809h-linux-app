# RT809H protocol notes

Facts about the device interface as observed on the USB bus. Everything here
was derived from traffic captures and experiments with the hardware.

## USB

FT2232H, VID:PID `0403:6010`, manufacturer string `RETOOLS`. Only channel A
(interface 0, EP `0x02` out / `0x81` in) is used. Channel A is configured for
FIFO mode in the FTDI EEPROM; the host temporarily switches it to MPSSE.

Init: `SIO_RESET`, latency timer 2 ms, RTS/CTS flow control, purge.

## MCU command frames

Before every frame the host resynchronises the MCU:

```
SETBITMODE 0xFF, MPSSE
82 00 40          ACBUS6 = 0 (output)
  (~3 ms)
82 FF 00          release ACBUS
SETBITMODE 0xFF, RESET (back to FIFO)
  (~50 ms settle)
```

Frame (10 bytes): `AA cmd p1 p2 chk t0 t1 t2 t3 t4`

- `chk = rotl8(XOR of the other nine bytes, 3)`
- The MCU echoes the frame with `AA` replaced by `55`.
- On a bad check byte it answers with the expected check byte instead of `55`
  and does not execute the command.
- Unused parameter bytes are `CD`.

| cmd | p1 p2 | tail | data | meaning |
|-----|-------|------|------|---------|
| `EA` | `CD CD` | `CD…` | ← 256 | loaded logic image, byte 1.. = name (`BASE` after power-up) |
| `A5` | `AA 55` | `00 CD…` | | return to the `BASE` image, then `82 FF 40` and reset |
| `15` | `CD CD` | `CD…` | → 128, ← 1 | session handshake (random challenge) |
| `F5` | `CD CD` | `CD…` | ← 64 | hardware info / serial |
| `56` | `14 00` | `CD…` | → 40, ← 40 | rail configuration, 20 × u16 LE |
| `58` | `03 00` | `CD…` | ← 6 | supply monitor, 3 × u16 LE (bit 15 flag, 10-bit ADC) |
| `3A` | `00 00` | `00 00 00 00 14` | → 12 zero, ← 48 | socket contact scan |
| `52` | `00 C0` | `01 01 01 01 01` | | hand the socket to the MPSSE SPI engine; mode byte needs bit 7 (`80`/`C0`), otherwise the SPI lines stay disconnected and read `00` |
| `01` | `00 C0` | `01 01 01 01 01` | | power off after `52` (no echo is read), then ACBUS7 pulse `82 00 80` / `82 FF 00` |
| `01` | `00 00` | `00 00 00 00 14` | | power off after a contact scan without `52` |
| `5A` | `55 AA` | `CD CD CD CD n` | → n × 32 KiB | load a logic image (not needed for SPI) |

### Rail configuration (`56`)

| word | value |
|------|-------|
| 0 | `0x0010` |
| 1 | level code: `0xC2` @ 3.3 V, `0xE0` @ 1.8 V (`0xD2` used for 2.5 V) |
| 2 | `0x00EA` |
| 3–14, 16, 17 | `0x0211` |
| 15 | `0x0294` |
| 18 | VCC in 5 mV steps (`0x0294` = 3.3 V, `0x01F4` = 2.5 V, `0x0168` = 1.8 V) |
| 19 | VCCIO in 5 mV steps |

### Contact scan (`3A`)

Needs the rails switched on with `56` first. 48 bytes back, after ~160 ms:

- bytes 8–15: little-endian contact map of the bottom eight socket rows,
  a **0** bit means a chip pin was detected:
  bit *k* (0–7) = ZIF pin 25+*k* (right column, bottom up),
  bit 8+*k* = ZIF pin 17+*k* (left column, top down).
- bytes 16–29: status and pin lists, not decoded. `ff ff 01 1c …` is
  reported for a correctly seated chip.
- bytes 30–39: echo of rail configuration words 15–19.

ZIF numbering: pins 1–24 down the left column, 25–48 up the right column.
An 8-pin chip pushed to the bottom with pin 1 at the top occupies 21–24
(pins 1–4) and 25–28 (pins 5–8). Anything else (a missing pin or a chip one
row higher) makes SPI read `FF`.

## SPI through MPSSE

Session order: `56` (rails) → `3A` (contact) → `52 00 C0`, then
`SETBITMODE 0xFF RESET`, `SETBITMODE 0xFF MPSSE`.
ADBUS0 = SCK, ADBUS1 = MOSI, ADBUS2 = MISO, ADBUS3 = CS#, direction `0x0B`.
SPI mode 0 (`0x11` out on falling edge, `0x20` in on rising edge), 60 MHz base
clock with `0x8A`. Standard 25-series opcodes from there on.

## I2C EEPROMs (24xx)

Runs on the power-up `BASE` logic. Rails as for SPI but level code `0xC0`
(3.3 V). Routing: `52 00 00` tail `01 00 00 00 00`; power off with `01 00 00`
tail `01 00 00 00 00`, then the ACBUS7 pulse. (Captured from host software
under Wine, which is known to clear the connect bits for SPI; the driver
falls back to `80`/`C0` if nothing acknowledges.)

The bus is bit-banged with MPSSE GPIO writes, 100 kHz (`86 3B 00`):
ADBUS0 = SCL, ADBUS1 = SDA out, ADBUS2 = SDA in, direction `0x13` while
driving SDA, `0x11` to release it, `0x10` when idle.

- START: `80 03 13` ×4, `80 01 13` ×8, `80 00 13` ×4
- byte out: `11 00 00 bb`, ACK read: `80 02 11` ×3, `22 00`, `87`
- byte in: `80 02 13` ×2, `24 00 00`, then `80 00 13` (ACK) or
  `80 02 13` (NACK) and `8E 00`
- STOP: `80 02 13`, `80 00 13`, `80 01 13` ×4, `80 03 13` ×8, `80 00 10`

Bit-mode reads keep shifting into the same register, so a 1-bit read
returns the previous bits above bit 0. Writes use the chip's page size and
acknowledge polling.

## AVR ISP header

Runs on the power-up `BASE` logic. Rails: words as for I2C with level code
`0xC2` (3.3 V) and word 14 = `0000`. Routing: `52 00 00` tail `01 01 01 01 01`
(the connect bits stay clear; the SPI socket value `C0` does not reach the
header). Then `SETBITMODE 0xFF RESET`, FTDI reset, latency 6 ms,
`SETBITMODE 0x00 RESET`, `SETBITMODE 0x00 MPSSE`. Afterwards: RESET high,
`SETBITMODE RESET`, re-init the channel and send `52 00 00` tail
`00 00 00 00 01` to switch the header off. While the header is powered the MCU
answers every other frame with `5A`; `01 03 00` tail `CD×5` clears that.

ADBUS0 = SCK, ADBUS1 = MOSI, ADBUS2 = MISO, ADBUS3 = RESET, direction `0x0B`,
12 MHz base clock (`86 div 00`, SCK = 6 MHz / (div + 1)). Programming mode:
`80 00 0B`, `80 08 0B` (RESET pulse with SCK low), `80 02 0B`, wait 20 ms,
then the standard AVR serial programming instructions (`AC 53 00 00`, ...).
Flash reads are batched (4096 words per USB write) and replies must be read
while the batch is being sent, or the FIFO fills up and the write stalls.

## Logic images

Every other family needs a logic image in the programmer. The host uploads
it when the chip is selected:

```
A5 AA 55  tail 00 CD CD CD CD       back to BASE first (if another image is loaded)
5A 55 AA  tail CD CD CD CD n        then n blocks of 32 KiB, each answered by 1 byte
EA                                  → 256 bytes, byte 0 = 1, name from byte 1 ("ALGO_NOR_8_1")
```

The blocks are the image file as distributed with the vendor software
(`LIB/ALGO_*.DAT`), padded with `FF` to a multiple of 32 KiB. No image is
included in this project.

With an image loaded every frame uses the tail `EE 00 00 00 1E` and the
chip operations are executed by the MCU:

| cmd | data | meaning |
|-----|------|---------|
| `56` | → 40, ← 40 | rails (as above, level code e.g. `0x9E` for 93xx, `0xA8` for parallel NOR) |
| `3A` | → 12, ← 48 | contact scan |
| `52` | → 256, ← 1 | chip parameters (see below) |
| `61` | ← 256 | read ID (parallel flash: byte 0/1 = maker/device) |
| `65` | ← size | read the chip (64 KiB transfers) |
| `6A` | ← size | read again (verify pass) |
| `7A` | → size, ← `AA 55` | program the chip |
| `85` | ← 1 (`AA`) | erase the whole chip; the answer comes when the erase finishes or the part's erase timeout (units of 10 ms) runs out |

Parameter block (little endian); bytes not listed are zero in every
capture so far. Apart from the fixed values, every field comes from the part
record (see "Part list"); `image::PROFILES` keeps the two flag words per
image and fallback rails.

| offset | field |
|--------|-------|
| 0 u32 | capacity in bytes (NAND: number of pages; PLD: fuses; MCU: flash) |
| 6, 8, 10, 12, 14 u16 | rail words 1, 2, 3, 15, 18 (level, control, `0x211`, Vpp, Vcc) |
| 16 u32 | erase timeout (units of 10 ms) |
| 20 u32 | program timeout |
| 24 u16 | write buffer, 8 by default (NAND: page size including the spare area) |
| 26 u16 | record 0x118 (NAND: pages per block; MCU: flash size) |
| 28 u16 | record 0x11A, `0x100` by default (0 on PIC images; NAND: bus code) |
| 30 u16 | page / sector size (29GL parts; MCU: data EEPROM bytes) |
| 32 u16 | MCU: configuration bytes after the EEPROM (record 0xA8) |
| 34 u16 | `0x10` |
| 36 u8 | 1 |
| 38 u8 | record 0x124 (pin count code) |
| 39 u8 | record 0x125 (adapter / mode; PLDs drop bit 2, their PLCC mark; `0x80` on some 16-bit NOR) |
| 40..64 | record bytes 0x126..0x13E: PIC address limits and PIC18 region addresses, NAND geometry codes (52, 53), PLD byte 63; byte 42 is sent one above record 0x128 when the record sets it |
| 59 u8 | MCU: record 0xAC (configuration byte count on PIC18) |

From offset 16 on, the block mirrors the part record from 0x10E (block
offset + 0xFE), apart from the buffer, page and configuration words. A record
field covers two bytes or more, so a block size above `0xFFFF` at 0x118
runs into the bus word (PIC18F46K80: bus 1).

Captured blocks:

| offset | 93C46 | SST39SF040 | 28F320 (16-bit) | EN29GL064B (8-bit) | H27U518S2C (NAND) |
|--------|-------|------------|-----------------|--------------------|-------------------|
| 0 | `0x80` | `0x80000` | `0x200000` | `0x800000` | `0x20000` |
| 6 | `0x9E` | `0xA8` | `0xC4` | `0xC4` | `0xC4` |
| 8 | `0x212` | `0x212` | `0x8D` | `0x212` | `0x212` |
| 14 | `0x294` | `0x258` | `0x294` | `0x294` | `0x294` |
| 16 | 0 | 50000 | 65000 | 0 | 0 |
| 20 | 0 | 500 | 1000 | 200 | 0 |
| 24 | 8 | 8 | 8 | 32 | `0x210` (528) |
| 26 | 0 | 0 | 0 | 0 | 32 |
| 28 | `0x100` | `0x100` | `0x100` | `0x100` | 1 |
| 30 | 0 | 0 | 0 | `0x100` | 0 |
| 36 | 1 | 1 | `0x80000001` | 1 | 1 |
| 52 | 0 | 0 | 0 | 0 | `01 10 02` |

Parallel NAND reads stream every page with its spare area (`65`); `61`
answers the ID bytes first (all `FF` with an empty socket). Erase and
program flows of the NAND images are not captured yet.

PLD reads stream one byte per fuse (`01` = intact); the vendor software does
not send `61` for them.

Microcontroller reads (`65`) stream the flash, then the data EEPROM (block
offset 30) and the configuration bytes (offset 32): 16912 bytes on an
ATmega164 (16 KiB + 512 + 16). PIC10/12/16 images stream their whole buffer
as the record sizes it, with configuration and EEPROM at the vendor's buffer
addresses. PIC18 images stream flash, 8 user ID bytes, the configuration
bytes (record 0xAC) and the EEPROM (record 0x132) back to back; the vendor
buffer, and the app, place them at 0x200000, 0x300000 and 0xF00000 (record
0x126, 0x12E, 0x12A), the addresses of a PIC18 hex file. `61` answers the
signature bytes on 8051 and AVR images (as many as the record ID has); PIC
images answer a 14-bit device ID word whose comparison is not known yet,
and the S3F9454, TP280x, CS8955 and MTV416 images get no `61`.

Writing and erasing were observed with a virtual chip in the bridge
(`RT809H_IMGEMU`), which answers `61`, `65`, `6A`, `7A` and `85` in place
of a part. Every microcontroller and PLD image uses the same sequence, each
operation in its own image session (`15 EA 56 52` first):

| button | commands |
|--------|----------|
| Read | `61` `65` `6A` |
| Write | `61` `85` `7A` `6A` (`9A` on some 8051/AVR images) |
| Verify | `61` `6A` |
| Erase | `61` `85` `69` |
| Blank | `61` `69` |

(PLD and the ID-less MCU images leave out `61`.) `7A` takes exactly the read
stream, in 64 KiB USB writes, so a buffer goes back in read order. `69` is a
blank check that streams the whole chip like `65`. The AT89S8253, ATmega,
W78E65 and W79E632 images then send `9A` with the configuration bytes (the
last record-0xA8 bytes of the stream) and get as many bytes back: the bytes
written, `FF` where a byte has no fuse behind it.

eMMC (`ALGO_TSD`): the vendor sends the block, then `61`, which does not
answer with an empty socket; the reply format and where the capacity comes
from are not known without a card.

After an operation the host pulses ACBUS7 (`82 00 80`) and resets the FTDI.

## SWD (ARM Cortex-M)

Not a vendor feature. SWD runs on the socket's SPI routing like UPDI: SCK
(8-pin flash pin 6) drives SWCLK, MOSI (pin 5) drives SWDIO through 1 kΩ and
MISO (pin 2) reads SWDIO directly; CS# stays low so the socket passes MISO.
MPSSE clocks data out on the falling edge and samples on the rising edge,
LSB first. Each transaction is packed into 48 clocks (request 0-7,
turnaround 8, ACK 9-11, read data 12-43 and parity 44, or write data 13-44
and parity 45, then two idle clocks), so hundreds of them go into one USB
transfer; with CTRL/STAT.ORUNDETECT set the target always clocks the data
phase, which keeps that framing after a WAIT or FAULT. A CTRL/STAT read
closes every batch with AP traffic, because a failed (posted) memory access
shows only as STICKYERR.

Flash controllers (registers from the reference manuals): STM32F0/F1/F3 at
0x4002_2000 (16-bit programming), F2/F4/F7 at 0x4002_3C00 (32-bit, PSIZE
x32), G0/G4/L4 at 0x4002_2000 (64-bit, KEYR at +8); nRF51/nRF52 NVMC at
0x4001_E000 with the nRF52 CTRL-AP at access port 1 for erasing protected
parts. Programming runs at 400 kHz so a write takes longer than the flash
needs for the previous one.

## Part list

`crates/rt809h-core/data/vendor_chips.tsv` lists every part the vendor
software offers, with its family, capacity, JEDEC ID (SPI) and the logic
image / algorithm it uses, plus the erase/program timeouts and the
buffer/page fields of the part record (`t_erase`, `t_program`, `buffer`,
`page`). Families by part count: SPI flash, I2C EEPROM, parallel NOR,
Microwire, MCUs, EPROM, eMMC, NAND, parallel EEPROM, PLD.

Rail word 1 (logic level) is set per part by the vendor software, roughly
`3.3 V - (code - 0xC2) * 0.05 V` (`0x9E` ≈ 5.1 V, `0xA8` ≈ 4.6 V, `0xC8` ≈ 3.0 V,
`0xDC` ≈ 2.0 V). The part list carries the record's rail codes (`level`,
`ctrl`, `vpp`, `vcc`). They go out as recorded, except the control word,
which is sent one above the record value; a record without a control word
gets `0x212`, and Vpp/Vcc default to `0x294`. NAND, eMMC, MCU and PLD rows
also list the remaining record fields as `offset=value` pairs (`extra`).
