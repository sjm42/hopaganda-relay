# Relay 0.1.0 development build

This is a USB-powered Wio-LR2021 development image. BLE, external signs and radio transmission are outside this build.
Use an isolated test network, fictional content and disposable credentials. Administration is HTTP and the
development updater accepts unsigned HTTP images. Keep the USB console private. Guest text and a complete
backup can both contain secrets.

## Build and Linux checks

Use sibling checkouts. The protocol and CLI revision used for this pass is
`df0f85688d4df0a9ae1d31129a625b828bd0d351502d5e1a5844bc1f0c12afce`.
Use stable Rust for Linux and the `esp` toolchain from espup for the S3. Install ESP-IDF v6.1 with the ESP32-S3
tools, then source its `export.sh` in the terminal. With dependencies available, run from the relay directory.

```sh
cargo +stable build --release --manifest-path ../hopaganda-proto/Cargo.toml -p hopg-cli --locked
export HOPG_CLI="$PWD/../hopaganda-proto/target/release/hopg-cli"
cargo +stable test --locked -- --include-ignored
cargo +stable fmt --check
cargo +stable clippy --locked --all-targets -- -D warnings
cargo +esp check -Zbuild-std=std,panic_abort --target xtensa-esp32s3-espidf --release --locked
cargo +esp clippy -Zbuild-std=std,panic_abort --target xtensa-esp32s3-espidf --release --locked -- -D warnings
./build-relay
idf.py -B target/s3 size
```

The optional integration test runs the real CLI through pipes. It needs no broker. The Rust static library
contains the state machine, REST authorization, configuration, backup and content processing. The C component
uses ESP-IDF HTTPD, ESP-MQTT, OTA, Wi-Fi, NVS and FreeRTOS tasks. The entire admin page and local logo are
linked into flash. The device serves no external assets. The CMake project links the release library from
`target/xtensa-esp32s3-espidf/release`. Run `./build-relay` after Rust edits.

ESP-IDF 6.1 obtains ESP-MQTT 1.1.0 through the component manager. With an existing source checkout,
set `HOP_MQTT_DIR` to an absolute component directory named `mqtt`. This disables registry resolution.
Use a fresh CMake build directory when changing the component source. The offline test build used ESP-IDF
`fff9895c82d744c7237be8847347bdd1b07c6643`, ESP-MQTT
`4d36e707320c7029952b7c21f37cb80d7c84115f`, Xtensa GCC 15.2.0 and Espressif Rust 1.100.0-nightly
(`860c29730`). Local Debian source packages provided Serde 1.0.195 and serde_json 1.0.111 at the locked
versions in a separate build directory. The standard online dependency download path remains untested.

## Operator procedure

1. Confirm the [board and factory backup](../notes/hardware.md). The first flash replaces the bootloader,
   partition table, OTA selection and first application. Use the normal build. Keep USER and BOOT released.
   With the ESP-IDF environment active, choose the actual native USB Serial/JTAG port.

   ```sh
   ls -l /dev/serial/by-id/
   export ESPFLASH_PORT=/dev/serial/by-id/REPLACE_WITH_SELECTED_DEVICE
   espflash board-info --port "$ESPFLASH_PORT"
   ./flash
   ./monitor
   ```

2. Check for `Hopaganda 0.1.0 IDF v6.1`, flash 16777216, PSRAM 8388608 and slot `ota_0`.
   Confirm the actual memory values on the unit. Release the serial port before flashing again.
   With no profiles, use the displayed AP and generated password. If the OLED did not initialize, use
   the private native USB console. Join the AP and open `http://10.42.42.1/`. The AP stays up until provisioned.
3. Save an admin token before enabling an infrastructure connection. Verify Identify and Test screen,
   including the corners, checkerboard offset and active-low LED. Configure a welcome message and a default.
   Test `Hi`, `Å`, a repeated submission, an explicit blank and removal. Check the five-second OLED preview,
   short USER press, idle timeout and a power cycle. A repeated submission must keep its revision and time.
   The OLED clips and substitutes unsupported glyphs. It never advances delivery state.
4. Save three profiles in priority order. Try Personal, an Enterprise test network with its CA and server domain,
   DHCP, a spare fixed IPv4 address, IPv6 SLAAC and a local NTP server without Internet. Settings that affect
   Wi-Fi or time restart the device. Confirm fallback and recovery after Wi-Fi loss without a reset or automatic AP.
   Use the numeric address shown on the OLED. A three-second USER hold followed by release requests the protected
   recovery AP. Configured devices return to station mode after 15 idle minutes. Check the missing-OLED fallback.
5. Exercise the [CLI](../../hopaganda-proto/hopg-cli/README.md) with an isolated TLS broker. Set the same topic
   root, trust and credentials on each side. Check availability, status, telemetry and local acceptance revisions.
   Retain A on one input, save B through REST, power-cycle and confirm that B survives replay. A new live A must
   replace B. Repeat for all three formats and test lost broker, NTP and malformed messages independently.
   Record free internal heap, minimum heap, main task stack margin and reset reasons in diagnostics.
6. On the recovery AP use the admin token to export a backup with a dummy private key. Store it privately.
   Check denial for a content token and a corrupted archive. On a disposable unit, hold USER ten seconds,
   release, then press and release again within eight seconds to confirm reset. Waiting cancels.
   Rejoin the new setup AP, set a temporary admin token and restore on the same board. Verify the original
   settings, keys and input history. Test interruptions during writes and reset. Unknown storage schemas enter
   read-only recovery. Do not initialize over an unknown record.
7. For development OTA, put only the application image in an isolated HTTP server directory. Use Maintenance
   with the admin token to submit its URL. Test the same version, a newer compatible version and an older
   image. Check that the selected slot changes only for compatible equal or newer versions. A missing broker,
   unsynchronized time or unavailable OLED must not cause rollback. Check interrupted downloads too.

   To exercise rollback, first boot and confirm a **normal** image. Build the probe separately and restore the
   normal build immediately. Install the probe only through OTA, never as the initial USB image.

   ```sh
   RELAY_ROLLBACK_PROBE=ON ./build-relay
   cp target/s3/hopaganda-relay.bin target/rollback-probe.bin
   ./build-relay
   ```

   The probe deliberately rejects a pending trial after eight seconds. Verify the previous partition and saved
   content return. The normal image checks storage, local services and task progress before accepting a trial.
   A trial blocks mutations until validation. Neither the checksum nor the image hash authenticates the publisher.

## Build evidence

The 2026-12-16 Linux build used Rust size optimization and fat LTO with ESP-IDF size optimization.
The normal application measured 1,452,064 bytes in a 6,291,456-byte slot. The rollback probe measured
1,451,984 bytes. The bootloader measured 21,232 bytes. The link map reported 125,811 bytes of DIRAM
and 16,384 bytes of dedicated IRAM. These figures do not establish free runtime heap or stack margins.
The image checksum and validation hash passed esptool inspection. This pass did not connect a board or broker.
