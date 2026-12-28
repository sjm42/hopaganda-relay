# Changelog

## 2.5.0 (2026-12-28)

- Dependency updates.

## 2.4.1 (2026-12-27)

- Dependency updates.

## 2.4.0 (2026-12-25)

- Managed displays receive content and Wi-Fi settings only after Politburo approves their current BLE bond.
  Update Politburo first, then bridges, then remote relays. The relay uses the existing BLE exchange with display
  firmware 2.2.0.
- A bridge retries a remote enrollment that hits Politburo's cap while continuing to serve its other remote relays.

## 2.3.0 (2026-12-23)

- **LoRa signal in both directions.** The OLED of a remote relay shows how it hears its bridge and how the bridge hears
  it, in dBm and SNR, each with its age. It used to say **LoRa to** the bridge even long after the link was lost. A
  bridge shows the signal of its remote relay, or how many of several answer. The page and Politburo have both too.
- **A short press of BOOT measures it now**, on either relay. A remote relay asks its bridge up to three times in 12
  seconds, then shows **No answer** with the last values. Politburo hears of the contact at once. It does nothing on a
  relay that is not paired over LoRa and never starts the radio.
- A bridge tells its remote relays how it hears them, in 4 bytes at the end of each check. Remote relays of 2.2.0 ignore
  them. Politburo of 2.2.0 refuses the new values: update Politburo first.

## 2.2.0 (2026-12-23)

- The display lists on the page and in Politburo say since when a display runs on battery and when its battery was last
  full, such as "on battery for 23 days". Over LoRa too. Needs display firmware 2.2.0, and Politburo 2.2.0 first.
- **DONE, You can leave** goes away when the relay leaves the Service Wi-Fi, a minute after the last download or the
  restart. It stayed for 15 minutes.

## 2.1.0 (2026-12-23)

- **Two relays pair over LoRa with a six-digit code**, from the page and a button instead of with `curl`. Start it under
  **Overview → LoRa** on the bridge, hold BOOT for 3 seconds on the other relay and press it once more to confirm
  its LoRa antenna. Type the code from its screen. The remote relay needs no page, network or token for this. The page
  also lists the pairings and ends them. BOOT does nothing on a relay that is paired over LoRa or managed.
- **Overview shows the relays and displays under this relay**, also those behind it over LoRa, with content, last
  check-in, power and firmware of each display.
- The page's tabs have addresses, such as `/settings`, so that a reload stays where it was and bookmarks work.
- Settings and content that Politburo manages are greyed out, instead of being refused after saving. A remote relay's
  Wi-Fi networks can still be changed.
- **Local override** of a managed relay's Wi-Fi, on its page under **Settings**, for when the networks from Politburo do
  not reach it. An override that does not reach Politburo within 10 minutes is undone, now also one saved in the setup
  network. One that does stays until the next settings from Politburo.
- Wi-Fi networks from Politburo get their 10 minutes also on a relay that has been up for longer. It could go back to
  the old ones just before restarting into the new.
- A display that already shows the same picture under an earlier revision counts as up to date in Politburo. After a
  relay was paired or enrolled anew, it stayed "pending" there until the next change of content.
- Every console line starts with a letter for its level, `I`, `W` or `E`, as those from ESP-IDF do. Something that failed
  and is retried, worked around or skipped is a `W`.
- Recent events show the time instead of the uptime, and which display, relay, revision or setting they are about.
- A relay with remote relays over LoRa names them and their displays when it asks to be enrolled, so that one approval in
  Politburo 2.1.0 covers them all. Its page lists them, and says which it has not heard from yet. With an older Politburo
  they are enrolled one after the other as before. The remote relays need no update.

## 2.0.0 (2026-12-23)

Relays on Wi-Fi and their displays go on working with earlier versions of each other and of Politburo. LoRa is still
experimental and off by default.

