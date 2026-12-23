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

The two 5 MiB application slots share one 848 KiB relay NVS partition for versioned atomic snapshots. It holds at most
about 420 KiB at once: two records of up to 96 KiB, a second copy of one while it is replaced, and 128 KiB of bonds
staged by a restore. NVS writes each value to fresh pages and leaves outdated ones behind, so live values can be on
any page. Pages name themselves by number and entries by key, never by address. `./flash` relies on that when it moves
the storage of a relay with the earlier layout: `hopg-cli move-storage` copies the pages that hold a valid entry.

The `package` partition holds one display firmware package, mapped into memory while the relay runs, so BLE transfers
read it like any other bytes. Its last sector says which file it is. That sector is erased before a new package is
written and written last, and the whole digest is checked at every start.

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

The current profile loop reacts to failure to join or obtain an IP address and to station disconnect. A healthy
Wi-Fi link with an unreachable Politburo or broker does not by itself advance to the next profile. Infrastructure
profiles are independent of guest Wi-Fi content.

Keep that failover policy for managed operation. Retry HTTPS and MQTT independently. Treat an optional ping to
the current gateway as diagnostic evidence only. A router may suppress Echo Replies, and some profiles have no
IPv4 gateway. If a local Wi-Fi fault is reproducible and reassociation is ineffective, try a bounded Wi-Fi-only
restart from the Wi-Fi task. Leave whole-relay restart to supervision of a stuck or failed service.
[ICMP Echo handling](https://www.rfc-editor.org/rfc/rfc1812.html#section-4.3.3.6)

Aim for automatic IPv6 alongside IPv4, including SLAAC, address selection, DNS, HTTP and MQTT. Test each family and IPv4 fallback. Check [ESP-IDF dual-stack resolver options](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32s3/api-guides/lwip.html) and Rust wrappers before promising IPv6-only deployments. Do not gate every service on obtaining an IPv4 gateway. Recovery AP uses IPv4.

Keep link, addresses, time sync, broker state and management reachability distinct. Start SNTP in the background once the
station has an IP address. An empty time-server setting uses the public pool default from `esp-idf-svc`. An explicit
server replaces that default, including on offline networks with a local server. Managed and DHCP-supplied time remain
future work. Use UTC internally and monotonic time for live timeouts, buttons, reconnects and uptime. Never reboot
solely because time is unavailable. See [trust and bootstrapping](https://github.com/sjm42/hopaganda-proto/blob/master/docs/security.md).

### Managed TLS and PSRAM implementation spec

1. Use ESP-IDF's mbedTLS through esp-tls for both managed connections: the existing ESP-MQTT client for MQTTS and
   `esp_http_client` for device HTTPS. `CONFIG_MBEDTLS_SSL_PROTO_TLS1_3=y` is set alongside TLS 1.2. With no version
   preference esp-tls offers both and negotiates TLS 1.3 with a TLS 1.3 server; ESP-MQTT 1.2.0 has no version setting.
   Neither side logs the negotiated version; check it with a handshake capture on the server. Prove an MQTT connect,
   subscribe and publish against the broker first, then a verified HTTPS request. A pure Rust TLS client is later
   research and does not gate the pilot.
2. Start SNTP when the station has a usable address. Record the first successful SDK sync of this boot and
   require a plausible current UTC clock before opening managed MQTTS or HTTPS. Retry a failed SNTP startup
   while connected. Keep local administration, cached policy, BLE and existing plaintext development paths
   available while waiting. Surface a distinct waiting-for-time state and resume the pending operations when
   time arrives. Verify proof of certificate key possession, the hostname and the validity dates during the
   candidate handshake. Capture the first device HTTPS certificate in an mbedTLS verification callback through
   the ESP-IDF bindings, show its full fingerprint and stage it as the pin. Require the exact staged certificate
   on retries and after approval.
   Verify MQTT with its separately provisioned trust. Test the actual broker certificate and chain against
   the selected verifier. The existing standalone firmware download path can keep its own trust configuration.
3. Put mbedTLS allocations in PSRAM with `CONFIG_MBEDTLS_EXTERNAL_MEM_ALLOC` and shrink idle buffers with
   `CONFIG_MBEDTLS_DYNAMIC_BUFFER`, then verify where the buffers land. Budget about 33 KiB per live connection
   for the two record buffers, plus certificate parsing, TCP buffers and task stack. A task that writes flash
   needs its stack in internal RAM; others may use PSRAM (see the trial results below).
4. Expose clock readiness, current and low-water free internal heap and PSRAM, the largest free internal
   block, and stack margin for the measured network tasks. Compare idle and peak load on the same board.
   Test a cold boot with NTP blocked and restored, expired and wrong-host certificates, a changed HTTPS pin,
   TLS 1.3 negotiation and repeated reconnects while a BLE firmware transfer and a bounded HTTPS transfer are
   active. Two concurrent BLE firmware transfers have already crashed the BLE controller under Wi-Fi coexistence,
   so treat a controller assert as a failure. Record
   handshake outcomes, resets, allocation failures and OTA image size. Before the site pilot, verify that Wi-Fi and BLE keep
   making progress and free internal memory recovers between repeated reconnects.

The trial must verify both endpoints on the board before the pilot. Use the intended 20-year self-signed HTTPS
leaf and the broker's actual trust configuration. If verification or memory headroom falls short, report the
failure with the measurements.

### TLS trial results (2026-12-20)

On the Wio-LR2021 (ESP-IDF 6.1.1, mbedTLS 4.1.1) against an RMQTT 0.24 broker with a private CA and an HTTPS
endpoint with a 20-year self-signed leaf:

- MQTTS and HTTPS negotiated TLS 1.3 (`TLS1-3-AES-256-GCM-SHA384`, confirmed by a server-side capture); TLS 1.2
  stays enabled. A pinned HTTPS handshake took about 760–840 ms and at most about 4 KiB of internal RAM; a probe
  thread used about 5.3 KiB of stack, handshake included.
- The pin, first-use capture, a changed pin, a wrong-host certificate and an expired certificate behave as specified.
  Expiry needs `CONFIG_MBEDTLS_HAVE_TIME_DATE`: ESP-IDF leaves it off and then ignores validity dates.
- 60 pinned requests during a BLE display firmware transfer all succeeded with MQTT connected and no controller
  assert. Five broker outages of 5–90 s each ended in a reconnect; internal RAM returned to the same level.
- A cold boot without NTP: no MQTTS or HTTPS attempt until the clock is set, then MQTT connects at once.
- Internal RAM, not TLS, was the limit. A fast download (relay OTA, display package) with 32 Wi-Fi receive buffers
  took free internal RAM to 16 bytes (`wifi:m f null`), task creation failed, and once a Tokio mutex allocation
  panicked. Moving Wi-Fi and lwIP buffers to PSRAM (`CONFIG_SPIRAM_TRY_ALLOCATE_WIFI_LWIP`) was worse: it raised
  the block-ack window and left less internal RAM. What worked: at most 16 dynamic receive buffers, the ESP-MQTT task
  stack (28 KiB) and buffers in PSRAM with incoming publications queued to the broker thread, a 12 KiB OTA stack
  (3.1 KiB used over HTTP, 4.4 KiB over HTTPS) and the package fetch on a PSRAM stack. With MQTT connected, an
  HTTP OTA then left at least 11.5 KiB of internal RAM free and an HTTPS OTA 27.7 KiB; idle with MQTT, about 60 KiB.
- A pinned HTTPS relay OTA took 40 s for 3.2 MB, against 50 s over plain HTTP.
- With managed mode the display package fetch from Politburo started at boot together with the MQTT handshake, the
  revision check and a BLE visit: the lowest free internal RAM was 7.7 KiB on one boot, 19 KiB on another. The relay
  now runs them in turn (the broker session, then Politburo requests, then one download at a time): on two boots
  the low point was 26.7 and 26.9 KiB, idle about 50 KiB.

A task whose stack is in PSRAM must never write flash, directly or through the relay lock: ESP-IDF disables the
cache during flash writes. `CONFIG_MBEDTLS_DYNAMIC_BUFFER` was not needed.
[ESP-TLS](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32s3/api-reference/protocols/esp_tls.html) · [ESP-IDF external RAM policy](https://docs.espressif.com/projects/esp-idf/en/stable/esp32s3/api-guides/external-ram.html#provide-external-ram-via-malloc)

## Setup, controls and status

- A virgin board without profiles starts a protected setup AP indefinitely. Show `Hopaganda-` plus ID suffix, generated password and `10.42.42.1` on the OLED. A development build can seed local network defaults. Without OLED, provide an operator-accessible local provisioning fallback, such as a USB-only setup prompt. Never broadcast an open fallback AP.
- A configured network outage does not start an AP. A deliberate recovery request enables a protected one-shot AP,
  timing out after 15 idle minutes. In managed mode this enables emergency connectivity repair and local archive
  restore. Authoring and managed settings remain central. Corrupt configuration enters restricted recovery without
  silently overwriting records or bypassing managed restrictions.
- Debounce USER. A short press wakes the OLED. Hold roughly 3 s and release for recovery. At 10 s arm reset instead. Release and press again to confirm, otherwise time out. Do not execute the shorter action while still held.
- Status shows firmware, short ID, address, RSSI, broker state and display count as space permits. The OLED never shows content: the Content tab's frame preview does that. Return to status and sleep the panel after roughly two idle minutes unless configured always on. Button wakes it.
- Suggested LED patterns are off at idle, brief pulse for content, slow blink connecting, double blink for setup, fast blink for reset pending. Identification shows the name and blinks for about 30 s.

## Durable state and OTA

The layout since 2.0.0; `partitions.csv` has the offsets.

| Use | KiB |
|---|---:|
| System, bootloader, partitions, default NVS, OTA metadata | 176 |
| Configuration, credentials, content and display list | 848 |
| OTA A | 5,120 |
| OTA B | 5,120 |
| Display firmware package | 5,120 |
| Total | 16,384 |

Embed fonts and optional branding in the renderer-enabled application. They roll back with their renderer. Keep system settings and content in separate storage. Distinguish network, configuration, identity, associations and desired content records. Size storage using actual encoded records, spare pages, compaction, previous state and bond metadata. A 64 × 4,096-byte raw content budget alone uses 256 KiB. [NVS guidance](https://docs.espressif.com/projects/esp-idf/en/stable/esp32s3/api-reference/storage/nvs_flash.html) favours small records. Evaluate storage for larger bounded data separately.

Use explicit record schemas, integrity checks and recoverable updates. Migrate into a new record before switching the active version. A failed migration preserves the prior usable state. Preserve rollback-readable settings during trial boots. Avoid replacing unmodified content or configuration. Network maintenance must not remove enrollments. Keep a reset-in-progress marker outside the data being erased until all required domains are cleared. Production factory reset has no compiled credentials. Development defaults may return after reset.

Development OTA initially fetches a compatible image from a local HTTP server on a trusted network. HTTPS works with a
pinned server certificate, as Politburo's device listener will serve it, or with the CA bundle. Managed image hosting is
a later milestone. Isolate the insecure development path from managed operation. Check target hardware and image
integrity before activation. A checksum alone cannot authenticate a publisher. Allow equal and newer semantic versions.
Refuse older ordinary OTA requests. Keep automatic rollback independent of version comparison.

Enable [ESP-IDF rollback](https://docs.espressif.com/projects/esp-idf/en/v6.1/esp32s3/api-reference/system/ota.html). Confirm the trial boot after storage, runtime progress, network management and recovery functionality pass local checks. Optional peripherals and remote services never gate validation. Test incompatible images, corrupt download, power loss, same-version reinstall, migration failure and a failed trial boot.

## External signs and managed delivery

The standalone relay persists display associations and serves one compressed default frame from RAM. It tracks
individual stored and applied states from BLE visits. The managed pilot reuses that rendering path and physical
pairing, with Politburo approving which signs receive content. Persist and serve the most recent usable central
directive through a reboot or outage. Give BLE its own local frame revision, and report a central revision as applied
only from a matching BLE report for a frame with that central origin. Enroll and upload full archives automatically
over HTTPS. Relay backup restore remains a local admin operation. After restoration, reconcile with central state.
[Shared check-in contract](https://github.com/sjm42/hopaganda-proto/blob/master/docs/rendering.md) · [Politburo implementation plan](https://github.com/sjm42/hopaganda-politburo/blob/master/docs/implementation-plan.md)

The managed relay accepts an independent settings revision over MQTT, including its infrastructure Wi-Fi profiles
and admin token hash. Stage a new profile set: keep the last working set and revert if the broker is unreachable
within a bounded time. Report a local emergency repair as a network override. Displays inherit the relay's
WPA-Personal profiles. New pairings go to Politburo over device HTTPS. Approved associations and display names
arrive on `relay/R/displays`. On every MQTT connect
republish all retained status records. Negotiate managed policy on BLE,
enforce centrally owned fields and report the policy and settings fingerprint each sign confirmed. Use that
confirmed policy for fleet status deadlines.

### Remote relays

`src/remotes.rs` lets a managed relay carry others over LoRa. The bridge keeps the retained payloads of each remote relay
as they came and hands them on unchanged, so the remote relay's intake decides on them as if they had come from the
broker. What goes down is a set of records, each named by its kind and digest: a check lists them, the remote relay says
which it holds, and only the others are sent. What comes up is collected in bundles of topics and payloads. The remote
relay compares them with the last bundle the bridge confirmed; urgent changes make it ask for an earlier check. A
content copied from a standalone bridge is just another kind of record. Nothing about a remote relay is stored on the
bridge except the pairing: after a restart the broker, Politburo and the remote relay tell it again.

The radio task's stack is in PSRAM, so it never touches flash. The main task stores what arrives while it waits.

### Managed mode: build order

Phase 2 of the [Politburo plan](https://github.com/sjm42/hopaganda-politburo/blob/master/docs/implementation-plan.md),
against the [enrollment](https://github.com/sjm42/hopaganda-proto/blob/master/docs/enrollment.md) and
[device HTTPS](https://github.com/sjm42/hopaganda-proto/blob/master/docs/device-api.md) contracts. Each step is
usable and tested before the next.

1. **Core state and enrollment** (`src/managed.rs`, host-tested). The managed record in the relay record (mode,
   device URL, pinned fingerprint, credentials), the pending attempt in RAM (code, session secret, candidate pin,
   collected credentials), the steps of an attempt, the admin routes to start, follow, cancel and decommission, and
   the locks on local content, settings and standalone MQTT input.
2. **Device HTTPS client and enrollment driver** (device layer). Requests with the pinned certificate from the TLS
   trial, bearer secrets, the contract's timeouts, error codes, backoff and `Retry-After`; then request, poll,
   collect, a test MQTT connection with the new credentials, confirm and commit.
3. **Managed MQTT.** Client ID and username are the relay ID; availability, `relay/R/status` with the mode,
   subscriptions to `config` and `displays`, republish on every connect, refused credentials as an outage.
4. **Intake.** `relay/R/config` into the managed settings (with staged Wi-Fi and revert), `relay/R/displays` into
   approvals and names, central content into BLE offers with its own local revision.
5. **The rest of the device routes.** Pending display pairings, automatic backup upload, firmware from Politburo
   (relay image and display package by digest), the revision check, revocation and restore.
6. **Displays.** The BLE managed flag, with lanes A and D.

A relay record with the managed field is not readable by firmware from before managed mode: a rollback there starts
restricted rather than unmanaged.
