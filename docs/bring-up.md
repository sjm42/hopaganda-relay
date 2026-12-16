# Relay 0.1.0 development build

This is a USB-powered Wio-LR2021 development image. BLE, external signs and radio transmission are outside this build.
Use an isolated test network, fictional content and disposable credentials. Administration is HTTP and the
development updater accepts unsigned HTTP images. Keep the USB console private. Guest text and a complete
backup can both contain secrets.

## Build and Linux checks

Keep `hopaganda-proto` beside this checkout. On Linux, use the `esp` toolchain from espup, `ldproxy`,
Git and Python 3 with venv and pip. Use `espflash` for USB flashing, the serial console and OTA packaging.

```sh
cargo build
cargo build --release --locked
```

The relay starts in `src/main.rs`. `esp-idf-sys` builds ESP-IDF v6.1 and supplies startup.
`embuild` forwards the SDK configuration and linker arguments to Rust. The component manager
fetches ESP-MQTT 1.1.0. The first build can download the SDK, compiler and Python dependencies.
An existing activated ESP-IDF 6.1 installation can be selected with `ESP_IDF_TOOLS_INSTALL_DIR=fromenv`.

Cargo writes the ELF to `target/xtensa-esp32s3-espidf/<profile>/hopaganda-relay`. Set SDK options
in `sdkconfig.defaults`. Use `./make_ota_image` to package the release ELF as
`target/xtensa-esp32s3-espidf/release/hopaganda-relay.bin`.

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

   To exercise rollback, first boot and confirm a **normal** image. The separate `rollback` profile leaves
   the release build intact. Install the probe only through OTA, never as the initial USB image.

   ```sh
   ./make_ota_image rollback
   # Use target/xtensa-esp32s3-espidf/rollback/hopaganda-relay.bin for the OTA trial.
   ```

   The probe deliberately rejects a pending trial after eight seconds. Verify the previous partition and saved
   content return. The normal image checks storage, local services and task progress before accepting a trial.
   A trial blocks mutations until validation. Neither the checksum nor the image hash authenticates the publisher.

## Build evidence

The Rust release build used `esp-idf-sys` 0.38.1, `esp-idf-svc` 0.53.0, `embuild` 0.33.7,
ESP-IDF v6.1 and ESP-MQTT 1.1.0. The release image was 1,512,656 bytes in a 6,291,456-byte OTA slot.
The bootloader was 21,232 bytes. The release ELF contained 83,827 bytes of IRAM vectors and text
and 42,189 bytes of DRAM data and BSS. These are link-time section sizes. Runtime heap and stack
margins need measurement on the board.

The image checksum and validation hash passed esptool inspection. All 11 Linux tests passed, including
the `hopg-cli` integration test. Boot, Wi-Fi, display and rollback behavior still require the operator
procedure on a Wio-LR2021.
