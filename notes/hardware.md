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
| LR2021 | Expander P13 reset, IRQ GPIO45 | Leave inactive in Wi-Fi firmware. No radio dependency or transmit path. |
| Unused rails | P01 camera, P02 audio, P04 Grove | Keep disabled unless explicitly needed. |

The board guide specifies CH1116. [Seeed's Zephyr examples](https://wiki.seeedstudio.com/wio_lr2021_dev_kit_zephyr_getting_started/) exercise an SH1106 driver. A generic factory log name does not identify the silicon. Start with compatible page addressing, a 1,024-byte framebuffer and a small bitmap font. Test edge pixels, a checkerboard, contrast, orientation and power cycling. Isolate any board-specific initialization from text layout.

## Observed with factory firmware

On one unmodified board the operator observed ESP32-S3 rev 0.2, 40 MHz crystal, 16 MB flash, native USB `303a:1001` and a Linux CDC-ACM port. Secure boot and flash encryption were disabled. I²C bus 0 answered at `0x21` and `0x3D`. No devices answered on bus 1. Text, checker and clear tests succeeded. Two full flash reads matched byte for byte and the archived image was verified. Device identifiers, dumps and checksums stay private.

An [ESP-IDF 6.1 development image](../docs/bring-up.md) has been built. All physical observations above predate it.

## Operator checks

Select the correct device using `/dev/serial/by-id/` and set `ESPFLASH_PORT` in the terminal. Close other serial tools before opening the port. [ESP-IDF USB console reference](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32s3/api-guides/usb-serial-jtag-console.html).

With vendor firmware still installed, open a terminal at 115200 8N1 with no flow control and press Enter for `cmd>`. Use `help`, `i2c_scan`, `io_exp_print` and `oled_test -m text`, `checker` or `clear` as documented in the [factory guide](https://wiki.seeedstudio.com/wio_lr2021_dev_kit_factory_firmware_user_guide/). A blank panel before the command is inconclusive.

For another factory backup, work outside all repositories, confirm chip and size with `espflash board-info --port "$ESPFLASH_PORT"`, then use `espflash read-flash --port "$ESPFLASH_PORT" --chip esp32s3 0x0 0x1000000 factory.bin` only on a confirmed 16 MiB unit. Use a fresh filename, repeat the read and compare both 16,777,216-byte images. Save a SHA-256 checksum. Full backups can include private device data. These are operator procedures, never routine build steps.
