# Relay bring-up and measurement log

[Shared milestone checklist](https://github.com/sjm42/hopaganda-proto/blob/master/development/milestones.md) owns release scope. Use this sequence on one operator-selected board. Follow the [development build instructions](../docs/bring-up.md).

| Checkpoint | Evidence to collect |
|---|---|
| Protocol baseline | Record sibling commit and reference-vector results on Linux |
| S3 boot | Native USB log, release image bytes, active partition, detected flash/PSRAM, internal memory |
| Board I/O | Compare factory patterns with firmware, press USER, test LED, timeout and missing OLED |
| Local operation | Provision on a phone, save default text, check OLED and reboot without Internet |
| Connectivity | Test profiles, IPv4/IPv6, local time, broker loss, retained replay and reconnect |
| Maintenance | Exercise restricted recovery, backup round trip with dummy private keys, reset confirmation and OTA rollback |

Build with `cargo build --release`. Select a serial port with `ESPFLASH_PORT` for `./flash` and `./monitor`. No credentials in production artifacts. Give the operator the exact command and expected result for each real build. See [hardware observations](hardware.md).

Record each actual experiment with date, board revision, commit, optimization profile, dependency revisions, test conditions, method, result and uncertainty. Record the final application image separately from ELF debug data. Below 4 MiB is comfortable, 4–5 MiB warrants monitoring, 5–5.5 MiB warrants investigation and above 5.5 MiB calls for optimization before the 6 MiB boundary. These are planning thresholds.

See [bring-up evidence](../docs/bring-up.md) for image sizes and the first USB boot. Runtime heap and stack margins still need measurement. Future measurements include Wi-Fi/BLE coexistence, DEFLATE time and ratio, rendering peak memory, crypto costs and radio delivery by payload size. Keep real network information, device IDs and raw logs private.
