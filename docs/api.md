# Local administration and REST

**Standalone relay API.** Axum on Tokio serves the HTML page, stylesheet, script, logo and favicon.
Cargo gzips all five at build time. The firmware stores and sends the gzip bytes directly. Use
`curl --compressed` to read static assets from the command line. An explicit `Accept-Encoding`
that excludes gzip gets HTTP 406. API responses are still JSON without gzip.
Use the numeric relay address on a trusted network. Every API request requires `X-Hopaganda: 1`.
Send an optional `Authorization: Bearer <token>` header. The web UI keeps the token in session storage
for the current tab and relay address across reloads. Use **Lock** to clear it from the tab.
Responses disable caching and the server does not enable cross-origin requests. HTTP does not protect
credentials on an untrusted network.

## Access and limits

- Status is public. Its `admin` and `editor` flags say what the presented token grants, and `token_valid` whether it
  matched either token, so the page can show real access and drop a rejected token. The setup or physical recovery AP allows initial administration when no admin token exists.
  Once set, that token is required for administration even on the AP. Without it, station-side administration
  is unavailable. Admin and content tokens must differ, each with 16–128 visible ASCII characters.
- Content reads, size queries and edits accept either token. If neither exists they are open.
  Turning off `content_enabled` restricts these routes to administrators. MQTT is configured separately.
- Settings, events, display listing and enrollment, diagnostics, identification and self-test require administrative
  access.
  Events include uptime and fixed descriptions. Diagnostics exclude content, event payloads and secrets.
- OTA requires the configured admin token. It accepts `{"url":"http://192.0.2.1/relay.bin"}` for development, or an
  `https://` URL. Over HTTPS the server certificate must match `"pin":"<SHA-256 of the certificate DER, 64 hex>"`
  when given, or chain to the firmware's CA bundle without a pin; hostname and validity dates are checked, so an
  HTTPS update waits for NTP. A pin with an `http://` URL is refused. Status reports the OTA state as 0 idle,
  1 downloading or −1 failed. Success reboots the device.
- `POST /tls-probe` is a development check for the managed TLS trial and requires the admin token. It accepts
  `{"url":"https://192.0.2.10:8443/","pin":"<SHA-256 of the certificate DER, 64 hex>","count":10}`, where `pin` is
  optional and `count` is 1 to 100, default 1. It makes that many HTTPS GET requests, two seconds apart, through
  esp-tls and mbedTLS with the server certificate checked in a verification callback: pinned when `pin` is given,
  captured on first use otherwise. Hostname and validity dates are still checked, so the clock must be set. Each
  request logs the negotiated TLS version and cipher suite, the certificate fingerprint, the handshake time and
  memory. Status shows the latest result under `tls_probe`. One probe runs at a time.
- **The LoRa radio is off by default.** `PUT /radio` with `{"enabled":true}` turns it on and requires administrative
  access; a change restarts the relay, and `GET` shows the setting. Turn it on only with a LoRa antenna attached:
  sending without one can damage the radio. While it is off the radio is held in reset, no radio code runs, status shows
  `"radio":{"state":"off"}`, and `POST /radio-test` and `PUT /radio-links/…` answer 409. The setting is about this very
  device, so it is not part of the settings or of a backup, and a factory reset turns it off.
- `POST /radio-test` is a development check of the LoRa link between two relays and requires the admin token.
  `{"respond":true,"power_dbm":22}` makes a relay answer the other one's test packets until it restarts or gets
  `{"respond":false}`. `{"sizes":[32,128,255],"count":10,"power_dbm":22}` on the other relay sends `count` packets (1 to
  100, default 10) of each size (up to 8 sizes, 15 to 255 bytes) and waits for an answer to each. Power is −10 to
  22 dBm, default 22. `{"restart":true}` resets the radio and sets it up again. Test packets are neither encrypted nor
  authenticated and carry no content. Status shows the radio, the noise level, the time on air since the start, the
  radio's supply voltage before and after sending, and the latest results under `radio`.
