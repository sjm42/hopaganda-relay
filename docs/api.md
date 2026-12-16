# Local administration and REST

**0.1.0 development interface.** Axum on Tokio serves the HTML page, stylesheet, script, logo and favicon.
Cargo gzips all five at build time. The firmware stores and sends the gzip bytes directly. Use
`curl --compressed` to read static assets from the command line. An explicit `Accept-Encoding`
that excludes gzip gets HTTP 406. API responses are still JSON without gzip.
Use the numeric relay address on a trusted network. Every API request requires `X-Hopaganda: 1`.
Send an optional `Authorization: Bearer <token>` header. The web UI keeps the token in session storage
for the current tab and relay address across reloads. Use **Lock** to clear it from the tab.
Responses disable caching and the server does not enable cross-origin requests. HTTP does not protect
credentials on an untrusted network.

## Access and limits

- Status is public. The setup or physical recovery AP allows initial administration when no admin token exists.
  Once set, that token is required for administration even on the AP. Without it, station-side administration
  is unavailable. Admin and content tokens must differ, each with 16–128 visible ASCII characters.
- Content reads, size queries and edits accept either token. If neither exists they are open.
  Turning off `content_enabled` restricts these routes to administrators. MQTT is configured separately.
- Settings, events, display listing, diagnostics, identification and self-test require administrative access.
  Events include uptime and fixed descriptions. Diagnostics exclude content, event payloads and secrets.
- OTA requires the configured admin token. It accepts `{"url":"http://192.0.2.1/relay.bin"}` for development.
  Status reports the OTA state as 0 idle, 1 downloading or −1 failed. Success reboots the device.
- Backup and restore require the configured admin token on station Wi-Fi or the setup or recovery AP.
  The JSON archive contains a versioned snapshot, identity, model, firmware, plaintext secrets,
  application-owned dummy key material and input digests. SHA-256 detects corruption. Protect the file against
  modification and disclosure. Both restore routes check compatibility and integrity before replacing the NVS record.
- Standard restore requires the original device ID and restores the entire snapshot. In **Maintenance**,
  select **Restore to replacement hardware** to import an archive from a different relay of the same model.
  This restores network settings, local tokens and saved content under the receiving relay's ID. It keeps any
  private key already on the destination, clears the archived MQTT credentials and input digests, and disables
  MQTT until you configure the broker for the new ID. After either restore, reconnect using the restored
  network settings and unlock with the admin token from the backup.
- Request bodies are limited to 16 KiB, except 96 KiB for both restore routes. A complete Postcard record must fit 4,096 bytes.
  Use `POST /api/v1/content/size` with the editor body to check the prospective size without committing.
  Only template 1 revision 1 is supported. A display route returns 404 for an administrator in this release.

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
  "content_enabled": true,
  "oled_timeout": 120,
  "welcome": "Welcome",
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

## A first visit

1. **Overview** shows network and broker state, uptime, version, recent events and last acceptance. Poll lightweight status about every five seconds only while visible.
2. **Content** edits the welcome fallback and relay default separately. Select a supported template, enter text, inspect encoded Postcard size and warnings and submit. The OLED preview may clip. Acknowledge persistence immediately after success.
3. **Displays** returns an empty list before BLE support. Later show desired, transferred and applied revisions, last contact, error, power and refresh reason. Do not list the OLED. Framebuffer previews are deferred.
4. **Settings** includes Wi-Fi priority, IP, hostname, time, optional MQTT, authentication, local input enablement, OLED timeout, welcome and development OTA. Reconnect or reboot after network changes. Restart MQTT within its service. Apply content and display settings live where practical.
5. **Recent events** shows up to 64 events with uptime in seconds. Keep network credentials and key material out of diagnostics.

## Routes

Prefix `/api/v1`. JSON unless explicitly transferring an archive. The following surface distinguishes local administration, recovery and future managed operation. Routes marked later are deferred.

| Method and suffix | Meaning |
|---|---|
| GET `/status` | Minimal public snapshot. No content or secrets. |
| GET, PUT `/settings` | Sanitized settings, write-only infrastructure credentials. Omitted secrets remain unchanged. |
| GET, PUT, DELETE `/content` | Read, replace or remove relay default. Removal reveals welcome or identification. |
| POST `/content/blank` | Explicit blank, suppressing fallback |
| GET `/displays` | Known external signs |
| GET `/displays/{id}` | Later, desired state and delivery progress |
| GET, PUT, DELETE `/displays/{id}/content` | Later, individual override. Delete restores inheritance. |
| POST `/displays/{id}/content/blank` | Later, deliberately blank one sign |
| GET `/events`, GET `/diagnostics` | Local events and downloadable sanitized report |
| POST `/identify`, POST `/self-test` | Identify relay or start a bounded hardware check |
| POST `/ota` | Start authorized URL-based update |
| POST `/backup`, POST `/restore` | Download a full configuration archive or restore it to the original relay. |
| POST `/restore/replacement` | Import an archive from another relay of the same model. |

A default exists independently of external signs. Use a simple text request at `PUT /api/v1/content`.

```json
{"template_id":1,"template_revision":1,"values":{"text":"# Welcome\nGuest information"}}
```

An illustrative response for a newly persisted default follows. A repeated logical submission preserves the existing revision and returns `changed: false`.

```json
{"ok":true,"revision":7,"state":"accepted","changed":true}
```

Validate, serialize within limits and persist before successful submission. Do not wait for physical refresh. Return 200 on replacement, 201 on creation, 202 for a queued management action. Use 400 malformed, 401/403 unauthorized or forbidden, 404 unknown target, 409 incompatible state, 413 too large, 422 invalid values or known impossible layout. Storage failure is a server error, never a successful acceptance. API errors carry a stable code.

```json
{"ok":false,"error":"NotFound"}
```

In standalone mode the relay owns revisions. REST, editor and optional [MQTT](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md) converge through the same manager. Expose optional browser login and token authentication. The content API can be disabled. Managed mode disables local content writes and local management changes outside network recovery. Public status remains available. Do not expose state-changing GETs.

Separate read-only monitoring, content input, administration and backup privileges. Require administrative authorization for sensitive operations. A content token never suffices for backup, restore, OTA or self-test. Displayable data can be logged. The diagnostic export excludes keys, infrastructure passwords, credentials and any event containing those fields. See [full export and restore policy](https://github.com/sjm42/hopaganda-proto/blob/master/docs/security.md).

## Diagnostics

Status and diagnostics include the device and firmware identity, IDF version, build time, Git revision, wire
version, OTA slot and state, reset reason, uptime, address, RSSI in dBm, clock availability, Wi-Fi, MQTT,
screen and expander state, configured limits, revision, flash, PSRAM, internal free heap, minimum free heap
and minimum remaining main-task stack. Memory quantities are bytes. No external displays are registered.
