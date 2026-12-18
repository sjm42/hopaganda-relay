use super::*;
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
    Ota(String),
    /// Render unsaved content for the page; the device layer answers the request when it is done.
    Preview(Box<crate::RenderInput>),
}

pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    pub action: Action,
}

pub(crate) fn body_limit(method: &str, path: &str) -> usize {
    if method == "POST" && matches!(path, "/api/v1/restore" | "/api/v1/restore/replacement") {
        MAX_ARCHIVE
    } else {
        16384
    }
}

fn matches_token(input: &str, expected: &str) -> bool {
    !expected.is_empty()
        && input.len() == expected.len()
        && input
            .bytes()
            .zip(expected.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

impl Error {
    fn status(self) -> u16 {
        match self {
            Self::Malformed => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound | Self::Target => 404,
            Self::Integrity | Self::Version => 409,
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
        let s = &self.state.settings;
        let authenticated = matches_token(r.token, &s.admin_token);
        let admin = authenticated || r.maintenance_ap && s.admin_token.is_empty();
        let content_token = matches_token(r.token, &s.content_token);
        let writer = admin || content_token || s.admin_token.is_empty() && s.content_token.is_empty();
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
        let value = match route {
            ("GET", "status") | ("GET", "diagnostics") => json!({
                "firmware":VERSION,"device":self.id.to_string(),"wire":wire::VERSION,"uptime_s":r.uptime,
                "time_known":r.utc.is_some(),"utc":r.utc,"revision":self.state.revision,"displays":self.display_count(),
                "limit":wire::MAX_RECORD_BYTES,
                "admin_required":!s.admin_token.is_empty(),"maintenance":r.maintenance_ap,"system":r.metrics,
                // What the presented token grants, so the page can show real access and drop a rejected token.
                "admin":admin,"editor":writer && s.content_enabled,"token_valid":authenticated || content_token
            }),
            ("GET", "events") => json!(self.events),
            ("GET", "settings") => s.sanitized()?,
            ("PUT", "settings") => {
                guard_json(r.body, true)?;
                let updated = s.patch(r.body)?;
                let restart = s.profiles != updated.profiles || s.hostname != updated.hostname || s.ntp != updated.ntp;
                let broker = s.mqtt != updated.mqtt;
                let package_url = s.display_firmware_url != updated.display_firmware_url;
                let mut next = self.state.clone();
                if s.mqtt.root != updated.mqtt.root || s.mqtt.uri != updated.mqtt.uri {
                    next.sources.clear();
                }
                next.settings = updated;
                self.commit(next)?;
                if package_url {
                    self.display_firmware_url_changed();
                }
                if restart {
                    action = Action::Restart;
                } else if broker {
                    action = Action::Broker;
                }
                self.event(r.uptime, "Settings saved");
                json!({"ok":true,"restart":restart})
            }
            ("GET", "content") => json!({"revision":self.state.revision,"issued_at":self.state.issued_at,
                "directive":self.state.directive,"preview":self.preview_text(),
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
                        body: self.record(&self.state)?,
                        action,
                    });
                }
                let restored = if path == "restore/replacement" {
                    let mut replacement = self.verify_archive(r.body, None)?;
                    if replacement.device == self.state.device {
                        return Err(Error::Version);
                    }
                    replacement.device.clone_from(&self.state.device);
                    replacement.sources.clear();
                    replacement
                        .settings
                        .private_key
                        .clone_from(&self.state.settings.private_key);
                    // The replacement gets broker access provisioned for its own device ID.
                    replacement.settings.mqtt.uri.clear();
                    replacement.settings.mqtt.username.clear();
                    replacement.settings.mqtt.password.clear();
                    replacement
                } else {
                    self.verify(r.body)?
                };
                if !ota_allowed(&restored.firmware, VERSION) {
                    return Err(Error::Version);
                }
                self.commit(restored)?;
                action = Action::Restart;
                json!({"ok":true,"restart":true})
            }
            ("POST", "ota") => {
                if !authenticated {
                    return Err(Error::Forbidden);
                }
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Update {
                    url: String,
                }
                let update: Update = serde_json::from_slice(r.body)?;
                if !update.url.starts_with("http://")
                    || update.url.len() > 512
                    || !update.url.bytes().all(|b| b.is_ascii_graphic())
                    || update.url.contains('@')
                {
                    return Err(Error::Settings);
                }
                action = Action::Ota(update.url);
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
