"use strict";

const el = (id) => document.getElementById(id);
const tokenKey = "hopaganda.accessToken";
// Preview of the E1002 frame the relay renders for displays: canonical six-colour indices.
const WIDTH = 800;
const HEIGHT = 480;
const PALETTE = [
  [255, 255, 255],
  [0, 0, 0],
  [200, 30, 30],
  [240, 208, 0],
  [30, 60, 180],
  [30, 140, 50],
];
const profileFields = {
  ssid: "Network name",
  password: "Password",
  username: "Enterprise username",
  identity: "Outer identity",
  server_domain: "Enterprise server domain",
  ca: "Enterprise CA certificate (PEM)",
  address: "IPv4 address",
  mask: "IPv4 mask",
  gateway: "Gateway",
  dns: "DNS server",
};
const savedSecrets = new Set(["username", "password", "ca", "identity", "content_token", "admin_token"]);
/** Display settings the relay hands its displays, as fields in the Display defaults panel. */
const displayFields = [
  "power_mode", "checkin_battery_s", "checkin_usb_s", "checkin_jitter_s", "min_redraw_s", "refresh_hour",
  "maintenance_idle_s", "status_line", "sounds", "stay_awake",
];
/** Display settings in words, for the local values a display reports. */
const DISPLAY_FIELD_NAMES = {
  profiles: "Wi-Fi", hostname: "hostname", admin_token: "admin token", power_mode: "power mode",
  checkin_battery_s: "battery check-in", checkin_usb_s: "USB check-in", checkin_jitter_s: "jitter",
  min_redraw_s: "minimum redraw", refresh_hour: "refresh hour", status_line: "status line",
  maintenance_idle_s: "maintenance timeout", stay_awake: "stay awake", sounds: "sounds",
};

let token = loadToken();
/** What the relay's last status said the presented token grants. */
let access = { admin: false, content: false };
/** The tabs and their addresses. */
const PATHS = { overview: "/", content: "/content", displays: "/displays", settings: "/settings", tools: "/maintenance" };
const tabAtAddress = () => Object.keys(PATHS).find((id) => PATHS[id] === location.pathname) ?? "overview";
let active = tabAtAddress();
/** Politburo manages the settings, but the Wi-Fi networks may be changed here. */
let wifiOnly = false;
/** Politburo's Wi-Fi as the relay last reported it, and whether to override it here. */
let wifiState = null;
let overriding = false;
let first = true;
let noticeTimer;
let typingTimer;

function loadToken() {
  try {
    return sessionStorage.getItem(tokenKey) ?? "";
  } catch {
    return "";
  }
}

function setToken(value) {
  token = value;
  try {
    if (token) sessionStorage.setItem(tokenKey, token);
    else sessionStorage.removeItem(tokenKey);
  } catch {
    // The token still works for the open page if browser storage is unavailable.
  }
}

function notify(message) {
  el("notice").textContent = message;
  clearTimeout(noticeTimer);
  noticeTimer = setTimeout(() => { el("notice").textContent = ""; }, 7000);
}

function handle(action) {
  return async (event) => {
    event?.preventDefault();
    try {
      await action();
    } catch (error) {
      notify(error.message);
    }
  };
}

