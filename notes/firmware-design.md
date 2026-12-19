# Relay firmware design

## Standalone implementation

The [development build](../docs/bring-up.md) uses ESP-IDF 6.1 with separate board, Wi-Fi and ESP-MQTT
tasks. Axum runs on its own Tokio current-thread runtime, following `esp32clock`'s Mio and eventfd
setup. The web server caps open connections and limits header, request body and connection time.
The HTML, CSS, script and images are precompressed at build time.
Rust owns typed settings, request handling, privilege checks and state changes. A single mutex serializes
content and settings commits, including synchronous NVS writes. No response or broker publication waits on
the network with that mutex held. The main task owns I²C. It polls a four-entry action queue and supervises
the OTA trial. WLAN, broker and HTTP services are independent of the OLED.

The two 6 MiB application slots share one 1,536 KiB relay NVS partition for versioned atomic snapshots.
System NVS holds the interrupted-reset marker and the NimBLE bonds of up to 64 displays in 128 KiB. Display
associations are a second record, `displays`, in the relay partition with its own schema and digest. The first
schema has no predecessor to migrate.

A full backup carries the settings record, the association record and every blob in the `nimble_bond` namespace,
each with its digest. Restore checks all of them, then stages the bonds as one blob, `bonds`, in the relay partition
and writes the records; the next boot replaces the bond namespace from the staged blob before NimBLE starts, and
then erases it. A replacement restore also stores the backed-up device ID as `identity` in the system `maintenance`
namespace. At boot, before Wi-Fi or BT start, the relay sets that as its base MAC with `esp_base_mac_addr_set`, so
its BLE public address and MQTT client ID are the original's and the bonds match. A factory reset erases it. Admin
and content tokens are stored as salted PBKDF2-HMAC-SHA256 hashes; a record from older firmware keeps its plain
tokens until settings are next saved, so a rollback can still read it.
A compatible image can read the previous record without rewriting it. Unknown schemas remain read-only.
The broker always requests a clean MQTT 3.1.1 session. Incoming RETAIN and the SHA-256 of the original
payload per exact topic distinguish replay from live edits. The board test plan covers recovery and timing.

## Execution model

