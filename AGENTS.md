# Contributor instructions for the Wio-LR2021 relay

Read the current [milestone](https://github.com/sjm42/hopaganda-proto/blob/master/development/milestones.md) before implementation. Follow the [shared workflow](https://github.com/sjm42/hopaganda-proto/blob/master/development/collaboration.md) and [review checklist](https://github.com/sjm42/hopaganda-proto/blob/master/development/review.md). Offline, find the shared guides under the sibling `hopaganda-proto/development/` directory.

## Firmware requirements

- Write the entire Hopaganda firmware application in Rust, including startup, board drivers and hardware adapters.
  Do not write, generate or add C or C++ source, headers, shims or custom native ESP-IDF components.
- Define a Rust `fn main()` for each firmware binary and build it with Cargo. For ESP-IDF builds, use `esp-idf-sys` with
  `binstart` and use `embuild` in `build.rs` to propagate the SDK configuration and linker arguments. Use the standard
  SDK and bootloader through this build flow.
- Prefer the high-level `esp-idf-svc` and HAL APIs. Use Rust SDK bindings when those APIs lack an operation. Keep
  ESP-IDF dependencies in the firmware crates.

## Ownership and checks

Read [hardware](notes/hardware.md), [service design](notes/firmware-design.md), [REST](docs/api.md) and the [shared protocol](https://github.com/sjm42/hopaganda-proto/blob/master/docs/protocol.md). 0.1.0 brought Wi-Fi, diagnostics and persistent local content; 1.0.0 adds rendering and the BLE peripheral for bound displays ([link v1](https://github.com/sjm42/hopaganda-proto/blob/master/docs/link.md)). The OLED shows relay status only, never content. The LoRa radio is experimental and off unless the relay's own configuration turns it on, as sending without an antenna can damage it. No mDNS, Docker, meter functionality or speculative drivers.

Use a Tokio current-thread runtime and Axum for the relay web server. Follow the sibling `esp32clock` project
for Mio's ESP-IDF poll setup, eventfd and embedded gzip assets.

Use the local ESP Rust toolchain for `xtensa-esp32s3-espidf` and an explicitly tested ESP-IDF version. Evaluate the sibling project's actual 6.1 baseline rather than relying on stale notes. Keep dependencies ordinary and record application lockfiles. Build size-optimized with LTO. Use typed errors at interfaces, useful context at boundaries and bounded queues. Never hold a shared lock over network or hardware waits. Recoverable errors stay inside owning services. A supervised return is fatal.

Run `cargo check`, `cargo clippy` and `cargo build --release` for the configured S3 target. Record image and memory size. Test portable logic on Linux where straightforward. The operator normally runs the supplied flash command with `ESPFLASH_PORT` and reports observations. No device action without explicit assignment. Check physical patterns, restart persistence, network outage and OTA according to the milestone.

## Working agreements

- One writer per repository. Inspect status and preserve unrelated edits. Use adjacent checkouts for local path dependencies. Bring cross-component changes to the protocol owner with a reproducer and compatibility impact.
- English, Rust 2024, snake_case modules, CamelCase types, 120-column formatting and consistent imports. Use `cargo fmt --check` and Clippy when a manifest exists. Avoid panic, expect and unwrap in operational paths. Favor focused local tests and justified dependencies. No CI or container requirement.
- Retain the MIT license for project work and preserve third-party notices. Use SPDX identifiers where appropriate. Keep private branding, infrastructure secrets, real backups and installation data out of Git. Public fixtures are fictional.
- Verify changes and inspect the staged diff before any local commit. No remote pushes, tags or history rewrites without explicit direction. Report the exact checks, commits, dependency revisions and remaining hardware gaps. Update relevant documentation when behaviour changes.
