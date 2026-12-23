use super::*;
use hopaganda_proto::managed::WifiSource;
use serde_json::{Value, json};

pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub token: &'a str,
    pub maintenance_ap: bool,
    pub body: &'a [u8],
    pub uptime: u64,
    pub utc: Option<u64>,
    pub metrics: Value,
}

#[derive(PartialEq, Debug)]
pub enum Action {
    None,
    Identify,
    SelfTest,
    Restart,
    Broker,
    Ota(OtaRequest),
    /// An enrollment with Politburo started: drive it.
    Enroll,
    /// Development: TLS handshakes and requests against an HTTPS endpoint, measuring memory.
    TlsProbe(TlsProbe),
    /// Development: a LoRa link test.
    RadioTest(crate::radio::RadioTest),
    /// The LoRa pairings changed: these are all of them.
    RadioLinks(Vec<crate::lora::LinkConfig>),
    /// Render unsaved content for the page; the device layer answers the request when it is done.
    Preview(Box<crate::RenderInput>),
}

/// A development TLS probe: `count` HTTPS GET requests to `host:port` `path`, verifying the server certificate by its
/// SHA-256 `pin`, or capturing it when no pin is given.
#[derive(PartialEq, Debug, Clone)]
pub struct TlsProbe {
    pub host: String,
    pub port: u16,
    pub path: String,
    pub pin: Option<[u8; 32]>,
    pub count: u32,
}

/// A URL-based relay update. Over HTTPS the server certificate must match `pin` (SHA-256 of its DER) or, without a
/// pin, chain to the firmware's CA bundle.
#[derive(PartialEq, Debug, Clone)]
pub struct OtaRequest {
    pub url: String,
    pub pin: Option<[u8; 32]>,
}

impl OtaRequest {
    /// Parse `{"url":"http(s)://…","pin":"<64 hex>"}`; a pin only with HTTPS.
    pub fn parse(body: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Body {
            url: String,
            #[serde(default)]
            pin: Option<String>,
        }
        let b: Body = serde_json::from_slice(body)?;
        let https = b.url.starts_with("https://");
        let pin = parse_pin(b.pin)?;
        if !(https || b.url.starts_with("http://"))
            || (pin.is_some() && !https)
            || b.url.len() > 512
            || !b.url.bytes().all(|b| b.is_ascii_graphic())
            || b.url.contains('@')
        {
            return Err(Error::Settings);
        }
        Ok(OtaRequest { url: b.url, pin })
    }
}

/// A certificate pin: the SHA-256 of the server certificate's DER, 64 hex digits.
fn parse_pin(text: Option<String>) -> Result<Option<[u8; 32]>> {
    text.map(|text| {
        crate::backup::unhex(&text)
            .ok()
            .and_then(|v| <[u8; 32]>::try_from(v).ok())
            .ok_or(Error::Settings)
    })
    .transpose()
}

impl TlsProbe {
    /// Parse `{"url":"https://host[:port][/path]","pin":"<64 hex>","count":n}`; count 1 to 100, default 1.
    pub fn parse(body: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Body {
            url: String,
            #[serde(default)]
            pin: Option<String>,
            #[serde(default)]
            count: Option<u32>,
        }
        let b: Body = serde_json::from_slice(body)?;
        let rest = b.url.strip_prefix("https://").ok_or(Error::Settings)?;
        let (authority, path) = rest.find('/').map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().map_err(|_| Error::Settings)?),
            None => (authority, 443),
        };
        let pin = parse_pin(b.pin)?;
        let count = b.count.unwrap_or(1);
        if host.is_empty()
            || host.len() > 253
            || !host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
            || port == 0
            || path.len() > 256
            || !path.bytes().all(|c| c.is_ascii_graphic())
            || !(1..=100).contains(&count)
        {
            return Err(Error::Settings);
        }
        Ok(TlsProbe {
            host: host.into(),
            port,
            path: path.into(),
            pin,
            count,
        })
    }
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub action: Action,
}

