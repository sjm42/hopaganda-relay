# Relay bring-up and development use

These instructions cover the USB-powered Wio-LR2021 relay and its BLE-connected signs. The LoRa radio stays off
unless it is turned on in the settings; do that only with a LoRa antenna attached.
Use an isolated test network, fictional content and disposable credentials. Administration is HTTP and the
development updater accepts unsigned HTTP images. Keep the USB console private. Guest text and a complete
backup can both contain secrets.

## Build and Linux checks

Keep `hopaganda-proto` and `hopaganda-render` beside this checkout. On Linux, use the `esp` toolchain from espup, `ldproxy`,
Git and Python 3 with venv and pip. Use `espflash` for USB flashing, the serial console and OTA packaging.

```sh
cargo build
cargo build --release --locked
```

The relay starts in `src/main.rs`. `esp-idf-sys` builds ESP-IDF v6.1.1 and supplies startup.
`embuild` forwards the SDK configuration and linker arguments to Rust. The component manager
fetches ESP-MQTT 1.2.0. The first build can download the SDK, compiler and Python dependencies.
An existing activated ESP-IDF 6.1 installation can be selected with `ESP_IDF_TOOLS_INSTALL_DIR=fromenv`.

Cargo writes the ELF to `target/xtensa-esp32s3-espidf/<profile>/hopaganda-relay`. Set SDK options
in `sdkconfig.defaults`. Use `./make_ota_image` to package the release ELF as
`target/xtensa-esp32s3-espidf/release/hopaganda-relay.bin` and copy it to `firmware-relay.bin` in the checkout (Git
ignores it).

The web UI sources are `web/index.html`, `web/index.css` and `web/form.js`. The build embeds their
gzip versions along with the compressed logo and favicon.

For Linux tests, use stable Rust and select the host explicitly. Build the CLI from its own directory so
Cargo uses the protocol checkout's configuration. The integration test runs it through pipes without a broker.

```sh
cargo fmt --check
cargo check --locked
cargo clippy --locked -- -D warnings
(cd ../hopaganda-proto && cargo +stable build --release -p hopg-cli --locked)
export HOPG_CLI="$PWD/../hopaganda-proto/target/release/hopg-cli"
host=$(rustc +stable --print host-tuple)
cargo +stable test --locked --target "$host" -- --include-ignored
cargo +stable clippy --locked --target "$host" --all-targets -- -D warnings
```

## Operator procedure

1. Confirm the [board and factory backup](../notes/hardware.md). The first flash replaces the bootloader,
   partition table, OTA selection and first application. Use the normal build. Keep USER and BOOT released.
   Use `espflash` to check the native USB Serial/JTAG port and monitor the console. `./flash` builds the
   normal release and flashes it with the ESP-IDF bootloader and the relay partition table.

   ```sh
   ls -l /dev/serial/by-id/
   export ESPFLASH_PORT=/dev/serial/by-id/REPLACE_WITH_SELECTED_DEVICE
   espflash board-info --port "$ESPFLASH_PORT"
   ./flash
   ./monitor
   ```

   **Relays from before 2.0.0** have another partition table, which an update over the network cannot change. They run
   2.0.0 with it, but cannot hold display firmware for their displays. `./flash` changes the table and moves the
   storage to its new place, so settings, content, displays, bonds and LoRa pairings stay. It first saves the storage
   as it was to `backups/relay-storage-<time>.bin`. That file holds passwords and keys: Git ignores it, and it can be
   deleted once the relay works. Take a normal backup first as well. If the flashing is interrupted, run `./flash` again.

   | Partition | Offset | Size | Before 2.0.0 |
   |---|---|---|---|
   | `nvs`: BLE bonds, reset marker, adopted identity | 0x9000 | 128 KiB | same |
   | `otadata`, `phy_init` | 0x29000, 0x2b000 | 8, 4 KiB | same |
   | `relay`: settings, content, displays, LoRa pairings | 0x2c000 | 848 KiB | 0xc40000, 1536 KiB |
   | `ota_0` | 0x100000 | 5 MiB | 0x40000, 6 MiB |
   | `ota_1` | 0x600000 | 5 MiB | 0x640000, 6 MiB |
   | `package`: one display firmware package | 0xb00000 | 5 MiB | none |

   A relay from before the BLE build also has a smaller `nvs` partition. Clear it with the same flash:

   ```sh
   RELAY_ERASE_NVS=1 ./flash
   ```

   The default NVS also holds the BLE bonds and, on a relay restored as a replacement, the adopted identity. Erasing
   it there makes the board start as its own hardware: it refuses the relay record as another device's and runs
   restricted until the backup is restored again. `./flash` says on the console when it erases it.

