# Local administration and REST

**Proposed interface for 0.1.0.** No server has shipped. Use Axum, Askama and modest JavaScript. Serve locally built assets without a CDN. Design for phones first. Use the Hopaganda loudspeaker and a restrained red, black and white palette. Keep visitor branding separate.

## A first visit

1. **Overview** shows network and broker state, uptime, version, recent events and last acceptance. Poll lightweight status about every five seconds only while visible.
2. **Content** edits the welcome fallback and relay default separately. Select a supported template, enter text, inspect encoded Postcard size and warnings and submit. The OLED preview may clip. Acknowledge persistence immediately after success.
3. **Displays** is empty before BLE support. Later show desired, transferred and applied revisions, last contact, error, power and refresh reason. Do not list the OLED. Framebuffer previews are deferred.
4. **Settings** includes Wi-Fi priority, IP, hostname, time, optional MQTT, authentication, local input enablement, OLED timeout, welcome and development OTA. Reconnect or reboot after network changes. Restart MQTT within its service. Apply content and display settings live where practical.
5. **Logs** shows a bounded in-memory history of roughly 50–100 events. Use UTC when synchronized and uptime otherwise. Keep network credentials and key material out of diagnostics.

## Routes

Prefix `/api/v1`. JSON unless explicitly transferring an archive. The following surface distinguishes local administration, recovery and future managed operation. The exact route names are draft.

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
| POST `/backup`, POST `/restore` | Explicit full configuration archive, including private keys, for development. Production policy undecided. |

A default exists independently of external signs. Use a simple text request at `PUT /api/v1/content`.

```json
{"template_id":1,"template_revision":1,"values":{"text":"# Welcome\nGuest information"}}
```

An illustrative response for a newly persisted default follows. A repeated logical submission preserves the existing revision and returns `changed: false`.

```json
{"ok":true,"revision":7,"state":"accepted","changed":true}
```

Validate, serialize within limits and persist before successful submission. Do not wait for physical refresh. Return 200 on replacement, 201 on creation, 202 for a queued management action. Use 400 malformed, 401/403 unauthorized or forbidden, 404 unknown target, 409 incompatible state, 413 too large, 422 invalid values or known impossible layout. Storage failure is a server error, never a successful acceptance. Use stable codes with readable English messages.

```json
{"ok":false,"error":"unknown_display","message":"This display is not enrolled."}
```

In standalone mode the relay owns revisions. REST, editor and optional [MQTT](https://github.com/sjm42/hopaganda-proto/blob/master/docs/mqtt.md) converge through the same manager. Expose optional browser login and token authentication. The content API can be disabled. Managed mode disables local content writes and local management changes outside network recovery. Public status remains available. Do not expose state-changing GETs.

Separate read-only monitoring, content input, administration and backup privileges. Require administrative authorization for sensitive operations. A content token never suffices for restore, OTA or self-test. Displayable data can be logged. The diagnostic export excludes keys, infrastructure passwords, credentials and any event containing those fields. See [full export and restore policy](https://github.com/sjm42/hopaganda-proto/blob/master/docs/security.md). Ordinary HTTP body limits do not govern streamed, separately bounded maintenance archives.

## Diagnostics

Include firmware version, commit, dirty state, build timestamp, ESP-IDF and wire versions, enabled features, board, active OTA slot, reset reason, uptime, IP addresses, RSSI, broker and time status, heap low-water marks, PSRAM, display count, revision counts and component errors. Add last central contact, key generation and age in managed mode. Read maintained snapshots. Explicit test jobs may inspect I²C devices, panel patterns, LED, memory and networking without blocking HTTP.