- **Pairing two relays over LoRa** takes a code, on the page under Overview or here, with the admin token.
  `POST /radio-pairing` with `{"role":"bridge"}` makes this relay call for 5 minutes; its radio must be on. The other relay
  listens after BOOT was held for 3 seconds and pressed again within 15, or after `{"role":"remote"}` on it. Either says
  that a LoRa antenna is attached, and starts the radio for the time being. Once it hears a call it shows a six-digit
  code. `PUT /radio-pairing` with `{"relay":"<device ID>","code":"012345"}` on the bridge pairs them, and the remote
  relay's radio stays on from then on. A wrong code brings a new one, three in all.
  `GET /radio-pairing` has the `state` (`calling`, `listening`, `code`, `checking`, `paired`, `ended`), the relays `found`
  or the `code`, and the last `trouble`; `DELETE` stops. BOOT and `"role":"remote"` answer to a relay that is neither
  paired over LoRa nor managed, else 409. The code is the password of a key exchange (SPAKE2): the key itself is new,
  random and never sent, and a recording does not reveal the code. `src/pairing.rs` has the packets.
- `PUT /radio-links/<device ID>` pairs this relay with that one over LoRa with a key of your own, or changes their pairing.
  It is for development and requires the admin token: `{"role":"bridge","key":"<64 hex digits>"}` on the relay that has the network, and
  `"role":"remote"` with the same key and the bridge's device ID on the other. **A bridge has up to 8 remote relays, a
  remote relay one bridge**; anything else answers 409. Use a different key for each remote relay, so that a stolen one
  gives away its own only. Optional: `power_dbm` (−10 to 22, default 22), `interval_s` (10 to 86400, default 300), how
  often the bridge asks the remote relay, `piece` (16 to 238, default 238), the most bytes of a record in a packet,
  and `drop_percent` (0 to 90), which ignores packets to test repeats. `GET /radio-links` lists the pairings without
  their keys and `DELETE /radio-links/<device ID>` ends one. Pairings survive a restart. They are not part of the
  settings or of a backup, and a factory reset erases them. The key crosses the local network in plain HTTP. The
  bridge serves its remote relays one after the other as soon as there is something new, and its own displays as
  usual. While it is standalone it sends its own default content. Each check also carries the bridge's time and UTC
  offset: a remote relay goes by that time unless an NTP server answered it in the last three hours, and by that
  offset if it has no time zone of its own. A remote relay stores that content as its default, over anything set there
  locally. Status shows each link under `radio.links`: `heard_dbm_db` is the signal and SNR of the other relay here,
  `peer_heard_dbm_db` those of this relay there, each with its age in seconds (`heard_s_ago`, `peer_heard_s_ago`).
  **A short press of BOOT** on either relay measures both anew, and the OLED shows them. A relay that Politburo manages can be a bridge, but not a
  remote relay.