2. Check for `Hopaganda <version> build <8 hex digits> IDF v6.1`, flash 16777216, PSRAM 8388608 and slot `ota_0`.
   Check for `Axum HTTP server listening on port 80` on the console.
   Confirm the actual memory values on the unit. Release the serial port before flashing again.
   With no profiles, use the displayed AP and its generated eight-character WPA2 passphrase. If the OLED
   did not initialize, use the private native USB console. Join the AP and open `http://10.42.42.1/`.
   The AP stays up until provisioned.
3. Save an admin token before enabling an infrastructure connection. Unlock, force-reload the page
   in the same tab, and confirm the token still works. Use Lock and verify the page then shows only the overview
   cards, plus Content while content is open or a content token is entered; Displays, Settings, Maintenance, events,
   Identify, Test screen and the welcome text appear only for an administrator. Verify Identify and Test screen,
   including the corners, checkerboard offset and active-low LED. Configure a welcome message and a default.
   Test `Hi`, `Å`, a repeated submission, an explicit blank and removal. Check the LED flash on a new default, a
   short USER press waking the OLED, the idle timeout and a power cycle. A repeated submission must keep its revision
   and time. The OLED shows status only and never advances delivery state.
4. Save three profiles in priority order. Try Personal, an Enterprise test network with its CA and server domain,
   DHCP, a spare fixed IPv4 address, IPv6 SLAAC and a local NTP server without Internet. With Internet access,
   also clear the NTP field and check that Time becomes Set using the default pool. Settings that affect
   Wi-Fi or time restart the device. Confirm fallback and recovery after Wi-Fi loss without a reset or automatic AP.
   Use the numeric address shown on the OLED. A three-second USER hold followed by release requests the protected
   recovery AP. Another three-second hold, as the OLED says, returns a configured device to station mode, and
   so do 15 idle minutes. Both holds, and a short press that only wakes the OLED, passed on 2026-12-20 after the
   USER polarity fix. Check the missing-OLED fallback,
   and a cold start from a plain USB charger: the relay must start and serve its web page with no computer attached
   (passed 2026-12-19 after the console fix; before it, every boot restarted at the first log line).
5. Exercise the [CLI](../../hopaganda-proto/hopg-cli/README.md) with an isolated TLS broker. Set the same topic
   root, trust and credentials on each side. Check availability, status, telemetry and local acceptance revisions.
   Retain A on one input, save B through REST, power-cycle and confirm that B survives replay. A new live A must
   replace B. Repeat for all three formats and test lost broker, NTP and malformed messages independently.
   Record free internal heap, minimum heap, main task stack margin and reset reasons in diagnostics.
6. On trusted station Wi-Fi, unlock with the admin token and use **Maintenance → Download backup**.
   Include a dummy private key and store the backup privately. Check that a content token cannot download
   or restore it, and that a corrupted archive is rejected. Restore using the admin token on the same network
   and confirm the relay restarts with the saved settings, content, keys, input history, displays and pairings:
   its displays check in without enrolling again.

   For a replacement, power the old relay off for good. Join the new relay's setup AP and set a temporary admin
   token. Unlock with it, select the archive in **Maintenance** and check **Restore to replacement hardware**.
   After restart the console logs `Running as relay <original ID>, replacing hardware <own ID>`. Reconnect at the
   address shown on the OLED and unlock with the admin token from the archive. Confirm the original's ID on the
   OLED and the page, MQTT connected under that ID, and each display checking in at its next wake without
   enrolling again. A factory reset of the replacement must bring back its own ID.

   For a stolen relay, revoke the original managed device and commission a new identity with fresh credentials.
   Pair the displays again. Use identity takeover for failed hardware that is still in custody.

   BOOT held for three seconds asks for LoRa pairing; a shorter press asks the relays paired over LoRa to answer now. Held during power-up or reset it
   starts the chip's download mode instead.
   On a disposable unit, hold USER ten seconds, release, then press and release again within eight seconds to
   confirm reset. Waiting cancels. Rejoin the setup AP, set a temporary admin token and restore the original
   archive on that same board. Test interruptions during writes and reset. Unknown storage schemas enter
   read-only recovery. Do not initialize over an unknown record.
