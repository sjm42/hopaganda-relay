# Hopaganda Relay

<img src="images/hopaganda-logo.png" alt="Hopaganda logo" width="420">

Wi-Fi firmware for the Seeed Wio-LR2021 Dev Kit. A relay accepts announcements, keeps them across power cycles and eventually renders them for sleeping BLE signs. It can operate independently or join a centrally managed installation.

**0.1.0 development build.** The Rust and ESP-IDF 6.1 application builds for ESP32-S3.
With the espup `esp` toolchain and a sibling `hopaganda-proto` checkout, run `cargo build` here for
the complete firmware or `cargo build --release` for the size-optimized image. Cargo sets up ESP-IDF
on first use. See [prerequisites, flashing and tests](docs/bring-up.md). Hardware acceptance remains open.
Use a trusted development network. Administration and development OTA use HTTP.

| Stage | What to expect |
|---|---|
| 0.1.0 development | Wi-Fi setup, web editor, REST, optional MQTT, durable welcome/default text, OLED diagnostics, OTA |
| 0.2.0 planned | Standalone E1002 pairing, rendering and BLE delivery |
| Later | Politburo enrollment, application protection and private LoRa bridge |

## First demonstration

Provision over the recovery AP, enter a welcome message and submit text through the local editor or MQTT. Check the OLED, power-cycle, and verify that the default survives. A physical display need not be enrolled. The OLED is a diagnostic viewer with no delivery identity.

## Reading order

1. [Hardware and measured evidence](notes/hardware.md)
2. [Firmware design, networking and storage](notes/firmware-design.md)
3. [Local API and web interface](docs/api.md)
4. [Bring-up and acceptance plan](notes/development-roadmap.md)
5. [Shared architecture](https://github.com/sjm42/hopaganda-proto/blob/master/docs/architecture.md) · [Wire format](https://github.com/sjm42/hopaganda-proto/blob/master/docs/protocol.md) · [MQTT](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md)

[Contributor instructions](AGENTS.md) · [Changelog](CHANGELOG.md) · [MIT license](LICENSE)