pub(crate) fn body_limit(method: &str, path: &str) -> usize {
    if method == "POST" && matches!(path, "/api/v1/restore" | "/api/v1/restore/replacement") {
        MAX_BACKUP
    } else {
        16384
    }
}

impl Error {
    fn status(self) -> u16 {
        match self {
            Self::Malformed => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound | Self::Target => 404,
            Self::Integrity | Self::Version | Self::Managed | Self::RadioOff | Self::Paired => 409,
            Self::TooLarge => 413,
            Self::Settings | Self::Unsupported => 422,
            Self::Storage => 500,
            Self::Busy => 503,
        }
    }
}

impl<S: Store> Relay<S> {
    pub fn handle(&mut self, req: Request<'_>) -> Response {
        let uptime = req.uptime;
        self.route(req).unwrap_or_else(|e| {
            if e == Error::Storage {
                self.event(uptime, "Storage error");
            }
            Response {
                status: e.status(),
                body: json!({"ok":false,"error":format!("{e:?}")}).to_string().into_bytes(),
                action: Action::None,
            }
        })
    }

    fn route(&mut self, r: Request<'_>) -> Result<Response> {
        let path = r.path.strip_prefix("/api/v1/").ok_or(Error::NotFound)?;
        let route = (r.method, path);
        if r.body.len() > body_limit(r.method, r.path) {
            return Err(Error::TooLarge);
        }
        let (authenticated, content_token) = self.token_grants(r.token);
        let s = &self.state.settings;
        let admin = authenticated || r.maintenance_ap && !s.admin_token.is_set();
        let writer = admin || content_token || !s.admin_token.is_set() && !s.content_token.is_set();
        let content = matches!(
            path,
            "content" | "content/blank" | "content/size" | "content/frame" | "content/preview"
        );
        if content && !s.content_enabled && !admin {
            return Err(Error::Forbidden);
        }
        if route != ("GET", "status") && !(admin || content && writer) {
            return Err(if r.token.is_empty() {
                Error::Unauthorized
            } else {
                Error::Forbidden
            });
        }
        let mut action = Action::None;
        let mut status = 200;
        if let Some(rest) = path
            .strip_prefix("displays")
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        {
            let (code, value) = self.display_route(r.method, rest.trim_start_matches('/'), r.body, r.uptime)?;
            return Ok(Response {
                status: code,
                body: serde_json::to_vec(&value)?,
                action: Action::None,
            });
        }
        if let Some(rest) = path
            .strip_prefix("managed")
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        {
            let rest = rest.trim_start_matches('/');
            let via_bridge = self.via_bridge();
            let value = self.managed_route(r.method, rest, r.body, r.uptime)?;
            let action = match (r.method, rest) {
                ("POST", "enroll") => Action::Enroll,
                // The pairing with the bridge ended too.
                ("POST", "decommission") if via_bridge => Action::RadioLinks(self.radio_links()),
                // Standalone MQTT settings apply again.
                ("POST", "decommission") => Action::Broker,
                _ => Action::None,
            };
            return Ok(Response {
                status: 200,
                body: serde_json::to_vec(&value)?,
                action,
            });
        }
        if let Some(rest) = path
            .strip_prefix("radio-links")
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        {
            if !authenticated {
                return Err(Error::Forbidden);
            }
            let peer = rest.trim_start_matches('/');
            let peer = || peer.parse::<DeviceId>().map_err(|_| Error::NotFound);
            let enabled = self.radio_enabled();
            match (r.method, rest) {
                ("GET", "") => (),
                ("PUT", _) => {
                    let link = crate::lora::LinkConfig::parse(peer()?, r.body)?;
                    if !enabled {
                        return Err(Error::RadioOff);
                    }
                    self.add_radio_link(link)?;
                }
                ("DELETE", _) => self.remove_radio_link(peer()?, r.uptime)?,
                _ => return Err(Error::NotFound),
            }
            let links = self.radio_links();
            let mut shown = links.iter().map(|link| link.sanitized()).collect::<Result<Vec<_>>>()?;
            for (link, shown) in links.iter().zip(&mut shown) {
                let standing = link.peer.parse().ok().and_then(|peer| self.remote_standing(peer));
                if let Some(standing) = standing {
                    shown["standing"] = standing.into();
                }
            }
            if r.method != "GET" {
                let what = if r.method == "DELETE" { "ended" } else { "set" };
                self.event(
                    r.uptime,
                    format!("LoRa pairing with relay {} {what}", rest.trim_start_matches('/')),
                );
                if enabled {
                    action = Action::RadioLinks(links);
                }
            }
            return Ok(Response {
                status,
                body: serde_json::to_vec(&json!({"links":shown}))?,
                action,
            });
        }
        if path == "radio-pairing" {
            if !authenticated {
                return Err(Error::Forbidden);
            }
            let now = r.uptime * 1000;
            match r.method {
                "GET" => (),
                "POST" => {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Start {
                        role: crate::lora::Role,
                    }
                    let Start { role } = serde_json::from_slice(r.body)?;
                    self.start_radio_pairing(role, now)?;
                }
                "PUT" => {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Code {
                        relay: DeviceId,
                        code: String,
                    }
                    let Code { relay, code } = serde_json::from_slice(r.body)?;
                    self.enter_radio_code(relay, &code, now)?;
                }
                "DELETE" => self.stop_radio_pairing(),
                _ => return Err(Error::NotFound),
            }
            return Ok(Response {
                status,
                body: serde_json::to_vec(&json!({"pairing":self.radio_pairing_json(now)}))?,
                action,
            });
        }
        let value = match route {
            ("GET", "status") | ("GET", "diagnostics") => json!({
                "firmware":VERSION,"device":self.id.to_string(),"hostname":s.hostname,"wire":wire::VERSION,"uptime_s":r.uptime,
                "time_known":r.utc.is_some(),"utc":r.utc,"revision":self.state.revision,"displays":self.display_count(),
                "mode":self.mode(),
                // Politburo owns the settings and the content, but perhaps not the Wi-Fi networks.
                "locked":self.managed(),"wifi_open":!self.managed() || self.via_bridge(),"wifi":self.wifi_json(),
                "limit":wire::MAX_RECORD_BYTES,
                "admin_required":s.admin_token.is_set(),"maintenance":r.maintenance_ap,"system":r.metrics,
                // What the presented token grants, so the page can show real access and drop a rejected token.
                "admin":admin,"editor":writer && s.content_enabled,"token_valid":authenticated || content_token
            }),
            ("GET", "events") => json!(self.events),
            ("GET", "fleet") => self.fleet_json(r.uptime),
            ("GET", "settings") => s.sanitized()?,
            ("PUT", "settings" | "wifi-override") => {
                guard_json(r.body, true)?;
                let asked = path == "wifi-override";
                let updated = s.patch(r.body, || self.store.salt())?;
                // Politburo owns a managed relay's settings. The one local change is a Wi-Fi override, asked for as
                // such or made from the recovery AP. Behind a LoRa bridge the Wi-Fi profiles are the relay's own.
                let via_bridge = self.via_bridge();
                if asked && (via_bridge || !self.managed()) {
                    return Err(Error::NotFound);
                }
                if asked && updated.profiles.is_empty() {
                    return Err(Error::Settings);
                }
                if self.managed()
                    && !((asked || r.maintenance_ap || via_bridge)
                        && Settings {
                            profiles: s.profiles.clone(),
                            ..updated.clone()
                        } == *s)
                {
                    return Err(Error::Managed);
                }
                let restart = s.profiles != updated.profiles || s.hostname != updated.hostname || s.ntp != updated.ntp;
                let broker = s.mqtt != updated.mqtt;
                let package_url = s.display_firmware_url != updated.display_firmware_url;
                let before = s.clone();
                let mut next = self.state.clone();
                if s.mqtt.root != updated.mqtt.root || s.mqtt.uri != updated.mqtt.uri {
                    next.sources.clear();
                }
                next.settings = updated;
                if via_bridge {
                    let profiles: Vec<_> = next.settings.profiles.iter().map(|p| p.managed()).collect();
                    let downloads = next.managed.as_ref().and_then(|m| m.downloads.as_ref());
                    let personal = hopaganda_proto::managed::display_profiles(&profiles, downloads);
                    next.settings.display.profiles = Some(personal);
                }
                // An override that reaches Politburo stands until the despot adopts or replaces it with a new settings
                // revision. One that does not is undone, except on a revoked relay, which no set would let in.
                let repair = self.managed() && !via_bridge && restart;
                if let Some(m) = next.managed.as_mut().filter(|_| repair) {
                    if m.mode != crate::managed::Stored::Managed {
                        m.wifi_previous = None;
                    } else if m.wifi_previous.is_none() {
                        let previous: Vec<_> = s.profiles.iter().map(|p| p.managed()).collect();
                        m.wifi_previous = Some(previous).filter(|p| !p.is_empty());
                        m.wifi_before = m.wifi;
                    } else if m.wifi != WifiSource::Override {
                        // A central set still on trial gives way: what worked before it stays the way back.
                        m.wifi_before = WifiSource::Reverted;
                    }
                    m.wifi = WifiSource::Override;
                    m.wifi_failed = false;
                }
                self.commit(next)?;
                if repair {
                    self.intake.report_pending = true;
                    self.intake.wifi_waits = true;
                }
                if package_url {
                    self.display_firmware_url_changed();
                }
                if restart {
                    action = Action::Restart;
                } else if broker {
                    action = Action::Broker;
                }
                let mut changed = Vec::new();
                let (was, now) = (&before, &self.state.settings);
                for (name, differs) in [
                    (
                        if repair { "local Wi-Fi override" } else { "Wi-Fi" },
                        was.profiles != now.profiles,
                    ),
                    ("hostname", was.hostname != now.hostname),
                    ("time zone", was.time_zone != now.time_zone),
                    ("NTP server", was.ntp != now.ntp),
                    ("MQTT", was.mqtt != now.mqtt),
                    ("display defaults", was.display != now.display),
                ] {
                    if differs {
                        changed.push(name);
                    }
                }
                let event = match (changed.is_empty(), restart) {
                    (true, _) => "Settings saved".into(),
                    (false, false) => format!("Settings saved: {}", changed.join(", ")),
                    (false, true) => format!("Settings saved: {}; restarting", changed.join(", ")),
                };
                self.event(r.uptime, event);
                json!({"ok":true,"restart":restart})
            }
            ("GET", "content") => json!({"revision":self.state.revision,"issued_at":self.state.issued_at,
                "directive":self.state.directive,
                "template":hopaganda_proto::json::values(&self.state.directive).ok().flatten()
                    .map(|(id, revision, values)| json!({"template_id":id,"template_revision":revision,"values":values})),
                "rendering":self.rendering_json()}),
            ("GET", "content/frame") => {
                // The zlib frame displays receive, for the page preview. Missing until the current content is rendered.
                let stream = self.current_rendering().ok_or(Error::NotFound)?.stream.clone();
                return Ok(Response {
                    status,
                    body: stream,
                    action,
                });
            }
            ("POST", "content/preview") => {
                // Same rules as saving, but nothing is stored or sent: the device layer renders and calls
                // `preview_rendered`.
                return Ok(Response {
                    status: 202,
                    body: Vec::new(),
                    action: Action::Preview(Box::new(editor(r.body)?)),
                });
            }
            ("GET", "content/preview") => {
                let stream = self.preview_stream().ok_or(Error::NotFound)?.to_vec();
                return Ok(Response {
                    status,
                    body: stream,
                    action,
                });
            }
            ("POST", "content/size") => {
                let mut next = self.state.clone();
                next.directive = editor(r.body)?;
                if next.directive != self.state.directive || next.revision == 0 {
                    next.revision = next.revision.checked_add(1).ok_or(Error::Version)?;
                    next.issued_at = r.utc;
                }
                let size = wire::encoded_len(&Message::Content(self.content(&next)))?;
                json!({"bytes":size,"radio_target":wire::RADIO_TARGET_BYTES})
            }
            ("PUT", "content") | ("DELETE", "content") | ("POST", "content/blank") => {
                if self.managed() {
                    return Err(Error::Managed);
                }
                let directive = match route {
                    ("PUT", _) => editor(r.body)?,
                    ("DELETE", _) => Operation::RemoveOverride,
                    _ => Operation::Blank,
                };
                if self.state.revision == 0 {
                    status = 201
                }
                let decision = self.submit(directive, None, r.uptime, r.utc)?;
                json!({"ok":true,"state":"accepted","revision":self.state.revision,"changed":decision==Decision::Replace})
            }
            ("POST", "identify") | ("POST", "self-test") => {
                action = if path == "identify" {
                    Action::Identify
                } else {
                    Action::SelfTest
                };
                status = 202;
                json!({"queued":true})
            }
            ("POST", "backup") | ("POST", "restore") | ("POST", "restore/replacement") => {
                if !authenticated {
                    return Err(Error::Forbidden);
                }
                if path == "backup" {
                    return Ok(Response {
                        status,
                        body: self.backup()?,
                        action,
                    });
                }
                self.restore(r.body, path == "restore/replacement")?;
                action = Action::Restart;
                json!({"ok":true,"restart":true})
            }
            ("POST", "ota") => {
                if !authenticated {
                    return Err(Error::Forbidden);
                }
                action = Action::Ota(OtaRequest::parse(r.body)?);
                status = 202;
                json!({"queued":true})
            }
            ("POST", "tls-probe") => {
                if !authenticated {
                    return Err(Error::Forbidden);
                }
                action = Action::TlsProbe(TlsProbe::parse(r.body)?);
                status = 202;
                json!({"queued":true})
            }
            ("GET" | "PUT", "radio") => {
                let mut restart = false;
                if r.method == "PUT" {
                    #[derive(serde::Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Radio {
                        enabled: bool,
                    }
                    let Radio { enabled } = serde_json::from_slice(r.body)?;
                    if enabled != self.radio_enabled() {
                        self.store.set_radio_enabled(enabled)?;
                        self.event(r.uptime, if enabled { "LoRa turned on" } else { "LoRa turned off" });
                        // The radio's task exists only when the relay starts with LoRa on.
                        action = Action::Restart;
                        restart = true;
                    }
                }
                json!({"enabled":self.radio_enabled(),"restart":restart})
            }
            ("POST", "radio-test") => {
                if !authenticated {
                    return Err(Error::Forbidden);
                }
                if !self.radio_enabled() {
                    return Err(Error::RadioOff);
                }
                action = Action::RadioTest(crate::radio::RadioTest::parse(r.body)?);
                status = 202;
                json!({"queued":true})
            }
            _ => return Err(Error::NotFound),
        };
        Ok(Response {
            status,
            body: serde_json::to_vec(&value)?,
            action,
        })
    }
}

/// Accept equal versions for development reflashing. Reject non-release strings.
pub fn ota_allowed(current: &str, candidate: &str) -> bool {
    fn version(s: &str) -> Option<[u32; 3]> {
        let mut fields = s.split('.');
        let mut parts = [0; 3];
        for part in &mut parts {
            let field = fields.next()?;
            if !field.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            *part = field.parse().ok()?;
        }
        fields.next().is_none().then_some(parts)
    }
    version(current).zip(version(candidate)).is_some_and(|(a, b)| b >= a)
}