Follow the [firmware requirements](../AGENTS.md#firmware-requirements) for this design.

Follow the ESP-IDF Rust patterns in the sibling `esp32clock` checkout for initialization, eventfd,
NVS, Tokio, Wi-Fi, Axum and development OTA. Each firmware has its own pin assignments, configuration,
partition layout and reconnect behavior.

1. Initialize ESP-IDF, logging, reset reason, watchdogs, storage and boot selection. Complete any pending reset. Decode a supported configuration or enter restricted recovery. Avoid repeated reboot loops.
2. Initialize shared I²C and critical state. Treat a missing OLED or LED as degraded service. Load welcome/default state before depending on Wi-Fi. Detect RAM and log available internal heap and PSRAM.
3. Start the Tokio current-thread web task alongside Wi-Fi and MQTT. The board task supervises these
   services. Recoverable errors stay in the service that owns them. An unexpected supervised return
   is fatal. Record the cause and restart deliberately.
4. Give one owner control over expander writes and panel I/O. Feed it bounded requests. Never hold shared locks during network I/O, rendering or a physical refresh. Offload heavy synchronous operations when measurements warrant it. Bound allocations and task stacks.
5. Keep interrupt watchdog defaults sensible. Start with about a 60-second task watchdog for genuine lack of progress. Include erase/OTA tests. Do not feed a stalled service from an unrelated timer. Consider a minimal recovery path after repeated boot failures if straightforward.

## Networking and time

Keep up to three prioritized profiles with independent Personal or Enterprise credentials and DHCP or fixed IPv4 address, prefix, gateway and DNS. Support a configurable hostname, default `hg-relay-` plus the last six hex digits of the device ID. Try preferred profiles with bounded association waits. Fall back on failure. Stay on a working backup until disconnect or reboot. Retry indefinitely while preserving button and local state handling.

Aim for automatic IPv6 alongside IPv4, including SLAAC, address selection, DNS, HTTP and MQTT. Test each family and IPv4 fallback. Check [ESP-IDF dual-stack resolver options](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32s3/api-guides/lwip.html) and Rust wrappers before promising IPv6-only deployments. Do not gate every service on obtaining an IPv4 gateway. Recovery AP uses IPv4.

Keep link, addresses, time sync, broker state and management reachability distinct. Start SNTP in the background once the
station has an IP address. An empty time-server setting uses the public pool default from `esp-idf-svc`. An explicit
server replaces that default, including on offline networks with a local server. Managed and DHCP-supplied time remain
future work. Use UTC internally and monotonic time for live timeouts, buttons, reconnects and uptime. Never reboot
solely because time is unavailable. See [trust and bootstrapping](https://github.com/sjm42/hopaganda-proto/blob/master/docs/security.md).

## Setup, controls and status

- A virgin board without profiles starts a protected setup AP indefinitely. Show `Hopaganda-` plus ID suffix, generated password and `10.42.42.1` on the OLED. A development build can seed local network defaults. Without OLED, provide an operator-accessible local provisioning fallback, such as a USB-only setup prompt. Never broadcast an open fallback AP.
- A configured network outage does not start an AP. A deliberate recovery request enables a protected one-shot AP, timing out after 15 idle minutes. In managed mode allow network and time edits only. Corrupt configuration enters restricted recovery without silently overwriting records or bypassing managed restrictions.
- Debounce USER. A short press wakes the OLED. Hold roughly 3 s and release for recovery. At 10 s arm reset instead. Release and press again to confirm, otherwise time out. Do not execute the shorter action while still held.
- Status shows firmware, short ID, address, RSSI, broker state and display count as space permits. The OLED never shows content: the Content tab's frame preview does that. Return to status and sleep the panel after roughly two idle minutes unless configured always on. Button wakes it.
- Suggested LED patterns are off at idle, brief pulse for content, slow blink connecting, double blink for setup, fast blink for reset pending. Identification shows the name and blinks for about 30 s.

## Durable state and OTA

Proposed **budget**, not final offsets. Validate bootloader, alignment, OTA metadata and actual capacity before flashing.

| Use | KiB |
|---|---:|
| System, bootloader, partitions, default NVS, OTA metadata | 256 |
| OTA A | 6,144 |
| OTA B | 6,144 |
| Persistent content and display state | 1,024 |
| Configuration, credentials and future template records | 512 |
| Unassigned reserve | 2,304 |
| Total | 16,384 |

Embed fonts and optional branding in the renderer-enabled application. They roll back with their renderer. Keep system settings and content in separate storage. Distinguish network, configuration, identity, associations and desired content records. Size storage using actual encoded records, spare pages, compaction, previous state and bond metadata. A 64 × 4,096-byte raw content budget alone uses 256 KiB. [NVS guidance](https://docs.espressif.com/projects/esp-idf/en/stable/esp32s3/api-reference/storage/nvs_flash.html) favours small records. Evaluate storage for larger bounded data separately.

Use explicit record schemas, integrity checks and recoverable updates. Migrate into a new record before switching the active version. A failed migration preserves the prior usable state. Preserve rollback-readable settings during trial boots. Avoid replacing unmodified content or configuration. Network maintenance must not remove enrollments. Keep a reset-in-progress marker outside the data being erased until all required domains are cleared. Production factory reset has no compiled credentials. Development defaults may return after reset.

Development OTA initially fetches a compatible image from a local HTTP server on a trusted network. Managed image hosting is a later milestone. Isolate the insecure development path from managed operation. Check target hardware and image integrity before activation. A checksum alone cannot authenticate a publisher. Allow equal and newer semantic versions. Refuse older ordinary OTA requests. Keep automatic rollback independent of version comparison.

Enable [ESP-IDF rollback](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32s3/api-reference/system/ota.html). Confirm the trial boot after storage, runtime progress, network management and recovery functionality pass local checks. Optional peripherals and remote services never gate validation. Test incompatible images, corrupt download, power loss, same-version reinstall, migration failure and a failed trial boot.

## External signs and managed delivery

The standalone relay persists display associations and serves one compressed default frame from RAM. It tracks
individual stored and applied states from BLE visits. The managed pilot reuses that default rendering path and local
pairing. Store the last central directive and temporary admin fallback separately. Give BLE its own local frame
revision, and report a central revision as applied only from a matching BLE report for a frame with that central
origin. When Politburo confirms the current default on a fresh round trip, reselect it and clear the fallback.
[Shared check-in contract](https://github.com/sjm42/hopaganda-proto/blob/master/docs/rendering.md) · [Politburo implementation plan](https://github.com/sjm42/hopaganda-politburo/blob/master/docs/implementation-plan.md)
