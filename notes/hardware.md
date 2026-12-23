# Wio-LR2021 bring-up reference

Target one USB-powered Seeed Wio-LR2021 Dev Kit without the Media HAT. The [board guide](https://wiki.seeedstudio.com/wio_lr2021_dev_kit_getting_started/) specifies an ESP32-S3R8 with 16 MiB SPI flash and 8 MiB PSRAM. Use `xtensa-esp32s3-espidf` and native USB Serial/JTAG. Verify PSRAM availability in the running build. Flash size alone cannot establish that PSRAM has been initialized.

## Connections

| Function | Connection | Bring-up check |
|---|---|---|
| Native USB | GPIO19/20 | Reserve both. Select `CONFIG_ESP_CONSOLE_USB_SERIAL_JTAG` for console input and output. |
| Shared I²C bus 0 | GPIO47 SDA, GPIO48 SCL | Use 7-bit device addresses. |
| PCA9535 | `0x21`, interrupt GPIO3 | Start with safe output levels before enabling output directions. Preserve unrelated bits on every change. |
| OLED | `0x3D`, 128 × 64 mono | P03 power, P05 reset on expander. Verify polarity, delays and column offset on hardware. |
| User LED | Expander P06 | Active low. Share expander ownership with OLED controls. |
| USER / BOOT | GPIO46 / GPIO0 | Strapping pins. Detect user actions after boot. Keep download mode accessible. USER is active high: 10 kΩ pull-down (R92), switch to 3V3 through 1 kΩ (R110). BOOT is active low with a 10 kΩ pull-up (R59). Seeed schematic V1.0, sheets 7 and 9. |
| LR2021 | SPI2: SCLK GPIO4, MISO GPIO5, MOSI GPIO6, NSS GPIO40; BUSY GPIO7 (low when ready); IRQ GPIO45 from DIO8; expander P13 reset | Link tests only, see below. Set NSS high before the reset. The 32 MHz TCXO runs from the radio at 3.3 V and needs 3 ms, given in 32 MHz periods. |
| Unused rails | P01 camera, P02 audio, P04 Grove | Keep disabled unless explicitly needed. |

The board guide specifies CH1116. [Seeed's Zephyr examples](https://wiki.seeedstudio.com/wio_lr2021_dev_kit_zephyr_getting_started/) exercise an SH1106 driver. A generic factory log name does not identify the silicon. Start with compatible page addressing, a 1,024-byte framebuffer and a small bitmap font. Test edge pixels, a checkerboard, contrast, orientation and power cycling. Isolate any board-specific initialization from text layout.

## Observed with factory firmware

On one unmodified board the operator observed ESP32-S3 rev 0.2, 40 MHz crystal, 16 MB flash, native USB `303a:1001` and a Linux CDC-ACM port. Secure boot and flash encryption were disabled. I²C bus 0 answered at `0x21` and `0x3D`. No devices answered on bus 1. Text, checker and clear tests succeeded. Two full flash reads matched byte for byte and the archived image was verified. Device identifiers, dumps and checksums stay private.

An [ESP-IDF 6.1 development image](../docs/bring-up.md) has been built. All physical observations above predate it.

## Operator checks

Select the correct device using `/dev/serial/by-id/` and set `ESPFLASH_PORT` in the terminal. Close other serial tools before opening the port. [ESP-IDF USB console reference](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32s3/api-guides/usb-serial-jtag-console.html).

With vendor firmware still installed, open a terminal at 115200 8N1 with no flow control and press Enter for `cmd>`. Use `help`, `i2c_scan`, `io_exp_print` and `oled_test -m text`, `checker` or `clear` as documented in the [factory guide](https://wiki.seeedstudio.com/wio_lr2021_dev_kit_factory_firmware_user_guide/). A blank panel before the command is inconclusive.

For another factory backup, work outside all repositories, confirm chip and size with `espflash board-info --port "$ESPFLASH_PORT"`, then use `espflash read-flash --port "$ESPFLASH_PORT" --chip esp32s3 0x0 0x1000000 factory.bin` only on a confirmed 16 MiB unit. Use a fresh filename, repeat the read and compare both 16,777,216-byte images. Save a SHA-256 checksum. Full backups can include private device data. These are operator procedures, never routine build steps.

## LoRa radio

The pins, the oscillator and the amplifier table come from the board definition in
[Seeed's Zephyr workspace](https://github.com/DavidDu-Seeed/wio-lr2021-dev-kit-zephyr). The radio reports firmware 1.24.
At each start it gets [Semtech's patch 03.16](../src/device/radio_patch.rs), which the chip confirms.
Settings follow the EdgeFastLow profile of the Finnish Meshtastic community, which avoids the electricity meters around
869.525 MHz: 869.43125 MHz, 62.5 kHz, SF8, coding rate 4/8, 16 preamble symbols, and our own sync word 0x48. A packet of
32 bytes takes 0.41 s on air, one of 128 bytes 1.2 s and one of 255 bytes 2.2 s.

The radio is held in reset from boot and runs only when the relay's own configuration turns it on, because most relays
have no LoRa antenna and sending without one can damage it. It is then started 10 s after boot. A new image is confirmed after 15 s, so a crash there still rolls back.
A remote relay that has reached its bridge before also has to reach it with the new image, within 30 minutes. If it
cannot, it goes back to the previous image: nobody may be near to help it.
Writing flash (OTA) stalls the radio task, and packets get lost. After an error the task has the board task reset the
chip and sets it up again, which takes a second.

Learned the hard way:

- An answer carries the status of the command before it, so an error shows up one command late.
- Packet settings can only change in standby, not while receiving.
- Never measure the supply voltage while sending: the chip locks up until its next reset.
- Calibrate the receiver away from strong signals. Upstairs, mobile phone masts at 791 to 821 MHz came in at about
  −65 dBm, some 10 dB stronger than downstairs. There calibration failed in 7 of 9 tries at 824 to 852 MHz and often at
  our own frequency, but in none of 12 at 888 to 920 MHz. It is done at 900 MHz now, within the 50 MHz Semtech advises,
  and the radio then started 20 times out of 20.

Link tests on 2026-12-22 and 23, indoors, 32 to 255 bytes, noise about −99 dBm downstairs and −91 dBm upstairs:

| Placement | Power | RSSI | SNR | Answered |
| --- | --- | --- | --- | --- |
| 20 m apart, almost adjacent rooms | 0 dBm | −73 dBm | 16 dB | 45 of 45 |
| Same | 22 dBm | −57 dBm | 16 dB | 24 of 24 |
| One relay moved upstairs | 22 dBm | −46 dBm | 16 dB | 18 of 18 |
| Same | −10 dBm | −74 dBm | 14 dB | 8 of 8 |
| Moved a little, away from a copper plate | 22 dBm | −39 dBm | 16 dB | 100 of 100 |
| Same, 255 bytes, busy Wi-Fi on both | 22 dBm | −38 dBm | 16 dB | 40 of 40 |

SNR stops rising at about 17 dB, so compare strong links by RSSI. At 22 dBm with busy Wi-Fi the supply read 3.29 V before
and after every packet, with no brownout; it cannot be read during one. With four busy
HTTP connections free internal RAM fell to between 0.4 and 9 KiB, as every network packet took 1.5 KiB of it. Packets
are in PSRAM now, and it stays above 21 KiB.

Upstairs that relay's Wi-Fi, at −27 dBm close to the access point, sent about 15 times slower than the other's and
stalled for some 300 ms at a time, also with LoRa idle. Receiving was as fast as ever. The access point was overdriven:
at 20 dBm a request took about 700 ms, at 11, 5 and 2 dBm 22 ms. The relay now sends at 11 dBm from −39 dBm up and
returns to 20 dBm at −50 dBm.

### Finished threads leak internal RAM

In a first overnight run, with new content every 45 s, free internal RAM fell on both relays from 51 kB to 14 to 17 kB
in 2.6 hours. One ran out, panicked and restarted by itself. The other kept running without memory for its Wi-Fi
(`wifi:m f null` on the console), could not be reached and did not recover. A relay this low cannot start an update.

The cause is neither LoRa nor rendering: any `std::thread` that ends leaves 176 bytes, an empty one too. Rust 1.100
releases the thread's handle one round late in the cleanup of thread-local values and expects its pointer to be there
still; ESP-IDF 6.1.1 has dropped it by then. `spawn_task` in `src/device/mod.rs` starts such work as an ESP-IDF task,
which has no handle. Measured before and after: 60 renderings took 180 bytes each, and now none. Release 1.7.1
has the leak too, 175 bytes each.

### Remote relays over LoRa

`src/lora.rs` describes the packets, `src/remotes.rs` what a bridge and a remote relay make of them and
[REST](../docs/api.md) the pairing. One bridge serves up to 8 remote relays.

Managed through the bridge, measured on 2026-12-23 with a test Politburo, relays at 22 dBm and −38 dBm received, checks
every 10 s, and an E1002 on the remote relay:

| What | Time |
| --- | ---: |
| Bridge enrolled until the remote relay was too, without anyone's help | 29 s |
| Display approved until the remote relay had its settings and display list | 16 s |
| Content assigned in Politburo until the relay page said delivered | 7.8 s |
| Settings saved until delivered | 12 s |
| 13 contents of 75 to 750 characters, one after the other | 3.1 to 8.7 s each |
| Removed in Politburo until the remote relay knew | 10 s |
| Paired again with a new key until enrolled again | 35 s |

- No packet was repeated in those 13. Content set while the bridge restarted arrived 18 s after the bridge had gone.
- A pairing window for a display opened, and could be cancelled, from Politburo. It took 17 s as the remote relay was
  restarting. No display was paired in one.
- With 30 % of the packets dropped on purpose at both ends and 0 dBm, a standalone bridge got 6 of 6 contents across, in
  2.7 to 21 s, with 17 packets repeated.
- After a restart of the broker and Politburo both relays were back within 10 s.
- Free internal RAM was 43 kB on the bridge and 44 kB on the remote relay after the contents, at least 24 and 30 kB
  during them. The image is 3,653,728 bytes, 94 kB more than 1.8.0.

Before that, copying a standalone bridge's content only, with the relays on two floors at 22 dBm, from the request to
the bridge until the remote relay had stored the content, for English text:

| Characters | Bytes sent, compressed | Time |
| ---: | ---: | ---: |
| 50 | 71 | 1.9 s |
| 200 | 189 | 3.1 s |
| 500 | 284 | 3.9 s |
| 1000 | 570 | 6.8 s |
| 2000 | 1018 | 11 s |
| 3900, random | 2990 | 30 s |

- Two hours with new content every 45 s, 40 to 1000 characters, and bursts of Wi-Fi traffic: all of 160 arrived, half
  within 2.7 s and the slowest after 7.1 s. No packet was repeated, and free internal RAM stayed at about 50 kB.
- With 30 % of the packets dropped on purpose at both ends, all of 7 contents arrived, in 4 to 21 s.
- A restart of either relay in the middle of a 1500-byte transfer: the content arrived without help, 35 s (bridge) or 52 s
  (remote) after it was set. Four of four.
- A change made on the remote relay itself was replaced at the bridge's next check.
- While a relay downloads firmware, flash writes stall its radio task and packets are repeated. Contents still arrived,
  the slowest after 15 s.

- A bridge serves its remote relays one after the other. With two more paired that did not exist, checked every 10 s,
  200 characters reached the real one in about 7 s instead of 3 s: a failed attempt takes 6 s, and one was usually under
  way. All of 9 arrived. Relays that do not answer are tried less often, up to the usual interval, 5 minutes by default.

Firmware for a remote relay without Wi-Fi, 2026-12-23, with the Service Wi-Fi in range from the start:

- Relay4 without a Wi-Fi profile opened no setup network and stayed in touch over LoRa. A firmware assigned in Politburo
  showed as waiting for a visit after 27 s. With the right network set, it joined within 45 s, fetched its image in 51 s, 35 s
  of that writing flash, restarted, was confirmed 74 s after it had joined, and reported the new build over LoRa.
- A display package of 1.4 MB took 7 to 9 s. Relay4 left the network a minute later.
- Its backup, 3302 bytes, went over LoRa in 17.7 s, 15 minutes after the last change, and Politburo stored it.
- With Semtech's patch the noise level at relay3 was the same as before, -98 to -91 dBm with a mean of -95.6. With the
  patch at both ends, 77 of 80 test packets at -10 dBm were answered: 37 of 40, then 40 of 40, received at about
  -67 dBm with an SNR of 16 dB. Relay4 missed or damaged the other three, perhaps because of a Meshtastic node nearby
  that uses the same settings. The relays stand too close to show a change in sensitivity.

Not solved: how to change the key of a remote relay without Wi-Fi, and content for single displays.
Not tested with more than one real remote relay, nor management over a weak link.

The bridge sends its time with every check. After a power cut, with no reachable time server, the remote relay had its
clock 18 s after the start, within a second of the right time. A display bound to the remote relay showed a message sent
from the bridge.
