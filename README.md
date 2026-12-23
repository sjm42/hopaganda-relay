# Hopaganda Relay

<img src="images/hopaganda-logo.png" alt="Hopaganda logo" width="420">

Wi-Fi and BLE firmware for the Seeed Wio-LR2021 Dev Kit. A relay accepts announcements, keeps them across power cycles, renders them and hands the pictures to sleeping BLE displays. It can operate independently or, later, join a centrally managed installation. Start with the [project introduction](https://github.com/sjm42/hopaganda).

**1.0.0, running on one board with one display.** The Rust and ESP-IDF 6.1 application builds for ESP32-S3.
With the espup `esp` toolchain and sibling `hopaganda-proto` and `hopaganda-render` checkouts, run `cargo build` here for
the complete firmware or `cargo build --release` for the size-optimized image. Cargo sets up ESP-IDF
on first use. See [prerequisites, flashing and tests](docs/bring-up.md). Capacity, range and multi-display tests remain open.
Use a trusted development network. Administration and development OTA use HTTP.

| Stage | What to expect |
|---|---|
| 0.1.0 | Wi-Fi setup, web editor, REST, optional MQTT, durable welcome/default text, OLED diagnostics, OTA |
| 1.0.0 | Five templates with preview, E1002 passkey pairing, rendering and BLE delivery, time hand-over, signal reports, display firmware over BLE |
| 1.2.0 | Standalone display defaults and names, full backup with bonds, and replacement restore. See the [changelog](CHANGELOG.md). |
| 1.3.0 | Managed mode: HTTPS enrollment and automatic relay backups, central content and settings over MQTT, and per-sign delivery status. [Implementation plan](https://github.com/sjm42/hopaganda-politburo/blob/master/docs/implementation-plan.md) |
| 1.4.0 | Wi-Fi address and running build reported to Politburo, which links to this web interface |
| 1.5.0 | Display pairing from Politburo: the despot types the display's code there and the paired display is approved at once |
| 1.7.0 checkout | Time zones by name: every tz database zone in the time zone field, saved as its POSIX rule |
| 1.8.0 | Experimental, off by default: content over a private LoRa link to remote relays |
| 2.0.0 | New flash layout, once over USB; display firmware kept in flash. Remote relays over LoRa are enrolled through their bridge, send backups over it and fetch firmware over a Service Wi-Fi |
| 2.1.0 | LoRa pairing with BOOT and a six-digit code, one approval for a bridge and everything behind it, local override of the Wi-Fi, relays and displays on Overview |
| 2.2.0 | Since when a display runs on battery and when that battery was last full, also over LoRa |

## First demonstration

Provision over the recovery AP, enter a welcome message and submit text through the local editor or MQTT. Check the OLED, power-cycle, and verify that the default survives. A physical display need not be enrolled. The OLED is a diagnostic viewer with no delivery identity.

## Reading order

1. [Hardware and measured evidence](notes/hardware.md)
2. [Firmware design, networking and storage](notes/firmware-design.md)
3. [Local API and web interface](docs/api.md)
4. [Bring-up and acceptance plan](notes/development-roadmap.md)
5. [Shared architecture](https://github.com/sjm42/hopaganda-proto/blob/master/docs/architecture.md) · [Wire format](https://github.com/sjm42/hopaganda-proto/blob/master/docs/protocol.md) · [MQTT](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md)

## Licences

MIT, except [Semtech's patch for the LR2021 radio](src/device/radio_patch.rs): Copyright Semtech Corporation 2022, The
Clear BSD License. Its text in that file must accompany the firmware wherever it is passed on.

[Contributor instructions](AGENTS.md) · [Changelog](CHANGELOG.md) · [MIT license](LICENSE)