- **Once Politburo manages the bridge, it manages its remote relays too**, each with its own content and settings
  ([how](https://github.com/sjm42/hopaganda-proto/blob/master/docs/enrollment.md#remote-relays-over-lora)). They are
  enrolled without further approval, now or whenever they are paired. `GET /radio-links` on the bridge has each one's
  `standing`. `GET /managed` on the remote relay has the `bridge`, and the usual local controls are locked, except its own
  Wi-Fi profiles, which its displays also get. `POST /managed/decommission` or `DELETE /radio-links/…` there ends both
  the pairing and the management. A relay removed in Politburo stays `revoked` until it is paired with a new key.
- **A remote relay needs no Wi-Fi.** Once it has reached its bridge it opens no setup network for lack of a profile;
  hold USER for 3 s for one. While Politburo has firmware for it, it looks for the
  [Service Wi-Fi](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md#remote-relays) about every 20 s,
  or after its own networks fail. It fetches the files with the address and certificate pin from its bridge and a token
  for downloads only, and leaves that network a minute after the last one. Meanwhile its web page can be reached there.
  The OLED stays on and shows the network it waits for, the download in percent, the restart, and `DONE` when the
  visitor can leave. That goes away with the network, a minute after the last download or the restart.
- Backup and restore require the configured admin token on station Wi-Fi or the setup or recovery AP.
  A backup is everything a relay needs to carry on: the settings record (network and MQTT secrets in plain text,
  token hashes, display defaults with their Wi-Fi passwords, private key material, content and input digests),
  the display associations and the BLE bonds with their keys. Each part carries a SHA-256 digest that detects
  corruption; the archive is not encrypted or signed. Protect the file against modification and disclosure: it can
  impersonate the relay to its displays and its broker. Both restore routes check every part before changing
  anything. Archives from firmware before full backups hold only the settings record and still restore.
- Standard restore requires the original device ID and restores the entire archive. In **Maintenance**,
  select **Restore to replacement hardware** to make other hardware of the same model take over a relay that
  failed or was retired. The replacement takes the backed-up device ID: from its restart it uses the original's
  MAC addresses, so its BLE address, its displays and their pairings, its MQTT client ID and topics, its keys and
  its content all carry on unchanged. Displays need nothing. Take the original out of service first: two relays
  with one identity disturb each other's displays and broker sessions. A factory reset of the replacement returns
  it to its own identity, with an empty configuration. After either restore, reconnect using the restored network
  settings and unlock with the admin token from the backup.
- Request bodies are limited to 16 KiB, except 256 KiB for both restore routes. A complete Postcard record must fit
  4,096 bytes.
  Use `POST /api/v1/content/size` with the editor body to check the prospective size without committing.
  The editor supports [templates 1–5](https://github.com/sjm42/hopaganda-proto/blob/master/docs/protocol.md#content-body), including guest Wi-Fi revision 2.

## Settings updates

`PUT /api/v1/settings` accepts a partial object. An included `profiles` array replaces the priority list.
Omitted credentials are matched by SSID. Changing the broker URI starts fresh broker credentials.
The fields `admin_token`, `content_token`, `private_key`, Wi-Fi and broker passwords, usernames, enterprise
identities and CA certificates are omitted from reads. Set a string field to an empty string to clear it
where permitted. Use `private_key` for dummy development round trips only.

```json
{
  "profiles": [{"ssid":"Example-Lab","password":"fictional-passphrase"}],
  "hostname": "example-relay",
  "ntp": "192.0.2.2",
  "time_zone": "EET-2EEST,M3.5.0/3,M10.5.0/4",
  "content_enabled": true,
  "oled_timeout": 120,
  "welcome": "Welcome",
  "display_firmware_url": "http://192.0.2.10/firmware-disp.hgfw",
  "display_firmware_offer": false,
  "mqtt": {"uri":"mqtts://broker.example","root":"hopaganda/v1"}
}
```

A profile uses DHCP unless all of `address`, `mask`, `gateway` and `dns` are supplied as IPv4 addresses.
Enterprise profiles add `username`, optional `identity`, `server_domain` and a PEM `ca`. The broker accepts
`username`, `password` and a PEM `ca` or uses the system trust bundle. An empty URI disables MQTT.
Only explicit `allow_plaintext: true` permits `mqtt://`. The broker worker restarts after a broker edit.
Wi-Fi profile, hostname and time changes restart the device.
An empty `ntp` uses the built-in public SNTP default once the relay has a station address.
Set `ntp` to a local server for offline installations. A manually configured server takes precedence.
`time_zone` is a POSIX TZ rule, up to 64 characters; a malformed one is refused. A zone name from the shared tz
database table, such as `Europe/Helsinki`, `europe/helsinki` or `Tallinn`, is saved as its rule, and `GET` returns
the rule. The web page lists the 488 names from `/zones.js` and names the cities that share the saved rule. Displays that announce local time
receive its current UTC offset at each check-in, for their status line and daily refresh. Empty means UTC. A change
takes effect at the next check-in, without a restart.

## A first visit

1. **Overview** shows network and broker state, mode, uptime, version, recent events and last acceptance. Poll lightweight status about every five seconds only while visible. Its **Politburo** panel enrolls the relay, shows the enrollment code, step and device certificate fingerprint, cancels an attempt and decommissions.
2. **Content** edits the welcome fallback and relay default separately. Select a supported template, enter text, inspect encoded Postcard size and warnings and submit. Acknowledge persistence immediately after success.
3. **Displays** lists bound displays with their last check-in and opens the enrollment window. Later show desired, transferred and applied revisions, error, power and refresh reason. Do not list the OLED. Framebuffer previews are deferred.
4. **Settings** includes Wi-Fi priority, IP, hostname, time, optional MQTT, authentication, local input enablement, OLED timeout, welcome and development OTA. Reconnect or reboot after network changes. Restart MQTT within its service. Apply content and display settings live where practical.
5. **Recent events** shows up to 64 events since the start, with their time. The page works that out from the uptime, so
   it is right for events from before the clock was set too. Keep network credentials and key material out of diagnostics.

## Routes

Prefix `/api/v1`. JSON unless explicitly transferring an archive. The following surface distinguishes local administration, recovery and future managed operation. Routes marked later are deferred.

| Method and suffix | Meaning |
|---|---|
| GET `/status` | Minimal public snapshot with the device ID and hostname. No content or secrets. |
| GET, PUT `/settings` | Sanitized settings, write-only infrastructure credentials. Omitted secrets remain unchanged. `display` holds the display defaults, see below. |
| GET, PUT, DELETE `/content` | Read, replace or remove relay default. Removal reveals welcome or identification. |
| POST `/content/blank` | Explicit blank, suppressing fallback |
| GET `/content/frame` | The rendered E1002 frame of the current content as a zlib stream; 404 until rendered |
| POST `/content/preview` | Render an editor body (as for PUT) without saving or sending: `{"state":"ready","bytes":…,"warnings":[…]}` or `{"state":"failed","error":"…"}`; 503 while another preview renders |
| GET `/content/preview` | The last preview as a zlib stream; 404 when none or the last one failed |
| GET `/displays` | Bound displays, the open enrollment window and the limit |
| POST `/displays/enroll` | Open a five-minute enrollment window for the code `{"code":"123456"}` shown on a display |
| DELETE `/displays/enroll` | Close the enrollment window |
| POST `/displays/firmware/fetch` | Download the display firmware package from `display_firmware_url` again, 202 |
| PUT `/displays/{id}` | Name a display: `{"name":"lobby-sign"}`, also its hostname; empty clears it. 422 for a name that is not a hostname. |
| POST `/displays/{id}/reset-settings` | The display drops its own settings at its next check-in and inherits every field. 422 for firmware without relay settings. |
| POST, DELETE `/displays/{id}/maintenance` | Ask the display to enter maintenance after its next check-in, or withdraw the request. Sent once. 422 for firmware without relay settings. |
| POST `/displays/reset-settings` | The same for every display that takes settings from the relay |
| DELETE `/displays/{id}` | Remove a display: it is told at its next check-in, then forgotten |
| POST `/displays/{id}/forget` | Forget a display at once, for one that never returns |
| GET `/displays/{id}` | Later, desired state and delivery progress |
| GET, PUT, DELETE `/displays/{id}/content` | Later, individual override. Delete restores inheritance. |
| POST `/displays/{id}/content/blank` | Later, deliberately blank one sign |
| PUT `/wifi-override` | On a managed relay, other Wi-Fi networks than Politburo's: `{"profiles":[…]}` as in `/settings`, at least one. Restarts the relay. Undone unless it reaches Politburo within 10 minutes |
| GET `/events`, GET `/diagnostics` | Local events as `[uptime in seconds, text]`, and downloadable sanitized report |
| GET `/fleet` | This relay (`own`) and those behind it over LoRa (`remotes`), each with its displays: name, approval, firmware, the last check-in and whether it shows the current content. `displays` is null for a remote relay not heard from since the start |
| POST `/identify`, POST `/self-test` | Identify relay or start a bounded hardware check |
| POST `/ota` | Start authorized URL-based update |
| POST `/backup`, POST `/restore` | Download a full backup or restore it to the original relay. |
| POST `/restore/replacement` | Take over the identity, displays and configuration of the relay in the archive. |
| GET `/managed` | Mode, Politburo device URL and pinned fingerprint, the enrollment attempt (URL, code, step, reason, retry trouble, expiry) and `backup`: whether Politburo holds the current archive or refused it, and the last upload result. `remotes` lists the relays that enroll along with this one over LoRa: `relay`, `hostname` and the names of its `displays`, both null until it has been heard from |
| POST `/managed/enroll` | Start enrolling with `{"url":"https://host:port"}`; 409 while managed and not revoked |
| POST `/managed/cancel` | End a running enrollment attempt |
| POST `/managed/decommission` | Leave managed mode with `{"confirm":"<relay ID>"}`; 422 on a mismatch |

A default exists independently of external displays. `PUT /api/v1/content` and MQTT `set/json` take any template
of the [wire specification](https://github.com/sjm42/hopaganda-proto/blob/master/docs/protocol.md) with its
`values` object:

```json
{"template_id":1,"template_revision":1,"values":{"text":"# Welcome\nGuest information"}}
{"template_id":3,"template_revision":1,"values":{"ssid":"Example-Guest","passphrase":"example-password","show_logo":false}}
{"template_id":5,"template_revision":1,"values":{"title":"Opening hours","pairs":[["Mon–Fri","9–17"]]}}
```

`GET /api/v1/content` returns the stored `directive`, the editor form `template` (`template_id`, `template_revision`,
`values`, or null for blank and welcome) and `rendering`: `{"state":"pending"}`, `ready` with the
compressed `bytes` and renderer `warnings` such as truncated text, or `failed` with an `error` in words. Values the
wire accepts can still be undrawable, such as a seven-character Wi-Fi password: the content is saved and `rendering`
explains. A saved template cannot be read by relay firmware 0.1.0, so
roll back only after setting plain text again.

An illustrative response for a newly persisted default follows. A repeated logical submission preserves the existing revision and returns `changed: false`.

```json
{"ok":true,"revision":7,"state":"accepted","changed":true}
```

Validate, serialize within limits and persist before successful submission. Do not wait for physical refresh. Return 200 on replacement, 201 on creation, 202 for a queued management action. Use 400 malformed, 401/403 unauthorized or forbidden, 404 unknown target, 409 incompatible state, 413 too large, 422 invalid values or known impossible layout. Storage failure is a server error, never a successful acceptance. API errors carry a stable code.

```json
{"ok":false,"error":"NotFound"}
```

In standalone mode the relay owns revisions. REST, editor and optional [MQTT](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md) converge through the same manager. Expose optional browser login and token authentication. The content API can be disabled. Managed mode disables local content writes and local management changes outside network recovery.

**Enrollment with Politburo.** Admin routes `managed…` start, follow and end it; the attempt lives in RAM and a restart
drops it. The relay asks the device URL, captures the listener's certificate on first contact and requires it on every
later request, polls while the despot decides and then collects its broker credentials, tests them and confirms. The
six-digit code shows on the OLED, which wakes and stays on while the attempt runs, and on the Overview page; compare
it with Politburo's before approving. The console logs the steps and the certificate fingerprint, never the code or
secrets. When an attempt ends the OLED shows why, awake, for five minutes. A managed relay's OLED status screen shows
`* MANAGED *` (or `* REVOKED *`). Decommissioning deletes the broker credentials and the pin and keeps the content,
displays and pairings; it does not tell Politburo.

**Managed intake.** Central content (`relay/R/set`) is decided by central revision: higher replaces, lower is a stale
retained copy, the same revision with other content is refused. An accepted one gets the next local revision, so
displays fetch it like any new default, and is acknowledged on `relay/R/reported`. The display list
(`relay/R/displays`) approves displays and names them; only approved displays are offered content and settings, the
rest keep their pixels and show "awaiting approval" on the Displays page. Its acceptance, and the latest refusal
with its reason, go to `relay/R/config/reported` with the joined SSID.

Settings (`relay/R/config`) follow the same revision rules. An accepted record sets the time zone, hostname, NTP
server, OLED timeout, admin token hash, status interval and display defaults; display fields it leaves out take the
protocol defaults. The relay checks the time zone with the shared protocol grammar and its own parser, and refuses a
record whose BLE settings would not fit the link for an approved display's name, as Politburo checks before
publishing. Display firmware then comes only from Politburo, so the local package URL is cleared. Hostname,
NTP and Wi-Fi changes restart the relay after it has reported them and published `offline`. A new Wi-Fi set is on
trial: if the relay has not reached the broker within 10 minutes of starting, it restarts on the last working set
and reports `"wifi":"reverted"` until a new settings revision arrives.

A local Wi-Fi override, `PUT /wifi-override` or the profiles saved through the recovery AP, replaces Politburo's
networks and nothing else. It is on the same trial: an override that has not reached the broker 10 minutes after the
restart is undone, and the relay reports what it did before. One that has reports `"wifi":"override"` and stays until
the next settings revision. `/status` shows this as `wifi`: its `source` (`central`, `override` or `reverted`), whether
the networks are on `trial`, and whether the last override `failed`. It is null where the networks are the relay's own,
as on a standalone or remote relay.

The display package the record names is fetched from
`GET /device/v1/firmware/{sha256}` with the pinned certificate and device token into RAM, checked against the size
and digest the record gives and against its header, then offered to approved displays running an older version; the
local offer and force switches do not apply. A display that does not announce the managed feature (128) is also
offered another build of its own version, forced, since it cannot lock its settings; never an older version.
`relay/R/status` reports it as `fetching`, `ready` or `invalid`. An invalid file is not fetched again until the
record names another.

**Relay status.** `relay/R/status` also carries `address`, the relay's IPv4 address on its Wi-Fi network, so the
operator can open this web interface from Politburo. Politburo may see another source address through NAT; reaching
the relay is up to the operator's network. Politburo must accept the field before relays send it.

**Display status.** While managed, the relay publishes `relay/R/display/D/status`, retained, for each approved
display after its check-in and after it stores a frame, and for every approved display seen since start on each
connect. The record carries the check-in time, model, firmware and short build, power, battery and signal, since
when it runs on battery and when the battery was last full, the
offered and held settings fingerprints with the local-field mask and the managed feature, and the stored and applied
frames as central revisions. A frame counts only when it matches the frame the relay offers for the central revision
it holds; an older one is left out. Displays seen before a restart wait for their next check-in. The relay does not
clear a removed display's record; it lasts until the broker restarts.

**Managed displays.** While managed, the relay's `Welcome` to an approved display that announces feature 128 sets
settings flag 4: the display drops its local values, locks its settings page and reports an empty local-field mask.
Displays without the feature get the record without the flag. After decommissioning the flag is no longer sent,
and the display unlocks at its next check-in.

The relay image the record names is installed when its digest differs from the last one installed this way, older
versions included: streamed from the same route into the inactive slot, its project name checked, its size and
SHA-256 checked before the slot is set to boot. The relay then waits until no display holds a BLE link or a firmware
transfer, reports, publishes `offline` and restarts. `relay/R/status` reports `fetching`, `pending` until the image
confirms itself on trial, then `running`. One that does not confirm itself is rolled back by the bootloader and
reported `rolled_back`; a file that fails the checks is `invalid`. Neither is tried again until the record names
another file. The local OTA route still works while managed. Public status remains available. Do not expose state-changing GETs.

**Backup upload.** A managed relay sends its full backup, the same archive the admin download gives, to
`PUT /device/v1/backup` with its `Content-Digest`, once the archive has stayed unchanged for a minute after a change
to the record, the display associations or the BLE bonds. It skips an archive Politburo has acknowledged, also after
a restart: the acknowledged digest is kept in flash apart from the record. Failures back off from 5 s to 5 min with
jitter, longer when Politburo sends `Retry-After`. An archive Politburo refuses as invalid, too large or not this
relay's is not sent again until it changes. The console logs each result, never the archive or the token.

A remote relay's backup goes over LoRa instead, in parts of 4,000 bytes at the bridge's regular checks, once it has
stayed unchanged for 15 minutes. The bridge checks and uploads it, and the remote relay stores the outcome, so an archive
that Politburo has is never sent again.

**Revision check.** Once per run while managed, so after enrollment and after a restore, which restarts the relay,
the relay sends the central revisions it has accepted to `POST /device/v1/revisions` before any other request.
Politburo answers `current`, or `fenced` when the relay holds revisions it never issued: the relay then keeps
serving its cached state, records the event and asks again hourly. `GET /managed` shows the answer as `standing`.

**Display pairings.** A managed relay submits each bound display Politburo has not approved to
`POST /device/v1/displays/pending`, with its model, firmware and local name, before any backup upload. It submits a
display again when that changes and every pending one after reconnecting to the broker. Approval arrives with the
display list; a rejection marks the pairing for removal at the display's next check-in, as the Displays page's Remove
does. Failures back off as backup uploads do.

**Pairing from Politburo.** A managed relay also subscribes to `relay/R/command`. A `pair` command carries the code
a display shows and opens the same window as the Displays page's code field. The relay refuses it while another
window is open, without a set clock, after the command's expiry, when it holds the maximum number of displays or
while its display records are locked, and ignores a repeated request. `cancel_pair` closes the window its own
request opened; a code typed locally replaces Politburo's window and reports it cancelled. Progress goes to
`relay/R/command/reported`, not retained. The display's pending submission names the request, so Politburo approves
it at once. The link is kept in RAM only. The relay subscribes to commands after its other topics; a broker that
refuses them, as one serving an older Politburo does, leaves the session running without pairing from Politburo.
The status lists `remote-pairing` under `features` only while the subscription is granted.
[Command contract](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md#commands)

Separate read-only monitoring, content input, administration and backup privileges. Require administrative authorization for sensitive operations. A content token never suffices for backup, restore, OTA or self-test. Displayable data can be logged. The diagnostic export excludes keys, infrastructure passwords, credentials and any event containing those fields. See [full export and restore policy](https://github.com/sjm42/hopaganda-proto/blob/master/docs/security.md).

## Diagnostics

Status and diagnostics include the device and firmware identity, IDF version, build time, Git revision, wire
version, OTA slot and state, reset reason, uptime, address, RSSI in dBm, clock (`utc` seconds, null until NTP),
Wi-Fi, MQTT, screen and expander state, configured limits, revision, flash, PSRAM, internal free heap, minimum free heap
and minimum remaining main-task stack. `internal_min`, `internal_largest`, `psram_free` and `psram_min` give the
internal RAM low-water mark and largest free block, and free and low-water PSRAM. Memory quantities are bytes.
Status counts bound displays; diagnostics add whether BLE runs and how many display links are open.

## Display settings

Displays with firmware that reports the `SETTINGS` feature take their settings from the relay: Wi-Fi networks,
admin token, power mode, check-in intervals and jitter, minimum redraw, daily refresh hour, status line, maintenance
timeout, stay-awake and sounds. Each display field is either **inherited** from the relay or **local**, set on that
display's own page; a local value always wins. The relay keeps one set of defaults for all displays, plus a name per
display that becomes its hostname. A relay starts with the firmware defaults in
[`hopaganda_proto::settings`](https://github.com/sjm42/hopaganda-proto/blob/master/src/settings.rs).

`GET /settings` returns them under `display`, with Wi-Fi passwords left out and `admin_token` true or false.
`PUT /settings` changes them field by field:

```json
{"display":{"profiles":[{"ssid":"Example-Site","password":"example-secret"}],"sounds":false,"admin_token":"display-admin-token-1"}}
```

A Wi-Fi network sent without its password keeps the saved one. `admin_token` is stored as a salted PBKDF2-HMAC-SHA256
hash and never returned; `null` withdraws it. With no token the relay sends none, and each display keeps its own: the
relay never spreads an empty token. The relay page warns about that.

At each check-in `Welcome` names the SHA-256 of the display's record; a display holding another one asks for it with
`Settings` before content and firmware. The display reports which fields it sets itself, and `GET /displays` shows
that under `settings`: `{"reported":true,"current":true,"local":["sounds"],"reset_pending":false}`, or `null` for
firmware without relay settings. A display in maintenance on station Wi-Fi reports its address, and the list
carries `"maintenance":{"url":"http://192.0.2.17/","ago_s":12}` with a link on the page. **Enter maintenance**
sets `maintenance_requested` until the display's next check-in; pressing green on the display checks in at once. It goes when the display
checks in from outside maintenance, which it does as it leaves, or after two of its check-in intervals and its jitter
without word, up to two days for a display with its own interval. **Use relay settings** on one display, or **Also make every display drop its own
values** when saving the defaults, sets `reset_pending` until the display's next check-in.

## Displays over BLE

The relay is the BLE peripheral of the [link contract](https://github.com/sjm42/hopaganda-proto/blob/master/docs/link.md).
It advertises continuously as `hg-relay-` plus the last six ID digits and accepts at most four links at once.

- **Enroll.** Press green on an unpaired display and wait for its code. In **Displays**, type the code, or on a
  managed relay type it in Politburo. The relay sets the
  enrollment flag for five minutes and accepts one display. The OLED shows the code meanwhile. Three failed pairings
  close the window. The window also closes after the first display introduces itself.
- **Gatekeeping.** Outside a window the relay disconnects any peer it does not know, so pairing cannot start. The
  exchange characteristic requires authenticated encryption. A bonded peer must greet with the display ID it enrolled with.
- **Records.** The association record lives under its own NVS key beside the settings record, with a SHA-256 digest.
  An unreadable record keeps every bond and locks enrollment and removal until a reset. Bonds themselves live in the
  default `nvs` partition. Backups include both, so a restored or replacement relay keeps its displays.
- **Remove.** `DELETE /displays/{id}` marks the display. At its next check-in it receives `Removed`, then the relay deletes
  the association and the bond. `POST /displays/{id}/forget` deletes both at once; that display keeps its own pairing
  until reset. A bond without an association is deleted when no link is open.
- **Factory reset** of the relay also deletes all bonds.
- **Content.** The relay renders the default content (any template, or blank) for the E1002 profile once per content
  revision, outside the relay lock, and keeps only that frame in RAM. At each check-in a display asks with `Sync`; the
  relay answers `Current` when the display already holds that revision and fingerprint, otherwise it offers the frame and
  serves it in chunks. A content change while a display fetches makes its next `Fetch` stale. The display reports what it
  stored. The relay learns the sign's last confirmed `applied` state from a later BLE greeting.
- **Firmware.** `display_firmware_url` names an `HGFW` package from `./make_ota_image` in the display repository
  (empty, or `http://`/`https://`, at most 255 bytes). The relay downloads it once its network is up, again when
  the URL changes and on `POST /displays/firmware/fetch`, retrying a failed fetch every ten minutes. It checks the
  header and project, then keeps the package in flash, also over a restart. A URL change or a refetch drops the held
  package first: transfers in progress are cut at their next chunk, and nothing is offered until the new package is
  held. `firmware.room` is false on a relay that was never flashed over USB with 2.0.0 or later: it cannot hold one. The relay does not poll the URL. With `display_firmware_offer` true it offers the
  package to displays of the package's model that run an older version; the display checks the same. With
  `display_firmware_force` also true (development, stored only while true) it offers the package to every display of
  the model that reports another build, whatever the versions. A build is the image's ELF SHA-256: the relay reads the
  package's from its first block, displays report theirs in their greeting. `firmware` in the list shows the settings,
  the held package with its `build` and the last fetch error. Each display's `seen.build` is the build it reported
  last, null for displays before this field. Its `update` shows the latest transfer: version and build, bytes done of
  total, seconds spent, seconds since the last chunk, and whether the display has come back running that build (or,
  without builds, that version; `running` is the version it reported last). See [display firmware](https://github.com/sjm42/hopaganda-proto/blob/master/docs/link.md#display-firmware).
- **Signal.** `seen.rssi_dbm` is the display as the relay receives it; `seen.relay_rssi_dbm` is the relay as the display
  received it on the same link, reported in its greeting. Each is null when unknown. The console prints both with a
  plain reading of the weaker one after every visit.
- **Power.** `seen.battery_mv` is the display's battery at rest and `seen.power` its charger's report: `battery`,
  `charging`, `charged` or `external` (external power without charging), null when unknown.
  `seen.battery_since` and `seen.full` are UTC seconds: since when it runs on battery, and when the battery was first full
  after external power last came. Each is null when unknown or from display firmware before 2.2.0.

Example list:

```json
{"enrollment":null,"locked":false,"limit":64,"rendered":{"revision":3,"bytes":5210,"fingerprint":"5e1a0c9b72d4"},
 "displays":[{"id":"0a1b2c3d4e5f","address":"0a:1b:2c:3d:4e:61","model":"E1002","firmware":"1.0.0","width":800,
 "height":480,"format":3,"battery":false,"buttons":true,"enrolled_at":1765000000,"removing":false,
 "seen":{"ago_s":12,"utc":1765000300,"rssi_dbm":-61,"relay_rssi_dbm":-64,"battery_mv":null,"power":null,"start":"timer",
 "battery_since":null,"full":null,"stored":3,"applied":2,"transferred":3,"stored_current":true,"applied_current":false,
 "build":"e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1"},
 "update":{"version":"1.0.1","done":655200,"total":1321363,"installed":false,"seconds":95,"ago_s":0,"running":"1.0.0",
 "build":"5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a"}}],
 "firmware":{"url":"http://192.0.2.10/firmware-disp.hgfw","offer":true,"force":false,"error":null,"pending":false,
 "package":{"url":"http://192.0.2.10/firmware-disp.hgfw","model":"E1002","version":"1.0.1","bytes":1321363,
 "image_bytes":2072480,"ago_s":3600,"build":"5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a"}}}
```
