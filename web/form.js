"use strict";

const el = (id) => document.getElementById(id);
const tokenKey = "hopaganda.accessToken";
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

let token = loadToken();
let active = "overview";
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
  el("lock").hidden = !token;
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
  return path === "backup" ? response.blob() : response.json();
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
  config.profiles.forEach((value, index) => fillFields(value, String(index)));
}

async function saveConfig() {
  const config = readFields(["hostname", "ntp", "oled_timeout", "content_enabled", "admin_token", "content_token"]);
  config.profiles = [0, 1, 2]
    .map((index) => readFields(Object.keys(profileFields), String(index)))
    .filter((profile) => profile.ssid);
  config.mqtt = readFields(["uri", "username", "password", "root", "ca", "allow_plaintext"]);

  if (config.profiles.length && !config.admin_token && !token) {
    if (!confirm("Without an admin token, settings will require the physical recovery AP. Continue?")) return;
  }
  const result = await api("settings", "PUT", config);
  if (config.admin_token) setToken(config.admin_token);
  el("config").reset();
  notify(result.restart ? "Saved. Reconnect at the new address." : "Settings saved");
  if (!result.restart) await loadConfig();
}

function editor() {
  return { template_id: 1, template_revision: 1, values: { text: el("message").value } };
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

async function loadContent() {
  const content = await api("content");
  el("preview").textContent = content.preview;
  el("message").value = content.directive.set ?? "";
  el("welcome").value = await api("settings").then((settings) => settings.welcome).catch(() => "");
  await measure();
}

async function show(id) {
  active = id;
  for (const section of document.querySelectorAll("main > section")) {
    section.hidden = section.id !== id;
  }
  for (const button of document.querySelectorAll("[data-tab]")) {
    button.setAttribute("aria-current", button.dataset.tab === id);
  }
  if (id === "settings") await loadConfig();
  if (id === "content") await loadContent();
  if (id === "overview") await refresh();
}

async function refresh() {
  const status = await api("status");
  const system = status.system;
  el("device").textContent = `RELAY ${status.device} / v${status.firmware}`;
  el("cards").replaceChildren();

  const metrics = {
    Network: status.maintenance ? "Setup AP" : system.wifi ? "Connected" : "Reconnecting",
    Address: system.ip,
    MQTT: system.mqtt ? "Online" : "Offline",
    "Last revision": status.revision,
    Uptime: `${Math.floor(status.uptime_s / 60)} min`,
    Time: status.time_known ? "Set" : "Unknown",
    OLED: system.oled ? "Ready" : "Unavailable",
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
  if (active === "overview" && (token || status.maintenance)) {
    const events = await api("events");
    el("events").textContent = events.reverse().map(([uptime, text]) => `${uptime}s  ${text}`).join("\n");
  }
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
  if (!file || file.size > 98304) throw new Error("Select a backup up to 96 KiB");
  const replacement = el("replacement").checked;
  const prompt = replacement
    ? "Restore this backup on the replacement relay? You will need to configure MQTT again."
    : "Replace all settings and content?";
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
  for (const button of document.querySelectorAll("[data-tab]")) {
    button.onclick = handle(() => show(button.dataset.tab));
  }
  for (const button of document.querySelectorAll("[data-job]")) {
    button.onclick = handle(async () => {
      await api(button.dataset.job, "POST");
      notify("Request queued");
    });
  }

  el("lock").hidden = !token;
  el("login").onsubmit = handle(async () => {
    setToken(el("token").value);
    el("token").value = "";
    await show(active);
    notify("Access token updated");
  });
  el("lock").onclick = () => {
    setToken("");
    location.reload();
  };
  el("config").onsubmit = handle(saveConfig);
  el("message").oninput = () => {
    clearTimeout(typingTimer);
    typingTimer = setTimeout(measure, 300);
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

  el("saveWelcome").onclick = handle(async () => {
    await api("settings", "PUT", { welcome: el("welcome").value });
    notify("Welcome saved");
  });
  el("diagnostics").onclick = handle(async () => {
    el("details").textContent = JSON.stringify(await api("diagnostics"), null, 2);
  });
  el("backup").onclick = handle(downloadBackup);
  el("restore").onclick = handle(restoreBackup);
  el("ota").onclick = handle(updateFirmware);
}

for (let index = 0; index < 3; index++) addNetworkProfile(index);
bindControls();
handle(() => show("overview"))();
setInterval(() => {
  if (active === "overview" && !document.hidden) refresh().catch(() => {});
}, 5000);