async function api(path, method = "GET", body) {
  const headers = { "X-Hopaganda": "1", "Content-Type": "application/json" };
  if (token) headers.Authorization = "Bearer " + token;
  const response = await fetch("/api/v1/" + path, {
    method,
    headers,
    cache: "no-store",
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
  if (!response.ok) {
    const detail = await response.json().catch(() => ({}));
    throw new Error(detail.error || `Request failed (${response.status})`);
  }
  if (path === "backup") return response.blob();
  const frame = method === "GET" && (path === "content/frame" || path === "content/preview");
  return frame ? response.arrayBuffer() : response.json();
}

function addNetworkProfile(index) {
  const profile = el("network-profile").content.cloneNode(true);
  profile.querySelector("h2").textContent = `Wi-Fi ${index + 1}`;
  const basic = profile.querySelector('[data-fields="basic"]');
  const advanced = profile.querySelector('[data-fields="advanced"]');

  for (const [key, title] of Object.entries(profileFields)) {
    const label = document.createElement("label");
    const input = document.createElement(key === "ca" ? "textarea" : "input");
    label.textContent = title;
    input.id = index + key;
    if (key === "password") input.type = "password";
    label.append(input);
    (key === "ssid" || key === "password" ? basic : advanced).append(label);
  }

  el("networks").append(profile);
}

function readFields(keys, prefix = "") {
  const values = {};
  for (const key of keys) {
    const field = el(prefix + key);
    if (!field.value && savedSecrets.has(key)) continue;
    if (field.type === "checkbox") values[key] = field.checked;
    else if (field.type === "number") values[key] = Number(field.value);
    else values[key] = field.value;
  }
  return values;
}

function fillFields(values, prefix = "") {
  for (const [key, value] of Object.entries(values)) {
    const field = el(prefix + key);
    if (!field || typeof value === "object") continue;
    if (field.type === "checkbox") field.checked = value;
    else field.value = value;
  }
}

async function loadConfig() {
  const config = await api("settings");
  el("config").reset();
  fillFields(config);
  fillFields(config.mqtt);
  // zones.js names the zones; filling the field here does not fire its input event.
  if (typeof describeZone === "function") describeZone(el("time_zone"));
  config.profiles.forEach((value, index) => fillFields(value, String(index)));
  const display = config.display ?? {};
  for (const key of displayFields) {
    if (key in display) fillFields({ [key]: display[key] }, "d_");
  }
  (display.profiles ?? []).forEach((profile, index) => { el(`d_${index}ssid`).value = profile.ssid; });
  el("d_admin_token_state").textContent = display.admin_token
    ? "A token is set. Type a new one to replace it."
    : "None set: displays keep their own. 16–128 printable ASCII characters.";
  el("d_withdraw_row").hidden = !display.admin_token;
  // Resetting the form reset the choice as well.
  showWifiSource();
}

async function saveRadio() {
  const { enabled, restart } = await api("radio", "PUT", { enabled: el("radioEnabled").checked });
  notify(`LoRa is ${enabled ? "on" : "off"}.` + (restart ? " The relay is restarting." : ""));
}

const PAIR_TROUBLE = {
  wrong_code: "That code was wrong. The other relay shows a new one, three in all.",
  no_answer: "The other relay stopped answering. Try again with the code it shows now.",
  storage: "The pairing could not be stored.",
};
/** What was last heard of the LoRa pairing under way, and whether the radio is on. */
let pairing = null;
let radioOn = null;

/** How the link with another relay does, in words. */
function linkText(link, state) {
  if (!state) return "the radio is starting";
  const level = (value) => `${value[0]} dBm, SNR ${Math.round(value[1])} dB`;
  // The other end's reception can be older: it comes with the contact after it was measured.
  const late = (state.peer_heard_s_ago ?? 0) >= (state.last_s_ago ?? 0) + 60;
  const signal = (state.heard_dbm_db ? ` at ${level(state.heard_dbm_db)}` : "")
    + (state.peer_heard_dbm_db
      ? `, hears this relay at ${level(state.peer_heard_dbm_db)}${late ? ` (${ago(state.peer_heard_s_ago)})` : ""}` : "");
  if (state.asking) return "asking it now";
  if (state.last_s_ago == null) return state.failed ? "does not answer" : "not heard since this relay started";
  const heard = `heard ${ago(state.last_s_ago)}${signal}`;
  if (state.state === "no answer") return `does not answer now, ${heard}`;
  return state.state === "refused" ? `refused the last records, ${heard}` : heard;
}

/** The LoRa panel: what this relay is to others, and a pairing under way. */
async function loadRadio(status) {
  const { enabled } = await api("radio");
  const { links } = await api("radio-links");
  ({ pairing } = await api("radio-pairing"));
  if (enabled !== radioOn) {
    radioOn = enabled;
    el("radioEnabled").checked = enabled;
    el("radioDetails").open = !enabled && !links.length;
  }
  if (status) {
    const states = status.system.radio?.links ?? [];
    const stateOf = (link) => states.find((state) => state.peer === link.peer);
    const bridge = links.find((link) => link.role === "remote");
    const count = links.length === 1 ? "one relay" : `${links.length} relays`;
    el("loraState").textContent = !enabled ? "Off. LoRa connects a relay without a network through one that has it."
      : bridge ? `This is a remote relay: its content and settings come over LoRa from relay ${bridge.peer}, `
        + `${linkText(bridge, stateOf(bridge))}.`
      : links.length ? `This relay is the bridge: it connects ${count} over LoRa and can serve up to 8.`
      : "On, but not paired with another relay yet.";
    el("radioLinks").hidden = !links.length;
    el("radioLinks").replaceChildren(...links.map((link) => {
      const item = document.createElement("li");
      const remove = document.createElement("button");
      remove.type = "button";
      remove.textContent = "End pairing";
      remove.onclick = handle(async () => {
        if (!confirm(`End the LoRa pairing with relay ${link.peer}?`)) return;
        await api(`radio-links/${link.peer}`, "DELETE");
        await refresh();
      });
      const text = bridge ? `Paired with relay ${link.peer} ` : `Relay ${link.peer}: ${linkText(link, stateOf(link))} `;
      item.append(text, remove);
      return item;
    }));
  }
  const open = Boolean(pairing) && !["paired", "ended"].includes(pairing.state);
  const remote = links.some((link) => link.role === "remote");
  el("pairBridge").hidden = open || remote || !enabled;
  el("pairRemote").hidden = open || links.length > 0;
  el("pairStop").hidden = !open;
  el("pairHint").hidden = !(open && pairing.role === "bridge");
  const minutes = pairing ? `${Math.ceil(pairing.left_s / 60)} min left` : "";
  const found = pairing?.found ?? [];
  const text = {
    calling: found.length
      ? `Found ${found.length === 1 ? "a relay" : `${found.length} relays`} · ${minutes}`
      : `Calling. Now hold BOOT on the other relay · ${minutes}`,
    listening: `Listening for the other relay's call · ${minutes}`,
    code: `Type this code on the other relay's page · ${minutes}`,
    checking: "Checking the code.",
    paired: `Paired with relay ${pairing?.peer}.`
      + (pairing?.confirmed === false ? " It has not confirmed that. If its screen shows a new code, pair again." : ""),
    ended: "Pairing ended.",
  };
  const parts = pairing ? [PAIR_TROUBLE[pairing.trouble], text[pairing.state]].filter(Boolean) : [];
  el("pairState").hidden = !parts.length;
  el("pairState").textContent = parts.join(" ");
  el("pairOwnCode").hidden = !pairing?.code;
  el("pairOwnCode").textContent = pairing?.code ?? "";
  el("pairForm").hidden = !(pairing?.state === "calling" && found.length);
  const chosen = el("pairRelay").value;
  const known = [...el("pairRelay").options].map((option) => option.value);
  if (known.join() !== found.map((relay) => relay.relay).join()) {
    el("pairRelay").replaceChildren(
      ...found.map((relay) => new Option(`${relay.relay}, ${relay.rssi_dbm} dBm`, relay.relay)));
    if (found.some((relay) => relay.relay === chosen)) el("pairRelay").value = chosen;
  }
}

/** A table cell or other element with text and, below it, smaller text. */
function cell(text, detail, kind = "td") {
  const node = document.createElement(kind);
  node.append(text);
  if (detail) node.append(Object.assign(document.createElement("small"), { textContent: detail }));
  return node;
}

function displayRow(display) {
  const row = document.createElement("tr");
  const { seen } = display;
  const age = seen?.ago_s ?? (seen?.utc ? Math.max(0, Math.round(Date.now() / 1000 - seen.utc)) : null);
  const content = display.approved === false ? "Awaits approval"
    : !seen ? "Unknown" : seen.applied_current ? "Up to date" : seen.stored_current ? "Refreshing" : "Pending";
  const volts = seen?.battery_mv != null ? `${(seen.battery_mv / 1000).toFixed(2)} V` : "";
  const [power, since] = powerState(seen);
  row.append(
    cell(display.name || display.id, display.name ? `${display.id} · ${display.model}` : display.model, "th"),
    cell(content),
    cell(age == null ? "Not since the relay started" : ago(age), seen?.rssi_dbm != null ? `${seen.rssi_dbm} dBm` : ""),
    cell(power || "Unknown", [volts, since].filter(Boolean).join(" · ")),
    cell(display.firmware, display.build ? `Build ${shortBuild(display.build)}` : ""),
  );
  return row;
}

function relayBlock(relay, facts, address) {
  const block = document.createElement("section");
  const title = document.createElement("h3");
  title.append(relay.hostname || relay.relay);
  const line = document.createElement("p");
  line.className = "hint";
  line.append([relay.hostname && relay.relay, `${relay.firmware ?? "firmware unknown"}`,
    relay.build && `build ${shortBuild(relay.build)}`, ...facts].filter(Boolean).join(" · "));
  if (address) {
    line.append(" · ", Object.assign(document.createElement("a"), { href: `http://${address}/`, textContent: address }));
  }
  block.append(title, line);
  if (!relay.displays?.length) {
    block.append(cell(relay.displays ? "No displays." : "Its displays are not known yet.", "", "p"));
    return block;
  }
  const scroll = Object.assign(document.createElement("div"), { className: "table-scroll", tabIndex: 0 });
  const table = Object.assign(document.createElement("table"), { className: "fleet" });
  const head = document.createElement("tr");
  head.append(...["Display", "Content", "Last check-in", "Power", "Firmware"].map((name) => cell(name, "", "th")));
  table.append(head, ...relay.displays.map(displayRow));
  scroll.append(table);
  block.append(scroll);
  return block;
}

/** This relay and those behind it, each with its displays. */
async function loadFleet(status) {
  const { own, remotes } = await api("fleet");
  const links = status.system.radio?.links ?? [];
  el("fleet").replaceChildren(relayBlock(own, ["this relay"]), ...remotes.map((relay) => {
    const link = links.find((other) => other.peer === relay.relay);
    return relayBlock(relay, [`over LoRa, ${linkText(null, link)}`, relay.standing], relay.address);
  }));
}

/** Politburo owns the settings of a relay it manages. Show them, but do not offer what the relay would refuse. */
function showLocks(status) {
  const { locked } = status;
  if (status.wifi?.source !== wifiState?.source) {
    overriding = status.wifi?.source === "override";
    // The relay changed networks while the page was open.
    if (wifiState && active === "settings") loadConfig().catch(() => {});
  }
  wifiState = status.wifi;
  showWifiSource();
  const wifi = status.wifi_open || overriding;
  wifiOnly = locked && wifi;
  el("otherFields").disabled = locked;
  el("wifiFields").disabled = locked && !wifi;
  el("saveSettings").disabled = locked && !wifi;
  el("settingsLocked").hidden = !locked;
  el("settingsLocked").textContent = "Politburo manages these settings. Change them there. "
    + (status.wifi_open ? "Only the Wi-Fi networks can be changed here." : "Only its Wi-Fi networks can be overridden here.");
  el("contentLocked").hidden = !locked;
  for (const id of ["publish", "remove", "blank", "welcome", "saveWelcome"]) el(id).disabled = locked;
  for (const field of el("packageForm").elements) field.disabled = locked;
  if (!locked) el("packageForce").disabled = !el("packageOffer").checked;
}

/** Whose Wi-Fi networks the relay uses, and what choosing the other means. */
function showWifiSource() {
  el("wifiSource").hidden = !wifiState;
  if (!wifiState) return;
  const { source, trial, failed } = wifiState;
  const active = source === "override";
  el("wifiCentral").checked = !overriding;
  el("wifiOverride").checked = overriding;
  el("wifiCentral").disabled = active;
  let note = "Choose Local override if the relay needs other networks to reach Politburo.";
  if (active && trial) {
    note = "The override is on trial. If the relay does not reach Politburo within 10 minutes of starting, it goes back to "
      + "the networks before it.";
  } else if (active) {
    note = "The relay uses the networks set here. They stay until Politburo sends settings: save this relay's settings "
      + "there to end the override.";
  } else if (overriding) {
    note = "Saving restarts the relay. If it does not reach Politburo within 10 minutes, it goes back to the networks it "
      + "has now. The next settings from Politburo end the override.";
  } else if (failed) {
    note = "The last local override did not reach Politburo within 10 minutes, so the relay went back to these networks.";
  } else if (source === "reverted") {
    note = "The newest networks from Politburo did not reach it within 10 minutes, so the relay went back to these.";
  } else if (trial) {
    note = "These networks are on trial. If the relay does not reach Politburo within 10 minutes of starting, it goes back "
      + "to the ones before them.";
  }
  el("wifiSourceNote").textContent = note;
}

/** Choose between Politburo's networks and an override. Nothing changes before saving. */
async function chooseWifi(override) {
  overriding = override;
  // Going back drops what was typed.
  if (!override) await loadConfig();
  await refresh();
}

async function startPairing(role) {
  if (role === "remote" && !confirm("Is a LoRa antenna attached to this relay? Sending without one can damage it.")) return;
  await api("radio-pairing", "POST", { role });
  await loadRadio();
}

async function enterPairCode() {
  await api("radio-pairing", "PUT", { relay: el("pairRelay").value, code: el("pairCode").value });
  el("pairCode").value = "";
  await loadRadio();
}

/** The Display defaults panel as a settings change. */
function readDisplayDefaults() {
  const display = readFields(displayFields, "d_");
  display.profiles = [0, 1, 2]
    .map((index) => {
      const profile = { ssid: el(`d_${index}ssid`).value };
      if (el(`d_${index}password`).value) profile.password = el(`d_${index}password`).value;
      return profile;
    })
    .filter((profile) => profile.ssid);
  if (el("d_withdraw_token").checked) display.admin_token = null;
  else if (el("d_admin_token").value) display.admin_token = el("d_admin_token").value;
  return display;
}

async function saveConfig() {
  const config = readFields(["hostname", "ntp", "time_zone", "oled_timeout", "content_enabled", "admin_token", "content_token"]);
  config.profiles = [0, 1, 2]
    .map((index) => readFields(Object.keys(profileFields), String(index)))
    .filter((profile) => profile.ssid);
  if (wifiOnly) {
    const { restart } = await api(wifiState ? "wifi-override" : "settings", "PUT", { profiles: config.profiles });
    notify(restart ? "Saved. The relay restarts on these networks, perhaps at another address." : "Nothing changed.");
    return;
  }
  config.mqtt = readFields(["uri", "username", "password", "root", "ca", "allow_plaintext"]);
  config.display = readDisplayDefaults();
  const resetAll = el("d_reset_all").checked;
  if (resetAll && !confirm("Every display drops its own settings at its next check-in. Continue?")) return;

  if (config.profiles.length && !config.admin_token && !token) {
    if (!confirm("Without an admin token, settings will require the physical recovery AP. Continue?")) return;
  }
  const result = await api("settings", "PUT", config);
  if (config.admin_token) setToken(config.admin_token);
  if (resetAll) await api("displays/reset-settings", "POST");
  el("config").reset();
  const told = resetAll ? " Every display drops its own values at its next check-in." : "";
  notify((result.restart ? "Saved. Reconnect at the new address." : "Settings saved.") + told);
  if (!result.restart) await loadConfig();
}

// Template forms: build `values` from the inputs and fill the inputs from saved values.
const optional = (id) => el(id).value.trim() || undefined;
const INKS = ["black", "red", "yellow", "blue", "green"];
const WIFI_COLORS = ["heading_color", "label_color", "scan_color"];
/** Everything that makes a Guest Wi-Fi template revision 2. */
const WIFI_STYLE = [...WIFI_COLORS, "heading_align"];

// Screen stand-ins for the panel inks; yellow darker than the panel's, to stay readable on a white page.
const INK_CSS = { black: "#111", red: "#c4262e", yellow: "#b38a00", blue: "#1f4bc4", green: "#1f8a3c" };

/** Colour dropdowns: the template default first, then the panel inks, each option in its own colour. */
function fillInkOptions() {
  for (const select of document.querySelectorAll("select.ink")) {
    const inks = INKS.map((ink) => [ink, ink === "yellow" ? "Yellow (faint)" : ink[0].toUpperCase() + ink.slice(1)]);
    const options = [["", `Default (${select.dataset.default})`], ...inks].map(([value, text]) => {
      const option = new Option(text, value);
      option.style.color = INK_CSS[value || select.dataset.default];
      return option;
    });
    select.replaceChildren(...options);
    select.addEventListener("change", paintInks);
  }
  paintInks();
}

/** Show each chosen colour on its dropdown. The text fields stay plain: the preview shows the result. */
function paintInks() {
  for (const select of document.querySelectorAll("select.ink")) {
    select.style.color = INK_CSS[select.value || select.dataset.default];
  }
}
const templates = {
  1: {
    values: () => ({ text: el("message").value }),
    fill: (v) => (el("message").value = v.text),
  },
  2: {
    values: () => ({ title: el("t2_title").value, body: el("t2_body").value, footer: optional("t2_footer") }),
    fill: (v) => {
      el("t2_title").value = v.title;
      el("t2_body").value = v.body;
      el("t2_footer").value = v.footer ?? "";
    },
  },
  3: {
    values: () => ({
      ssid: el("t3_ssid").value,
      passphrase: el("t3_passphrase").value,
      heading: optional("t3_heading"),
      network_label: optional("t3_network_label"),
      password_label: optional("t3_password_label"),
      scan_instruction: optional("t3_scan_instruction"),
      show_logo: el("t3_show_logo").checked,
      ...Object.fromEntries(WIFI_STYLE.map((key) => [key, el(`t3_${key}`).value || undefined])),
    }),
    fill: (v) => {
      for (const key of ["ssid", "passphrase", "heading", "network_label", "password_label", "scan_instruction"]) {
        el(`t3_${key}`).value = v[key] ?? "";
      }
      el("t3_show_logo").checked = v.show_logo;
      for (const key of WIFI_STYLE) el(`t3_${key}`).value = v[key] ?? "";
      paintInks();
    },
  },
  4: {
    values: () => ({ body: el("t4_body").value, qr_text: el("t4_qr_text").value }),
    fill: (v) => {
      el("t4_body").value = v.body;
      el("t4_qr_text").value = v.qr_text;
    },
  },
  5: {
    values: () => ({
      title: el("t5_title").value,
      pairs: el("t5_pairs")
        .value.split("\n")
        .filter((line) => line.trim())
        .map((line) => {
          const at = line.indexOf("=");
          return at < 0 ? [line.trim(), ""] : [line.slice(0, at).trim(), line.slice(at + 1).trim()];
        }),
    }),
    fill: (v) => {
      el("t5_title").value = v.title;
      el("t5_pairs").value = v.pairs.map(([label, value]) => `${label} = ${value}`).join("\n");
    },
  },
};

function showTemplate() {
  for (const part of document.querySelectorAll("[data-template]")) {
    part.hidden = part.dataset.template !== el("template").value;
  }
}

function editor() {
  const id = Number(el("template").value);
  const values = templates[id].values();
  // Guest Wi-Fi with a colour is template revision 2; everything else is revision 1.
  const revision = id === 3 && WIFI_STYLE.some((key) => values[key]) ? 2 : 1;
  return { template_id: id, template_revision: revision, values };
}

async function measure() {
  try {
    const size = await api("content/size", "POST", editor());
    const warning = size.bytes > size.radio_target ? " · Above the future radio target" : "";
    el("size").textContent = `${size.bytes} / 4096 bytes${warning}`;
  } catch (error) {
    el("size").textContent = error.message;
  }
}

/** Inflate a zlib stream in the browser and paint it. Displays verify the frame themselves; this is only a preview. */
async function drawFrame(canvas, bytes) {
  const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream("deflate"));
  const pixels = new Uint8Array(await new Response(stream).arrayBuffer());
  if (pixels.length !== (WIDTH * HEIGHT) / 2) throw new Error("Unexpected frame size");
  const context = canvas.getContext("2d");
  const image = context.createImageData(WIDTH, HEIGHT);
  pixels.forEach((byte, i) => {
    for (const [offset, index] of [[0, byte >> 4], [1, byte & 15]]) {
      image.data.set([...(PALETTE[index] ?? [255, 0, 255]), 255], (i * 2 + offset) * 4);
    }
  });
  context.putImageData(image, 0, 0);
}

let frameLoad = 0;

/** Follow the relay's rendering of the saved content: it renders within a second or two of a change. */
async function loadFrame(rendering) {
  const load = ++frameLoad;
  const canvas = el("frame");
  for (let attempt = 0; attempt < 12 && rendering.state === "pending"; attempt++) {
    el("frameState").textContent = "Rendering…";
    await new Promise((resolve) => setTimeout(resolve, 750));
    if (load !== frameLoad) return;
    rendering = (await api("content")).rendering;
  }
  showWarnings(rendering.warnings);
  if (rendering.state === "ready") {
    await drawFrame(canvas, await api("content/frame"));
    if (load !== frameLoad) return;
    canvas.hidden = false;
    el("frameState").textContent = `As the displays will show revision ${rendering.revision}.`;
    return;
  }
  canvas.hidden = true;
  el("frameState").textContent =
    rendering.state === "failed"
      ? `The displays cannot show this: ${rendering.error}`
      : "Not rendered yet. The relay renders only while its BLE service runs.";
}

function showWarnings(list) {
  const warnings = el("frameWarnings");
  warnings.replaceChildren(...(list ?? []).map((text) => Object.assign(document.createElement("li"), { textContent: text })));
  warnings.hidden = !list?.length;
}

/** Render the editor's content on the relay without saving it, and draw it in place of the saved frame. */
async function previewEdits() {
  const load = ++frameLoad;
  el("frameState").textContent = "Rendering preview…";
  const result = await api("content/preview", "POST", editor());
  if (load !== frameLoad) return;
  showWarnings(result.warnings);
  if (result.state !== "ready") {
    el("frame").hidden = true;
    el("frameState").textContent = `The displays could not show this: ${result.error}`;
    return;
  }
  await drawFrame(el("frame"), await api("content/preview"));
  if (load !== frameLoad) return;
  el("frame").hidden = false;
  el("frameState").textContent = `Preview of unsaved edits, ${result.bytes} bytes compressed. Nothing was sent.`;
}

async function loadContent() {
  const content = await api("content");
  loadFrame(content.rendering).catch((error) => (el("frameState").textContent = error.message));
  if (content.template) {
    el("template").value = String(content.template.template_id);
    templates[content.template.template_id]?.fill(content.template.values);
  }
  showTemplate();
  // The welcome text is a relay setting: only administrators read or change it.
  el("welcome").value = access.admin ? await api("settings").then((settings) => settings.welcome).catch(() => "") : "";
  await measure();
}

/** Open a tab. Its address goes into the history unless it stays or is there already. */
async function show(id, address = true) {
  active = id;
  if (address && location.pathname !== PATHS[id]) history.pushState(null, "", PATHS[id]);
  for (const section of document.querySelectorAll("main > section")) {
    section.hidden = section.id !== id;
  }
  for (const button of document.querySelectorAll("[data-tab]")) {
    if (button.dataset.tab === id) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  }
  if (id === "settings") await loadConfig();
  if (id === "content") await loadContent();
  if (id === "overview") await refresh();
  if (id === "displays") await loadDisplays();
}

/** A device's UTC seconds in the browser's time zone, with the offset from this computer when it is notable. */
function clockText(utc) {
  const skew = Math.round(utc - Date.now() / 1000);
  const text = new Date(utc * 1000).toLocaleString(undefined, { dateStyle: "short", timeStyle: "medium" });
  return Math.abs(skew) >= 5 ? `${text} (${skew > 0 ? "+" : ""}${skew} s)` : text;
}

/** When something happened that the relay noted at uptime `at`. Works for events from before it knew the time. */
function eventTime(at, { utc, uptime_s: uptime }) {
  if (!utc) return `${ago(uptime - at)}`;
  return new Date((utc - uptime + at) * 1000).toLocaleString(undefined, { dateStyle: "short", timeStyle: "medium" });
}

function ago(seconds) {
  return `${lasting(seconds)} ago`;
}

/** How long, in one unit: "40 s", "12 min", "31 h" or "23 days". */
function lasting(seconds) {
  if (seconds < 90) return `${seconds} s`;
  if (seconds < 5400) return `${Math.round(seconds / 60)} min`;
  if (seconds < 172800) return `${Math.round(seconds / 3600)} h`;
  return `${Math.floor(seconds / 86400)} days`;
}

/** A moment in the browser's time zone, such as "30 Nov 2026, 18:37". */
function moment(utc) {
  return new Date(utc * 1000).toLocaleString(undefined, { dateStyle: "medium", timeStyle: "short" });
}

/** A display's power as text and since when it is so, for displays that tell. */
function powerState(seen) {
  const power = POWER[seen?.power];
  if (!power) return ["", ""];
  const { battery_since: since, full } = seen;
  if (seen.power === "battery") {
    const long = since && Math.max(0, Math.round(Date.now() / 1000 - since));
    return [since ? `${power} for ${lasting(long)}` : power,
      [since && `since ${moment(since)}`, full && `last full ${moment(full)}`].filter(Boolean).join(", ")];
  }
  if (!full) return [power, ""];
  return [power, seen.power === "charged" ? `full since ${moment(full)}` : `last full ${moment(full)}`];
}

/** A display's power state, as the display list names it. */
const POWER = {
  battery: "on battery",
  charging: "charging",
  charged: "charged",
  external: "external power, not charging",
};

/** Delivery of the relay's content to one display, as far as its check-ins have told. */
function frameState(seen) {
  if (!seen) return "Content: unknown until the next check-in.";
  const revision = (value) => (value == null ? "none" : `revision ${value}`);
  if (seen.applied_current) return `Content: showing the current content (${revision(seen.applied)}).`;
  if (seen.stored_current) return `Content: stored ${revision(seen.stored)}, panel refresh pending.`;
  return `Content: holds ${revision(seen.stored)}, shows ${revision(seen.applied)}. New content goes out at the next check-in.`;
}

/** Both directions of the radio link: the display as the relay hears it, and the relay as the display hears it. */
function signal(seen) {
  const parts = [seen.rssi_dbm != null && `${seen.rssi_dbm} dBm at relay`,
    seen.relay_rssi_dbm != null && `${seen.relay_rssi_dbm} dBm at display`].filter(Boolean);
  return parts.length ? `signal ${parts.join(", ")}` : null;
}

/** A build identity as consoles print it: the first eight hex digits of the ELF SHA-256. */
const shortBuild = (build) => (build ? build.slice(0, 8) : null);

/** A version with its build, when known. */
const versionBuild = (version, build) => (build ? `${version} (build ${shortBuild(build)})` : version);

/** A display's firmware transfer: a progress bar while it runs, then a line on how it ended. */
function updateState(update) {
  const box = document.createElement("div");
  const text = document.createElement("p");
  text.className = "hint";
  const kb = (bytes) => (bytes / 1000).toFixed(0);
  const percent = Math.floor((update.done * 100) / Math.max(update.total, 1));
  if (update.installed) {
    text.textContent = `Firmware updated to ${versionBuild(update.version, update.build)}.`;
  } else if (update.done >= update.total) {
    text.textContent = `Firmware ${versionBuild(update.version, update.build)} transferred in ${update.seconds} s. The display installs it, restarts and confirms at its next check-in.`;
  } else {
    const rate = update.done / Math.max(update.seconds, 1) / 1000;
    const stalled = update.ago_s > 30;
    text.textContent = `Firmware ${update.version}: ${percent}% · ${kb(update.done)} of ${kb(update.total)} kB · ${rate.toFixed(1)} kB/s`
      + (stalled ? ` · stopped ${ago(update.ago_s)}; it starts again at the next check-in` : "");
    const bar = document.createElement("progress");
    bar.max = update.total;
    bar.value = update.done;
    box.append(bar);
  }
  box.prepend(text);
  return box;
}

function displayPanel(display) {
  const panel = document.createElement("article");
  const title = document.createElement("h2");
  const facts = document.createElement("p");
  const row = document.createElement("div");
  panel.className = "panel";
  if (display.name) {
    const name = document.createElement("strong");
    name.textContent = display.name;
    title.append(name, " · ");
  }
  title.append(`${display.id} · ${display.model}`);
  const seen = display.seen
    ? [`Checked in ${ago(display.seen.ago_s)} (${display.seen.start})`, signal(display.seen),
      [display.seen.battery_mv != null && `${(display.seen.battery_mv / 1000).toFixed(2)} V`,
        ...powerState(display.seen)].filter(Boolean).join(", ")]
    : ["Not seen since the relay started"];
  const firmware = `firmware ${versionBuild(display.firmware, display.seen?.build)}`;
  facts.textContent = [`${display.width}×${display.height}`, firmware, ...seen].filter(Boolean).join(" · ");
  if (display.seen?.build) facts.title = `Build (ELF SHA-256) ${display.seen.build}`;
  const delivery = document.createElement("p");
  delivery.className = "hint";
  delivery.textContent = display.approved === false
    ? "Awaiting approval in Politburo: no content or settings until then."
    : frameState(display.seen);
  row.className = "row";
  if (display.removing) {
    const note = document.createElement("small");
    note.textContent = "Removal waits for the display's next check-in.";
    row.append(note);
  } else {
    const remove = document.createElement("button");
    remove.type = "button";
    remove.textContent = "Remove";
    remove.onclick = handle(async () => {
      if (!confirm(`Remove ${display.id}? It forgets this relay at its next check-in.`)) return;
      await api(`displays/${display.id}`, "DELETE");
      await loadDisplays();
    });
    row.append(remove);
  }
  const forget = document.createElement("button");
  forget.type = "button";
  forget.textContent = "Forget now";
  forget.onclick = handle(async () => {
    if (!confirm(`Forget ${display.id} at once? The display keeps its pairing until it is reset.`)) return;
    await api(`displays/${display.id}/forget`, "POST");
    await loadDisplays();
  });
  row.append(forget);
  const rename = document.createElement("button");
  rename.type = "button";
  rename.textContent = display.name ? "Rename" : "Name";
  rename.onclick = handle(async () => {
    const name = prompt("Name, also the display's hostname: letters, digits, '-', '_' and '.', at most 31", display.name);
    if (name === null) return;
    await api(`displays/${display.id}`, "PUT", { name: name.trim() });
    await loadDisplays();
  });
  row.prepend(rename);
  const settings = document.createElement("p");
  settings.className = "hint";
  settings.textContent = settingsState(display.settings);
  if (display.settings && !display.settings.reset_pending) {
    const reset = document.createElement("button");
    reset.type = "button";
    reset.textContent = "Use relay settings";
    reset.title = "The display drops its own values and inherits every field at its next check-in";
    reset.onclick = handle(async () => {
      if (!confirm(`Make ${display.name || display.id} drop its own settings at its next check-in?`)) return;
      await api(`displays/${display.id}/reset-settings`, "POST");
      await loadDisplays();
    });
    row.prepend(reset);
  }
  if (display.settings) {
    // A request the display takes at its next check-in; green on the display checks in at once.
    const enter = document.createElement("button");
    enter.type = "button";
    enter.textContent = display.maintenance_requested ? "Cancel maintenance" : "Enter maintenance";
    enter.title = "The display enters maintenance after its next check-in. Press green on it to check in now.";
    enter.onclick = handle(async () => {
      await api(`displays/${display.id}/maintenance`, display.maintenance_requested ? "DELETE" : "POST");
      await loadDisplays();
    });
    row.prepend(enter);
  }
  panel.append(title, facts);
  if (display.maintenance_requested) {
    const line = document.createElement("p");
    line.textContent = "Enters maintenance at its next check-in. Press green on the display to check in now.";
    panel.append(line);
  }
  if (display.maintenance) {
    // Only an http:// address on the local network comes from the relay; the page itself is the display's.
    const line = document.createElement("p");
    const link = document.createElement("a");
    link.href = display.maintenance.url;
    link.target = "_blank";
    link.rel = "noopener";
    link.textContent = display.maintenance.url;
    line.append("In maintenance at ", link, ` · reported ${ago(display.maintenance.ago_s)}`);
    panel.append(line);
  }
  panel.append(delivery, settings);
  if (display.update) panel.append(updateState(display.update));
  panel.append(row);
  return panel;
}

/** Whether a display holds the relay's settings, and which fields it sets itself. */
function settingsState(settings) {
  if (!settings) return "Settings: its firmware does not take settings from the relay.";
  if (!settings.reported) return "Settings: not reported since the relay started.";
  const parts = [settings.current ? "Settings: current" : "Settings: update pending"];
  if (settings.local.length) parts.push(`own values: ${settings.local.map((f) => DISPLAY_FIELD_NAMES[f] ?? f).join(", ")}`);
  else parts.push("all inherited");
  if (settings.reset_pending) parts.push("told to drop its own values at its next check-in");
  return parts.join(" · ");
}

async function loadDisplays() {
  const state = await api("displays");
  const open = state.enrollment;
  el("cancelEnroll").hidden = !open;
  el("enrollState").textContent = state.locked
    ? "The display record is unreadable. Enrollment is disabled. Check the USB console."
    : open
      ? `Waiting for the display · ${Math.ceil(open.seconds_left / 60)} min left${open.paired ? " · paired" : ""}`
      : `${state.displays.length} of ${state.limit} displays bound.`;
  el("rendered").textContent = state.rendered
    ? `Content for displays: revision ${state.rendered.revision}, ${(state.rendered.bytes / 1024).toFixed(1)} KiB compressed.`
    : "Content for displays: not rendered yet.";
  showPackage(state.firmware);
  el("displayList").replaceChildren(...state.displays.map(displayPanel));
  el("displaysEmpty").hidden = state.displays.length > 0;
}

let packageEdited = false;

/** The display firmware package the relay holds, and its settings unless they are being edited. */
function showPackage(firmware) {
  if (!packageEdited) {
    el("packageUrl").value = firmware.url;
    el("packageOffer").checked = firmware.offer;
    el("packageForce").checked = firmware.force;
  }
  el("packageForce").disabled = !el("packageOffer").checked;
  const p = firmware.package;
  const mib = (bytes) => (bytes / 1048576).toFixed(2);
  const offered = !firmware.offer
    ? "Not offered: tick Update displays to start."
    : firmware.force && p?.build
      ? "Forced: every display not running this build installs it at its next check-in."
      : "Displays running an older version install it at their next check-in.";
  el("packageState").textContent = !firmware.room
    ? "This relay cannot hold display firmware yet: its flash has the layout from before 2.0.0. Flash it over USB once."
    : p
    ? `Holding ${p.model} firmware ${versionBuild(p.version, p.build)}: ${mib(p.bytes)} MiB package for a ${mib(p.image_bytes)} MiB image${p.ago_s === null ? "" : `, fetched ${ago(p.ago_s)}`}. `
      + offered
      + (firmware.offer && firmware.force && !p.build ? " The package names no build, so Force has no effect." : "")
    : firmware.error
      ? `Fetch failed: ${firmware.error}. The relay tries again in ten minutes, or use Fetch again.`
      : firmware.url
        ? "Fetching when the network is up…"
        : "No package URL set.";
}

async function savePackage() {
  await api("settings", "PUT", {
    display_firmware_url: el("packageUrl").value.trim(),
    display_firmware_offer: el("packageOffer").checked,
    display_firmware_force: el("packageOffer").checked && el("packageForce").checked,
  });
  packageEdited = false;
  notify("Display firmware settings saved");
  await loadDisplays();
}

function badge(id, state, text) {
  const node = el(id);
  node.dataset.state = state;
  node.textContent = text;
}

/** Reflect relay state and access in the masthead. `status` is undefined when the relay stops answering. */
function showSession(status) {
  if (!status) {
    badge("modeBadge", "off", "Offline");
    return;
  }
  const system = status.system ?? {};
  if (system.ota === 1) badge("modeBadge", "busy", "Updating");
  else if (system.pending) badge("modeBadge", "busy", "Confirming update");
  else if (system.restricted) badge("modeBadge", "warn", "Storage error · read-only");
  else if (status.maintenance) badge("modeBadge", "warn", "Setup network");
  else if (!system.wifi) badge("modeBadge", "warn", "Reconnecting");
  else badge("modeBadge", "on", system.mqtt ? "Online · MQTT" : "Online");

  if (token && !status.token_valid) {
    setToken("");
    notify("Access token not accepted");
  }
  const open = status.admin && !status.admin_required;
  if (open) badge("accessBadge", "warn", "Admin · no token set");
  else if (status.admin) badge("accessBadge", "on", "Admin");
  else if (status.editor && token) badge("accessBadge", "on", "Content editor");
  else if (status.editor) badge("accessBadge", "warn", "Content · no token set");
  else badge("accessBadge", "off", "Locked");
  // An open setup network needs no login; otherwise offer Unlock or Lock to match the real access.
  const unlocked = Boolean(token);
  el("login").hidden = open;
  el("token").hidden = unlocked;
  el("unlock").hidden = unlocked;
  el("lock").hidden = !unlocked;
  // Content routes take either token while content editing is on; an administrator always reaches them.
  access = { admin: Boolean(status.admin), content: Boolean(status.admin || status.editor) };
  showAccess();
}

/** Which relay this is, by its hostname when it has one: on every tab, above Overview and in the browser's tab. */
function showName({ hostname, device, firmware, system }) {
  el("device").textContent = [`${hostname || "RELAY"} · ${device}`, `v${firmware}`, system.slot].filter(Boolean).join(" / ");
  el("relayName").textContent = hostname || "Relay overview";
  document.title = `${hostname || device} · Hopaganda Relay`;
}

/** Show only the tabs and panels the current access can use. A locked tab gives way to Overview, but
 * keeps its address, so that unlocking or a reload returns to it. */
function showAccess() {
  for (const node of document.querySelectorAll("[data-access]")) node.hidden = !access[node.dataset.access];
  const tab = document.querySelector(`[data-tab="${active}"]`);
  if (tab?.hidden) show("overview", false).catch(() => {});
}

async function refresh() {
  let status;
  try {
    status = await api("status");
  } catch (error) {
    showSession();
    throw error;
  }
  showSession(status);
  showName(status);
  showLocks(status);
  if (active !== "overview") return;
  const system = status.system;
  el("cards").replaceChildren();

  const metrics = {
    Network: status.maintenance ? "Setup AP" : system.wifi ? "Connected" : "Reconnecting",
    Mode: status.mode ? status.mode[0].toUpperCase() + status.mode.slice(1) : "Standalone",
    Address: system.ip,
    MQTT: system.mqtt ? "Online" : "Offline",
    "Last revision": status.revision,
    Uptime: `${Math.floor(status.uptime_s / 60)} min`,
    Time: status.utc ? clockText(status.utc) : "Not set",
    OLED: system.oled ? "Ready" : "Unavailable",
    Displays: system.ble ? `${status.displays} bound · ${system.ble_links} linked` : `${status.displays} · BLE off`,
    Update: system.ota < 0 ? "Failed" : system.ota ? "Downloading" : "Idle",
  };

  for (const [name, metric] of Object.entries(metrics)) {
    const card = document.createElement("article");
    const label = document.createElement("small");
    const value = document.createElement("strong");
    card.className = "panel";
    label.textContent = name;
    value.textContent = metric;
    card.append(label, value);
    el("cards").append(card);
  }
  if (system.restricted) {
    notify("Storage error. The relay is read-only. Check the USB console.");
    return;
  }
  if (first) {
    first = false;
    if (status.maintenance && !status.admin_required) await show("settings");
  }
  if (status.admin) {
    await loadFleet(status);
    await loadManaged(status);
    await loadRadio(status);
    const events = await api("events");
    el("events").textContent = events.reverse().map(([at, text]) => `${eventTime(at, status)}  ${text}`).join("\n");
  }
}

const ENROLL_STEPS = {
  requesting: "Contacting Politburo",
  pending: "Waiting for approval. Compare this code with the one Politburo shows before approving.",
  approved: "Approved. Collecting the credentials.",
  testing: "Approved. Testing the broker connection.",
  confirming: "Approved. Confirming with Politburo.",
};

/** The relay's standing with Politburo, its enrollment and the matching controls. */
async function loadManaged(status) {
  const managed = await api("managed");
  const attempt = managed.enrollment;
  const running = attempt && attempt.step !== "failed";
  const state = {
    standalone: "Standalone: managed locally.",
    pending: "Enrolling with Politburo.",
    managed: managed.bridge
      ? `Managed by Politburo through relay ${managed.bridge}, over LoRa. Its Wi-Fi is set here.`
      : `Managed by Politburo at ${managed.url}.`,
    revoked: "Revoked by Politburo. Local control stays locked until you decommission or enroll again.",
    decommissioned: "Decommissioned: managed locally. Remove the relay in Politburo if it is still listed.",
  };
  el("managedState").textContent = state[managed.mode] || managed.mode;
  el("managedCode").hidden = !running;
  el("managedCode").textContent = running ? attempt.code : "";
  const detail = [];
  if (running) {
    detail.push(ENROLL_STEPS[attempt.step] || attempt.step);
    if (attempt.trouble) detail.push(`No answer yet, retrying: ${attempt.trouble}`);
  } else if (attempt) {
    detail.push(`The last enrollment ended: ${attempt.reason}.`);
  }
  const fingerprint = attempt?.fingerprint || managed.fingerprint;
  if (fingerprint) detail.push(`Device certificate SHA-256 ${fingerprint}`);
  if (running && attempt.expires_ms) {
    detail.push(`Expires at ${new Date(attempt.expires_ms).toLocaleTimeString()}`);
  }
  el("managedDetail").textContent = detail.join(" · ");
  const local = ["standalone", "decommissioned", "revoked"].includes(managed.mode);
  const chain = local || managed.mode === "pending" ? managed.remotes || [] : [];
  el("managedChain").hidden = !chain.length;
  el("managedChain").replaceChildren(...chain.map((remote) => {
    const item = document.createElement("li");
    const name = remote.hostname ? `${remote.hostname} (${remote.relay})` : remote.relay;
    const displays = remote.displays?.length ? `with ${remote.displays.join(", ")}` : "without displays";
    item.textContent = remote.displays
      ? `Relay ${name} joins with this one over LoRa, ${displays}.`
      : `Relay ${name} has not been heard from yet. Wait for it, or it joins later and its displays need approval.`;
    return item;
  }));
  el("managedEnroll").hidden = !local;
  if (local && !el("managedUrl").value && attempt?.url) el("managedUrl").value = attempt.url;
  el("managedCancel").hidden = !running;
  el("managedDecommission").hidden = !["managed", "revoked"].includes(managed.mode);
  el("managedConfirm").placeholder = `Type ${status.device} to confirm`;
}

async function downloadBackup() {
  const link = document.createElement("a");
  link.href = URL.createObjectURL(await api("backup", "POST"));
  link.download = "relay.backup";
  link.click();
  setTimeout(() => URL.revokeObjectURL(link.href), 3000);
}

async function restoreBackup() {
  const file = el("file").files[0];
  if (!file || file.size > 262144) throw new Error("Select a backup up to 256 KiB");
  const replacement = el("replacement").checked;
  const prompt = replacement
    ? "Make this relay the one in the backup? Take the original out of service first."
    : "Replace all settings, content, displays and pairings?";
  if (!confirm(prompt)) return;
  await api(replacement ? "restore/replacement" : "restore", "POST", await file.text());
  notify("Restored. After restart, reconnect and unlock with the admin token from the backup.");
}

async function updateFirmware() {
  if (!confirm("Install this development image?")) return;
  await api("ota", "POST", { url: el("url").value });
  notify("Update queued");
  await show("overview");
}

function bindControls() {
  for (const link of document.querySelectorAll("[data-tab]")) {
    link.onclick = (event) => {
      // A new browser tab is the browser's business.
      if (event.ctrlKey || event.metaKey || event.shiftKey) return;
      handle(() => show(link.dataset.tab))(event);
    };
  }
  for (const button of document.querySelectorAll("[data-job]")) {
    button.onclick = handle(async () => {
      await api(button.dataset.job, "POST");
      notify("Request queued");
    });
  }

  el("login").onsubmit = handle(async () => {
    setToken(el("token").value);
    el("token").value = "";
    await refresh();
    if (!token) return;
    notify("Unlocked");
    await show(tabAtAddress());
  });
  el("lock").onclick = () => {
    setToken("");
    location.reload();
  };
  el("config").onsubmit = handle(saveConfig);
  fillInkOptions();
  el("templates").oninput = () => {
    clearTimeout(typingTimer);
    typingTimer = setTimeout(measure, 300);
  };
  el("wifiCentral").onchange = handle(() => chooseWifi(false));
  el("wifiOverride").onchange = handle(() => chooseWifi(true));
  el("template").onchange = () => {
    showTemplate();
    measure();
  };

  for (const [id, path, method] of [
    ["publish", "content", "PUT"],
    ["remove", "content", "DELETE"],
    ["blank", "content/blank", "POST"],
  ]) {
    el(id).onclick = handle(async () => {
      const result = await api(path, method, id === "publish" ? editor() : undefined);
      notify(`${result.changed ? "Accepted" : "Unchanged"} · revision ${result.revision}`);
      await loadContent();
    });
  }

  el("try").onclick = handle(() =>
    previewEdits().catch((error) => {
      el("frameState").textContent = error.message;
      throw error;
    }));
  el("saveWelcome").onclick = handle(async () => {
    await api("settings", "PUT", { welcome: el("welcome").value });
    notify("Welcome saved");
  });
  el("diagnostics").onclick = handle(async () => {
    el("details").textContent = JSON.stringify(await api("diagnostics"), null, 2);
  });
  el("enroll").onsubmit = handle(async () => {
    await api("displays/enroll", "POST", { code: el("code").value.trim() });
    el("code").value = "";
    notify("Enrollment open for five minutes");
    await loadDisplays();
  });
  el("cancelEnroll").onclick = handle(async () => {
    await api("displays/enroll", "DELETE");
    await loadDisplays();
  });
  el("packageForm").oninput = () => {
    packageEdited = true;
    el("packageForce").disabled = !el("packageOffer").checked;
  };
  el("packageForm").onsubmit = handle(savePackage);
  el("radioForm").onsubmit = handle(saveRadio);
  el("pairBridge").onclick = handle(() => startPairing("bridge"));
  el("pairRemote").onclick = handle(() => startPairing("remote"));
  el("pairStop").onclick = handle(async () => {
    await api("radio-pairing", "DELETE");
    await loadRadio();
  });
  el("pairForm").onsubmit = handle(enterPairCode);
  el("packageFetch").onclick = handle(async () => {
    await api("displays/firmware/fetch", "POST");
    notify("Fetching the package again");
    await loadDisplays();
  });
  el("managedEnroll").onsubmit = handle(async () => {
    await api("managed/enroll", "POST", { url: el("managedUrl").value.trim() });
    notify("Enrollment started");
    await refresh();
  });
  el("managedCancel").onclick = handle(async () => {
    await api("managed/cancel", "POST");
    await refresh();
  });
  el("managedDecommission").onsubmit = handle(async () => {
    await api("managed/decommission", "POST", { confirm: el("managedConfirm").value.trim() });
    el("managedConfirm").value = "";
    notify("Decommissioned");
    await refresh();
  });
  el("backup").onclick = handle(downloadBackup);
  el("restore").onclick = handle(restoreBackup);
  el("ota").onclick = handle(updateFirmware);
}

for (let index = 0; index < 3; index++) addNetworkProfile(index);
bindControls();
addEventListener("popstate", handle(async () => {
  active = tabAtAddress();
  await show(active, false);
  showAccess();
}));
handle(async () => {
  const wanted = active;
  for (const section of document.querySelectorAll("main > section")) section.hidden = section.id !== wanted;
  // What this visitor may see comes first; a locked tab turns into Overview there.
  if (wanted !== "overview") await refresh();
  if (active === wanted) await show(wanted, false);
})();
setInterval(() => {
  if (document.hidden) return;
  // Status polls keep the masthead current on every tab.
  refresh().catch(() => {});
  if (active === "displays") loadDisplays().catch(() => {});
}, 5000);
setInterval(() => {
  // A pairing moves faster than the rest.
  const pairs = pairing && !["paired", "ended"].includes(pairing.state);
  if (!document.hidden && active === "overview" && access.admin && pairs) loadRadio().catch(() => {});
}, 2000);
