# Hopaganda Relay

<img src="images/hopaganda-logo.png" alt="Hopaganda logo" width="420">

Firmware for the Seeed Wio-LR2021 Dev Kit. A relay takes announcements and guest Wi-Fi details, draws the pictures and
hands them to e-paper displays over BLE. It works on its own or managed by
[Politburo](https://github.com/sjm42/hopaganda-politburo). Start with the
[project introduction](https://github.com/sjm42/hopaganda).

## Features

**Content**
- **Web page and REST API** for content, displays, settings and maintenance. MQTT input is optional.
- **Draws the pictures itself** from five templates, with an exact preview and a QR code that joins guests to the Wi-Fi.
- **Works offline.** It keeps serving the last content and settings when the network or Politburo is away.

**Displays**
- **Serves up to 64 displays,** four at a time, over encrypted BLE.
- **Paired by code:** the display shows a six-digit code that you type on the page or in Politburo.
- **Looks after its displays:** gives them content, time, settings, names and firmware, one firmware update at a time.
- **Real delivery status:** what is on each panel, battery and how long it has run on it, signal both ways, firmware.

**Network and care**
- **Easy to set up:** its own access point for the first visit, several Wi-Fi networks in order of priority,
  WPA-Enterprise, fixed addresses, and time zones by name.
- **Full backup and restore,** also onto replacement hardware, without pairing the displays again.
- **Updates over the air,** checked by SHA-256 and rolled back if the new version fails.
- **OLED** for status, pairing codes and update progress. It never shows content.

**Managed by Politburo**
- **Enrolls with one approval,** together with its displays and the remote relays behind it.
- **Takes content, settings, display approvals and firmware** over TLS with a pinned certificate, and sends its backups.
- **Local Wi-Fi override** when Politburo's networks are wrong on site. It is undone if the relay does not reach
  Politburo within 10 minutes.

**LoRa, off by default**
- **A bridge serves up to 8 remote relays** that have no network, with content, settings, display approvals and backups.
- **Paired with BOOT and a six-digit code.** The link is encrypted, and each pairing has its own key.
- **Signal in both directions** on the OLED, the page and in Politburo. A short press of BOOT measures it anew, for a
  range test with nothing but the relay.
- **Remote firmware over a Service Wi-Fi,** such as a phone's hotspot, during a visit.
- Turn LoRa on only with a LoRa antenna attached. Sending without one can damage the radio.

[How it works, in diagrams](https://github.com/sjm42/hopaganda-politburo/blob/master/docs/flows.md)

## Build

The Rust and ESP-IDF 6.1 application builds for ESP32-S3. With the espup `esp` toolchain and sibling `hopaganda-proto`
and `hopaganda-render` checkouts, run `cargo build` here for the complete firmware or `cargo build --release` for the
size-optimized image. Cargo sets up ESP-IDF on first use. See [prerequisites, flashing and tests](docs/bring-up.md).
Tests with many displays remain open. Use a trusted network. Administration and updates by URL use HTTP.

## Releases

| Release | What it brought |
|---|---|
| 0.1.0 | Wi-Fi setup, web editor, REST, optional MQTT, durable welcome/default text, OLED diagnostics, OTA |
| 1.0.0 | Five templates with preview, E1002 passkey pairing, rendering and BLE delivery, time hand-over, signal reports, display firmware over BLE |
| 1.2.0 | Standalone display defaults and names, full backup with bonds, and replacement restore. See the [changelog](CHANGELOG.md). |
| 1.3.0 | Managed mode: HTTPS enrollment and automatic relay backups, central content and settings over MQTT, and per-sign delivery status. [Implementation plan](https://github.com/sjm42/hopaganda-politburo/blob/master/docs/implementation-plan.md) |
| 1.4.0 | Wi-Fi address and running build reported to Politburo, which links to this web interface |
| 1.5.0 | Display pairing from Politburo: the despot types the display's code there and the paired display is approved at once |
| 1.7.0 | Time zones by name: every tz database zone in the time zone field, saved as its POSIX rule |
| 1.8.0 | Experimental, off by default: content over a private LoRa link to remote relays |
| 2.0.0 | New flash layout, once over USB; display firmware kept in flash. Remote relays over LoRa are enrolled through their bridge, send backups over it and fetch firmware over a Service Wi-Fi |
| 2.1.0 | LoRa pairing with BOOT and a six-digit code, one approval for a bridge and everything behind it, local override of the Wi-Fi, relays and displays on Overview |
| 2.2.0 | Since when a display runs on battery and when that battery was last full, also over LoRa |
| 2.3.0 | LoRa signal in both directions on the OLED, the page and in Politburo, measured anew by a short press of BOOT |
| 2.4.0 | Managed display approval follows the current BLE bond. A replacement bond requires fresh Politburo approval |

## First demonstration

Provision over the recovery AP, enter a welcome message and submit text through the local editor or MQTT. Check the
OLED, power-cycle, and verify that the default survives. A physical display need not be enrolled. The OLED is a
diagnostic viewer with no delivery identity.

## Reading order

1. [Hardware and measured evidence](notes/hardware.md)
2. [Firmware design, networking and storage](notes/firmware-design.md)
3. [Local API and web interface](docs/api.md)
4. [Bring-up and acceptance plan](notes/development-roadmap.md)
5. [Shared architecture](https://github.com/sjm42/hopaganda-proto/blob/master/docs/architecture.md) · [Wire
   format](https://github.com/sjm42/hopaganda-proto/blob/master/docs/protocol.md) ·
   [MQTT](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md)

## Licences

MIT, except [Semtech's patch for the LR2021 radio](src/device/radio_patch.rs): Copyright Semtech Corporation 2022, The
Clear BSD License. Its text in that file must accompany the firmware wherever it is passed on.

[Contributor instructions](AGENTS.md) · [Changelog](CHANGELOG.md) · [MIT license](LICENSE)