- **New flash layout, once over USB.** `./flash` moves settings, content, displays and LoRa pairings to it by itself. A
  relay updated over the network keeps the old layout and works as before, except that it cannot hold display firmware
  until it is flashed over USB. See [bring-up](docs/bring-up.md#operator-procedure).
- Display firmware is kept in flash instead of memory. After a restart displays can get it at once, without the
  network, and more than 1 MB of memory is free.
- **Both ends of a LoRa pairing must be updated**: the packets have changed, and a relay with 1.8.0 no longer answers.
  Pairings stay as they are. From now on, update the bridge first: a bridge works with remote relays of this and every
  later version up to its own.
- A remote relay calls its bridge as soon as it starts, instead of waiting for its next check. A new firmware image that
  cannot reach the bridge the previous one reached is taken back after 30 minutes.
- **Firmware for remote relays over a Service Wi-Fi.** While Politburo has firmware for it, a remote relay without
  Wi-Fi looks for the network set there, such as your phone's hotspot on 2.4 GHz, and fetches the firmware over it. The
  screen shows the progress and says `DONE` when you can leave. Displays learn that network too.
- A remote relay's backups go to Politburo over LoRa, 15 minutes after the last change.
- A remote relay that has reached its bridge no longer opens its setup network for lack of Wi-Fi. Hold USER for 3 s to
  open it.
- A relay paired over LoRa with one that Politburo manages is enrolled by itself and gets its own content, settings,
  display approvals and pairing windows through it. The other relay, its bridge, publishes its status, its displays'
  status and what it accepted. It keeps its own Wi-Fi and can still be reached over it, if it has any.
  See [REST](docs/api.md) and [measurements](notes/hardware.md#remote-relays-over-lora). This takes a Politburo that
  knows remote relays; with an older one, or without, the bridge's own content is copied as before.
- `GET /api/v1/radio-links` says how each remote relay stands with Politburo, and `GET /api/v1/managed` names the
  bridge.
- Content is rendered for each kind of panel among the displays, by the size and pixel format they announce, and a
  display package for the E1002 is offered to an E1001 too. Displays for the E1001 follow later.
- The radio gets Semtech's firmware patch 03.16 at every start. It replaces the regulator setting the relay made itself.
  `GET /api/v1/status` shows it as `radio.firmware`, `1.24 patch 03.16`. The patch is under the Clear BSD licence, which
  is in `src/device/radio_patch.rs`.
- Fixed: starting an enrollment again while Politburo was answering the previous attempt could end the new one as
  expired.

## 1.8.0 (2026-12-23)

- The LR2021 LoRa radio can be used. It is off by default and held in reset: turn it on under Settings or with
  `PUT /api/v1/radio`, and only with a LoRa antenna attached, as sending without one can damage it. A backup never
  turns it on. It works on 869.43125 MHz with the EdgeFastLow settings. `POST /api/v1/radio-test` measures the
  link between two relays.
- Experiment: `PUT /api/v1/radio-links/<device ID>` pairs two relays, and the bridge's default content then reaches the
  remote relay over LoRa, encrypted, acknowledged and compressed. A bridge has up to 8 remote relays, and sends
  them its clock, so that a remote relay without Wi-Fi knows the time. See [REST](docs/api.md) and
  [measurements](notes/hardware.md#remote-relays-over-lora).
- The web page shows the relay's hostname on every tab, in the Overview heading and in the browser's tab, and
  `GET /api/v1/status` has it as `hostname`, empty if none is set.
- Fixed the time zone field in Firefox: typing a city such as `Helsinki` now suggests its zone.
- A relay right next to its Wi-Fi access point lowers its transmit power. At full power one sent 15 times slower than at
  11 dBm.
- Fixed a memory leak: every finished thread left 176 bytes of internal RAM behind, so each rendered content and each
  failed request to Politburo cost that much. A relay lost its Wi-Fi after some 250 contents. Work that ends now runs on
  plain ESP-IDF tasks.
- Network packets are kept in PSRAM. Four busy HTTP connections had taken nearly all free internal RAM.
- Dependency updates: `uuid` 1.30 and build tools. `libc` stays at 0.2.191.
- A new firmware image is confirmed after 15 s instead of 8, past the start of the radio.

## 1.7.1 (2026-12-22)

- `libc` is pinned to `=0.2.191` in `Cargo.toml`, so `cargo update` keeps it: 0.2.192 has no `flock` for ESP-IDF
  and esp-idf-sys does not compile with it.

## 1.7.0 (2026-12-21)

- The time zone field lists all 488 tz database zones by name, from the shared protocol table served as
  `/zones.js` (about 5 KB compressed), instead of 24 cities. Picking or typing a name such as `Europe/Helsinki`
  saves its POSIX rule; `PUT /api/v1/settings` accepts names too. Under the field the page names the cities that
  share the saved rule, so a rule no longer stands unexplained. Rules can still be typed directly.

## 1.6.0 (2026-12-21)

- Dependency updates: `embuild` 0.33.8, which drops `filetime`. `libc` stays at 0.2.191: 0.2.192 has no `flock`
  for ESP-IDF, so esp-idf-sys does not compile with it.

## 1.5.0 (2026-12-21)

- Pair displays from Politburo. A managed relay subscribes to `relay/R/command` and opens its ordinary pairing window
  for a `pair` command with the display's code: five minutes, one display, closed after three failed pairings, code
  on the OLED. It refuses a command while another window is open, without a set clock, after the command's expiry,
  when full or when its display records are locked, and ignores a repeat. `cancel_pair` closes only the window its
  own request opened; a code typed locally replaces Politburo's window.
- Report each window's progress on `relay/R/command/reported`, never retained: opened, failed with the count so far,
  enrolled with the display, closed, expired, cancelled or refused with the reason. The pending pairing submission
  names the request, and Politburo approves the display at once. The link lives in RAM: a display submitted after
  a restart waits under Pending in Politburo.
- The relay subscribes to commands after its required topics, and a refusal does not end the MQTT session. The
  managed status lists `features: ["remote-pairing"]` only once the broker has granted the subscription. With a
  Politburo older than 1.4.0 the broker refuses it, the relay prints why and works on without pairing from
  Politburo, and its status and submissions carry no new fields.

## 1.4.0 (2026-12-21)

- Report the relay's Wi-Fi IPv4 address in the managed status, so Politburo can link to this web interface. Update
  Politburo first: older versions refuse a status with the new field.
- Report the running build, the first four bytes of the image's ELF SHA-256 in hex, in the enrollment request and
  the managed status, and print it in the boot line. `./make_ota_image` prints the image's version and build.

## 1.3.0 (2026-12-21)

- Managed mode, first part: enrollment with Politburo over device HTTPS (pinned certificate, code shown on the OLED
  and the Overview page's Politburo panel), the managed broker session with the enrolled credentials and status
  record, local locks while managed and decommissioning. The OLED status screen marks a managed relay with
  `* MANAGED *`.
- Managed intake: central content from `relay/R/set` under a new local revision, acknowledged on `relay/R/reported`;
  the approved display list and names from `relay/R/displays`, with acceptance and refusals on
  `relay/R/config/reported`. Displays awaiting approval get no content or settings and are marked on the Displays
  page.
- Central settings from `relay/R/config`: time zone, hostname, NTP, OLED timeout, admin token hash, status interval
  and display defaults, with Wi-Fi changes on a 10-minute trial that reverts to the last working set. Local Wi-Fi
  repair through the recovery AP reports an override. Console lines about a display show its name.
- Managed relays check their accepted central revisions with Politburo once per run, hourly while fenced.
- Managed relays publish `relay/R/display/D/status` for approved displays: check-in, firmware, power, settings
  adoption evidence and central content stored and applied.
- Managed relays set the BLE managed settings flag for displays that announce feature 128, and offer
  Politburo's display package to displays without it even as another build of the same version.
- Firmware downloads (display package, relay image) wait for the broker session, or a minute after start, and for
  any other download or Politburo request; requests wait for downloads. At start they all overlapped and took free
  internal RAM to 7.7 KiB; in turn its low point is about 26 KiB.
- The main task stack is 32 KiB, and the relay record is boxed instead of copied on it at start: the previous 24 KiB
  had 132 bytes to spare, and a larger record overflowed it.
- Managed relays install the relay image Politburo's settings name, by digest, restart into it when no display is
  connected, and report it pending, running, rolled back or invalid.
- Managed relays fetch the display package Politburo's settings name, by digest over the device listener, verify
  it and offer it to approved displays; `relay/R/status` reports its state.
- Managed relays submit displays awaiting approval to Politburo, again after each broker reconnect, and remove a
  rejected one at its next check-in.
- Managed relays send their full backup to Politburo after changes, settled for a minute, skipping an archive
  Politburo already holds. The Overview's Politburo data (`GET /managed`) shows whether it holds the current one.
- Central settings use the shared protocol checks: the time-zone grammar, defaults completion and the BLE record
  size for every approved display's name.
- Relay hostnames and display names follow the shared rule: letters, digits, `-`, `_` and `.`, at most 31 bytes,
  with no leading, trailing or doubled dot. Displays on firmware from before this rule refuse a settings record
  whose name uses `_` or `.`.
- Enable TLS 1.3 in the relay's ESP-IDF build for outbound TLS. Existing standalone TLS 1.2 connections remain supported.
- mbedTLS allocates in PSRAM, keeping internal RAM for Wi-Fi, BLE and task stacks.
- Certificate validity dates are checked (`CONFIG_MBEDTLS_HAVE_TIME_DATE`). ESP-IDF ignored them before, so an
  expired broker certificate was accepted.
- MQTT over TLS waits for NTP instead of failing handshakes until the clock is set, and connects as soon as it is.
  The console says when MQTT connects and why a session ended, with the delay before the next attempt.
- Relay OTA accepts `https://` URLs: with `"pin"` the server certificate must match that SHA-256, without one it must
  chain to the firmware's CA bundle.
- Fast downloads (relay OTA, display packages) no longer exhaust internal RAM. At most 16 Wi-Fi receive buffers
  (was 32); the ESP-MQTT task stack and buffers live in PSRAM, with incoming publications handled on the broker thread;
  the OTA stack is 12 KiB (was 24 KiB) and the package fetch runs on a PSRAM stack. With MQTT connected, an OTA took
  free internal RAM down to 16 bytes, Wi-Fi dropped packets and task creation failed; once the relay panicked.
- I²C transactions wait up to 500 ms (was 60–80 ms), so an OLED write during a flash erase no longer times out and
  restarts the OLED.
- `RELAY_ERASE_NVS=1 ./flash` says on the console that it erases the BLE bonds and any replacement identity.
- Development `POST /api/v1/tls-probe` for the managed TLS trial: HTTPS requests with the server certificate pinned or
  captured in an mbedTLS verification callback, logging TLS version, cipher suite, fingerprint, timing and memory.
- Status reports the internal RAM low-water mark and largest free block, free and low-water PSRAM, and the unused
  stack of the ESP-MQTT task and the broker thread. The OTA and package fetch report their unused stack on the console.
- USER button: read it as active high, as wired on the board. It was inverted: any short press asked **FACTORY RESET?**,
  and a second press while the question showed confirmed it. The three-second recovery AP hold never worked.
- Recovery AP: hold USER three seconds again to leave it and rejoin Wi-Fi. The OLED says so. It still ends by itself
  after 15 minutes without a page request.

## 1.2.2 (2026-12-19)

- Guest Wi-Fi: the heading, label and scan instruction fields are no longer tinted or aligned as their colour and
  Align dropdowns are set; the dropdowns keep their colours and **Try** previews the result.
- Display settings from the relay. **Settings → Display defaults** sets Wi-Fi networks, admin token, power mode,
  check-in intervals, redraw, refresh hour, maintenance timeout, status line, sounds and stay-awake for every display;
  a display's own value for a field wins. Displays are told the fingerprint of their record in `Welcome` and fetch it
  before content and firmware. A display without a relay token keeps its own token: an empty one is never sent.
  Needs displays from the same change; older displays are unaffected.
- Display names: **Name** on a display gives it a name, shown in bold before its ID and sent to it as its hostname.
  The list shows whether each display holds the current settings and which fields it sets itself. **Use relay
  settings**, or the checkbox when saving the defaults, makes displays drop their own values at their next check-in.
- **Enter maintenance** on a display asks it to enter maintenance after its next check-in, once; **Cancel
  maintenance** withdraws the request. Press green on the display to check in at once. Needs displays from the same
  change.
- A display in maintenance shows a link to its page in the display list, `In maintenance at http://…/`, from its
  report as it gets an address until it leaves; a display that goes quiet loses the link after two check-in
  intervals. The console visit line names the page and a settings transfer. Needs displays from the same change.
- Full backups: the archive now also holds the display associations and the BLE bonds, so a restored relay keeps its
  displays. **Restore to replacement hardware** makes the new relay take over the original's device ID, MAC addresses
  and everything else, MQTT and keys included; displays carry on without enrolling again. A factory reset returns it
  to its own ID. Restore accepts archives up to 256 KiB. Archives from older firmware still restore.
- Admin and content tokens are stored as salted PBKDF2-HMAC-SHA256 hashes, from the next settings save on. Until
  then the plain tokens stay, so a rollback still reads the record.

- Displays' power state from the reordered `Hello`: the visit line reads `battery 3.98 V charging`, the display list
  in the API carries `power` and the Displays tab shows it. Needs displays from the same change.
- The web page shows only what the current access can use: without a token just the overview cards, with a
  content token or open content also the Content tab, and everything else only to an administrator. Locking away the
  open tab returns to Overview.
- *Fetch again* drops the held display firmware package before downloading, as a URL change already did, so PSRAM
  never holds two packages. Transfers in progress are cut at their next chunk.
- The console line for each display visit shows the battery voltage the display reported, as on the web page:
  `…, -60/-65 dBm good, battery 3.98 V: checked in, …`.
- A display turned away from firmware shows `firmware waits for another display` in its console visit line. A
  display resuming a transfer after a dropped link shows `resumed firmware … at … bytes`, with progress and rate for
  its part.
- Display firmware goes to one display at a time. Two transfers side by side crashed the BLE controller in ROM
  (`BLE assert rwble.c 513`, then the interrupt watchdog). Another display asking meanwhile is told nothing is on
  offer and asks again at its next check-in; a transfer stalled for 90 s (`FIRMWARE_TURN_S`, longer than a display
  keeps resuming) loses its turn and is refused (`Busy`) if it resumes beside a newer one.
- A time zone setting (`time_zone`, a POSIX TZ rule, with common cities offered on the settings page). Displays
  that announce local time get its current UTC offset in `Welcome`, daylight saving included. The relay evaluates
  the rule itself and refuses a malformed one.
- The OLED font moved to `hopaganda_render::bitmap`, shared with the displays' status line.
- The relay starts without a computer on its USB port, as from a charger. ESP-IDF's USB console fails every write
  while no host reads it, and Rust's `println!` panics on a failed write, so the first log line restarted the relay
  in a loop. The console macros and the `log` output now ignore write failures.
- The OLED shows the version and "starting..." first thing at boot, with the console the image was built for, so a
  start that stops later still shows on the board.
- A failed OLED start or write is retried every 5 s, after a minute every 60 s, with longer waits after switching
  the panel on (150 ms, then 100 ms after reset). The console logs the failure and the recovery.

## 1.0.0 (2026-12-19)

The first release of the standalone system: relay, displays and no central service. Developed as 0.2.0.

- Templates on the Content tab: plain text, Announcement, Guest Wi-Fi, Text and QR code, Information list, with a
  markup reference. The tab shows the frame the displays get, renderer warnings, and why content cannot be drawn.
  `GET /content/frame` serves it. MQTT `set/json` takes templates too. Rendering runs in a short-lived thread with
  its stack in PSRAM, because the compressor builds a 64 KiB buffer on the stack.
- Markup colours use the panel ink names `[black]`, `[red]`, `[yellow]`, `[blue]`, `[green]` (renderer
  `LAYOUT_REVISION` 4).
- The OLED no longer previews content; the Content tab's frame preview replaces it. A short USER press only wakes the
  OLED, and a new default flashes the LED briefly as before. `GET /content` drops `preview`, and the page its "OLED
  text" section.
- Display firmware over BLE: the relay downloads the display's `HGFW` package from a configured URL into PSRAM and,
  once *Update displays to this firmware* is ticked, offers it at check-ins to displays running an older version.
  Settings `display_firmware_url` and `display_firmware_offer`, `POST /displays/firmware/fetch`, `firmware` and
  per-display `update` in `GET /displays`.
  The Displays tab has the settings, the held package and a progress bar per display. The console logs the fetch,
  the offer, progress every 10 % with the rate, and the result.
- Builds: displays report the ELF SHA-256 of their running image, and the relay reads the package's from its first
  block. The console shows the first eight hex digits in each visit, offer and fetch line; the Displays tab shows them
  for each display and for the package. A transfer counts as installed when the display returns running that build.
- *Force* (development, setting `display_firmware_force`, stored only while on): the package goes to every display
  of its model running another build, whatever the versions, so test builds need no version bump. The display takes
  each build once and refuses one that failed its trial. Displays that report no build get the plain offer.
- The console names a check-in from a display in maintenance `maintenance` (link start reason 5).
- Every console line carries one time format: `(YYYY-MM-DD HH:MM:SS.sss)` in UTC, or `(up S.sss)` until the clock
  is set. Our lines get it from the crate's `println!`/`eprintln!`. ESP-IDF's log lines (log V2), the Wi-Fi
  libraries' and Rust `log` records are restamped by a print hook and a small logger that replaces `EspLogger`
  (it keeps ESP-IDF's per-tag levels). Lines from before the hook, at boot, show milliseconds since boot.
- The render thread's PSRAM stack is 256 KiB.
- Guest Wi-Fi: a colour dropdown left of the heading, the two labels and the scan instruction, which also tints
  those fields in the chosen colour, and an Align dropdown (left, center, right) right of the heading, which aligns
  the heading field too. Template revision 2 when any is set. The renderer puts the logo in the top-left corner with
  the heading below it and draws labels bold.
- The record digest covers the stored state bytes instead of the state decoded and encoded again. Before, a record
  written without a newly added settings field failed its digest, and the updated relay came up restricted and rolled
  back. The console now says why a record cannot be used.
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
