# Changelog

## 0.2.0 (unreleased)

- Templates on the Content tab: plain text, Announcement, Guest Wi-Fi, Text and QR code, Information list, with a
  markup reference. The tab shows the frame the displays get, renderer warnings, and why content cannot be drawn.
  `GET /content/frame` serves it. MQTT `set/json` takes templates too. Rendering runs in a short-lived thread with
  its stack in PSRAM, because the compressor builds a 64 KiB buffer on the stack.
- Markup colours use the panel ink names `[black]`, `[red]`, `[yellow]`, `[blue]`, `[green]` (renderer
  `LAYOUT_REVISION` 4). The OLED strips them.
- Display firmware over BLE: the relay downloads the display's `HGFW` package from a configured URL into PSRAM and,
  once *Offer to displays* is ticked, offers it at check-ins. Settings `display_firmware_url` and
  `display_firmware_offer`, `POST /displays/firmware/fetch`, `firmware` and per-display `update` in `GET /displays`.
  The Displays tab has the settings, the held package and a progress bar per display. The console logs the fetch,
  the offer, progress every 10 % with the rate, and the result.
- The console names a check-in from a display in maintenance `maintenance` (link start reason 5).
- Console lines carry the UTC wall-clock time like ESP-IDF's own (`(YY-MM-DD HH:MM:SS.sss)`), or the uptime until
  the clock is set. ESP-IDF logs use log V2 with full system time.
- The render thread's PSRAM stack is 256 KiB.
- The console prints one line per display visit: ID, model, firmware, why it woke, signal strength in dBm with a
  plain reading, what happened (check-in, pairing, content sync or transfer with size and time, removal), duration
  and how the link closed. NimBLE's advertising chatter and esp32-nimble's unused-event warnings are muted.
- Displays report how they hear the relay in `Hello`; the Displays tab, `GET /displays` (`seen.relay_rssi_dbm`) and the
  console show the signal in both directions.
- OTA prints the URL, the version change and the hand-over; a new image on trial says when it is confirmed or rolled
  back.
- Fixed the content page losing its controls (and appearing locked after a reload) because of a broken button tag.
  The same fault left Start update, backup, restore, enrollment and diagnostics without handlers.
- Content page Preview button: renders the editor's content on the relay without saving or sending it
  (`POST`/`GET /content/preview`), so layouts can be tried before displays get them. Renders run on a PSRAM-stack thread
  off the web runtime, one preview at a time.
- Overview shows the relay's clock in the browser's time zone (with any offset from the browser of 5 s or more) and the
  header shows the running OTA slot. `GET /status` adds `utc`.
- `Welcome` carries the relay's time in milliseconds when NTP has set its clock, for displays without network time.
- OTA erases the slot as the image arrives, in 64 KiB blocks, instead of erasing 6 MiB first, and logs progress and
  the cause of a failure.
- `make_ota_image` also copies the image to `firmware-relay.bin` in the checkout, as the display does. The build
  script names its inputs, so that copy no longer triggers a rebuild.
- Default content goes to bound displays over BLE: the relay renders it with `hopaganda-render` (E1002 profile, held
  in RAM only), offers it at check-in and serves it in chunks. The Displays tab shows the rendered revision and each
  display's delivery state.
- Web page header shows relay state and access as badges, as on the display. Unlock checks the token against the relay
  and drops a rejected one; Unlock and Lock follow the real access.
- BLE peripheral for displays with `esp32-nimble` 0.14: link v1 advertising, authenticated exchange characteristic,
  passkey enrollment window from the web page, display list, removal at next check-in and immediate forget. A separate
  `displays` record keeps associations; NimBLE keeps bonds. The OLED shows the code while a window is open.
- Partition table: default `nvs` grows to 128 KiB for bonds; `otadata` and `phy_init` move. Reflash once over USB
  with `RELAY_ERASE_NVS=1 ./flash`.
- ESP-IDF v6.1.1 with picolibc (`--cfg espidf_picolibc`), `esp-idf-sys` 0.39, `esp-idf-svc` 0.54, ESP-MQTT 1.2.0,
  `sha2` 0.11.

## 0.1.0

- Standalone 0.1.0 Wio-LR2021 firmware for ESP-IDF 6.1 with protected setup, recovery and local administration.
- Durable defaults, standalone MQTT, OLED preview, diagnostics, privileged backup and development OTA.
- Linux state and CLI integration tests, flash helpers and a separate OTA rollback probe.

- Board reference and vendor-firmware observations, firmware design and planned local API.
- Bring-up sequence, size budgets and verification boundaries.

No tagged release yet. This repository versions independently of the wire protocol.
