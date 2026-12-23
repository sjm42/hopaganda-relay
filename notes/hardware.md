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
Settings follow the EdgeFastLow profile of the Finnish Meshtastic community, which avoids the electricity meters around
869.525 MHz: 869.43125 MHz, 62.5 kHz, SF8, coding rate 4/8, 16 preamble symbols, and our own sync word 0x48. A packet of
32 bytes takes 0.41 s on air, one of 128 bytes 1.2 s and one of 255 bytes 2.2 s.

The radio is held in reset from boot and runs only when the relay's own configuration turns it on, because most relays
have no LoRa antenna and sending without one can damage it. It is then started 10 s after boot. A new image is confirmed after 15 s, so a crash there still rolls back.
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

### Content between two relays

`src/lora.rs` describes the packets; [REST](../docs/api.md) has the pairing. An experiment: one bridge, up to 8
remote relays, the bridge's own content only. Measured on 2026-12-23 with the relays on two floors at 22 dBm, from the request to the
bridge until the remote relay had stored the content, for English text:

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

Not solved: content of its own for each remote relay or for single displays, Politburo's part in it, settings over
LoRa, and how to change the key of a relay that has no Wi-Fi. Not tested with more than one real remote relay.

The bridge sends its time with every check. After a power cut, with no reachable time server, the remote relay had its
clock 18 s after the start, within a second of the right time. A display bound to the remote relay showed a message sent
from the bridge.