7. For development OTA, put only the application image in an isolated HTTP server directory. Use Maintenance
   with the admin token to submit its URL. Test the same version, a newer compatible version and an older
   image. Check that the selected slot changes only for compatible equal or newer versions. A missing broker,
   unsynchronized time or unavailable OLED must not cause rollback. Check interrupted downloads too.

   To exercise rollback, first boot and confirm a **normal** image. The separate `rollback` profile leaves
   the release build intact. Install the probe only through OTA, never as the initial USB image.

   ```sh
   ./make_ota_image rollback
   # Use firmware-relay.bin (now the rollback image) for the OTA trial.
   ```

   The probe deliberately rejects a pending trial after 15 seconds. Verify the previous partition and saved
   content return. The normal image checks storage, local services and task progress before accepting a trial.
   A trial blocks mutations until validation. Neither the checksum nor the image hash authenticates the publisher.

## Build evidence

The TLS 1.3-enabled ESP-IDF v6.1.1 release build produced a 3,190,736-byte image for the 6,291,456-byte OTA
slot (50.72%). The generated SDK configuration enables TLS 1.2 and 1.3. The TLS trial build with the certificate
date checks, the pinned HTTPS OTA and the memory changes was about 3,216,000 bytes (51.1%).

The Rust release build used `esp-idf-sys` 0.39.0, `esp-idf-svc` 0.54.2, `embuild` 0.33.7,
ESP-IDF v6.1.1 (picolibc, with `--cfg espidf_picolibc`), ESP-MQTT 1.2.0, Tokio 1.55.0 and Axum 0.8.9.
libc 0.2.192 drops `flock` for ESP-IDF, which `esp-idf-sys` needs, so the lockfile keeps libc 0.2.191. After
`cargo update`, run `cargo update -p libc --precise 0.2.191` until a later libc or `esp-idf-sys` fixes it.
The recorded release image was 1,693,264 bytes in a 6,291,456-byte OTA slot (26.91%).
The five embedded web assets occupy 47,495 bytes as gzip.
The bootloader was 21,232 bytes. The release ELF contained 83,787 bytes of IRAM vectors and text
and 42,237 bytes of DRAM data and BSS. These are link-time section sizes. Runtime heap and stack
margins need measurement on the board.

The image checksum and validation hash passed esptool inspection. At that checkpoint 12 Linux tests passed, including
the replacement restore and `hopg-cli` integration tests.

## Hardware evidence

On 2026-12-16, an operator flashed a 1,512,576-byte build over native USB on a Wio-LR2021 with ESP32-S3
revision 0.2. The boot log confirmed Relay 0.1.0 on ESP-IDF 6.1, slot `ota_0`, 16 MiB flash and
8 MiB PSRAM. The PSRAM self-test passed. The setup AP started DHCP at `10.42.42.1`, and the HTTP server
started and registered its routes. This run preceded the passphrase change. In subsequent bring-up the
operator confirmed the OLED worked and clock sync succeeded with a manually configured NTP server.
The default time server, full OLED behavior, persistence and rollback still need verification on the board.

Later on 2026-12-16, the operator used `./flash` over native USB on the 16 MiB ESP32-S3 revision 0.2
board. The Axum release image occupied 1,698,592 bytes of the 6,291,456-byte OTA slot (27.00%).
The bootloader checksum matched the image on the board, and the application write to `ota_0` verified.
The operator confirmed the Axum web UI loads and displays the favicon. The station-side backup and restore
and the two-board replacement flow still need hardware verification.

On 2026-12-17/18 the same board ran relay 0.2.0 (uncommitted tree, about 3.0 MB of the 6 MiB slot) from `ota_1`
after an HTTP OTA, then from USB flashes. Station Wi-Fi, NTP and the web interface came up as before. BLE pairing
with an E1002, check-ins, content delivery and removal work, and the console prints one line per visit with both
signal readings. Rendering revision 18 took 937 ms and left 116,132 of 196,608 render stack bytes unused, so about
80 KiB is used. Templates, `[center]` and Preview drew as expected. A phone scanned the Wi-Fi QR code from the panel.

On 2026-12-19 a relay 1.2 development build (about 3.2 MB of the 6 MiB slot) served two E1002 displays. One took a
BLE firmware update while the other checked in and fetched content; neither transfer failed.

On 2026-12-20 the managed TLS trial ran on the same board against a local RMQTT broker and HTTPS endpoint: MQTTS
and HTTPS with TLS 1.3, certificate pins, wrong-host and expired certificates, load during a BLE firmware transfer,
broker outages, a cold boot without NTP and a pinned HTTPS relay OTA. See the
[trial results](../notes/firmware-design.md#tls-trial-results-2026-12-20).
