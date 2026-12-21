use crate::{Error, Result};
use hopaganda_proto::settings::{DisplaySettings, Field, TokenHash, valid_token};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::net::Ipv4Addr;

#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Profile {
    pub ssid: String,
    pub(super) password: String,
    pub(super) username: String,
    pub(super) identity: String,
    pub(super) server_domain: String,
    pub(super) ca: String,
    pub(super) address: String,
    pub(super) mask: String,
    pub(super) gateway: String,
    pub(super) dns: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Broker {
    pub uri: String,
    pub root: String,
    pub(super) username: String,
    pub(super) password: String,
    pub(super) ca: String,
    pub allow_plaintext: bool,
}

impl Default for Broker {
    fn default() -> Self {
        Self {
            uri: String::new(),
            root: "hopaganda/v1".into(),
            username: String::new(),
            password: String::new(),
            ca: String::new(),
            allow_plaintext: false,
        }
    }
}

/// A local access token as stored: a salted PBKDF2 hash, or the plain text of a record from before hashing, kept
/// until settings are next saved so that older firmware can still read the record. Empty plain text means none.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Token {
    Plain(String),
    Hash(TokenHash),
}

impl Default for Token {
    fn default() -> Self {
        Token::Plain(String::new())
    }
}

impl Token {
    pub fn is_set(&self) -> bool {
        !matches!(self, Token::Plain(text) if text.is_empty())
    }

    /// Whether `input` is this token. Takes about 0.1 s for a hash on the relay; callers cache the answer.
    pub fn verify(&self, input: &str) -> bool {
        match self {
            Token::Plain(expected) => {
                !expected.is_empty()
                    && input.len() == expected.len()
                    && input
                        .bytes()
                        .zip(expected.bytes())
                        .fold(0, |diff, (a, b)| diff | (a ^ b))
                        == 0
            }
            Token::Hash(hash) => hash.verify(input),
        }
    }

    fn valid(&self) -> bool {
        match self {
            Token::Plain(text) => text.is_empty() || valid_token(text),
            Token::Hash(hash) => hash.valid(),
        }
    }

    /// The same token, hashed with `salt` if it was plain text.
    fn hashed(&self, salt: [u8; 16]) -> Token {
        match self {
            Token::Plain(text) if !text.is_empty() => Token::Hash(TokenHash::new(text, salt)),
            other => other.clone(),
        }
    }

    /// Whether two set tokens are the same. A hash is compared through the other side's plain text.
    fn same(&self, other: &Token) -> bool {
        match (self, other) {
            (Token::Plain(a), Token::Plain(b)) => !a.is_empty() && a == b,
            (Token::Plain(text), hashed) | (hashed, Token::Plain(text)) => hashed.verify(text),
            (Token::Hash(a), Token::Hash(b)) => a == b,
        }
    }
}

fn is_display_default(display: &DisplaySettings) -> bool {
    *display == DisplaySettings::defaults()
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub profiles: Vec<Profile>,
    pub hostname: String,
    pub ntp: String,
    pub mqtt: Broker,
    pub admin_token: Token,
    pub content_token: Token,
    pub content_enabled: bool,
    pub oled_timeout: u32,
    pub welcome: String,
    // Development backup round trips include opaque dummy key material.
    pub private_key: String,
    /// Where to fetch a display firmware package (`hopg-cli pack-firmware`), kept in RAM for displays to fetch.
    pub display_firmware_url: String,
    /// Offer the fetched package to displays of its model that run an older version.
    pub display_firmware_offer: bool,
    /// Development: offer it to every display of its model running another build, whatever the versions. Stored
    /// only while on, so the record stays readable by relay firmware from before this field.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub display_firmware_force: bool,
    /// The local time zone as a POSIX TZ string, such as `EET-2EEST,M3.5.0/3,M10.5.0/4`. Displays receive its
    /// current UTC offset at check-in, for their status line and daily refresh. Empty for UTC. Stored only when set,
    /// so the record stays readable by relay firmware from before this field.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub time_zone: String,
    /// What displays inherit: every display setting but the hostname, which comes from each display's name. Without
    /// an admin token the relay sends none, and displays keep their own. Stored only when changed, so the record
    /// stays readable by relay firmware from before this field.
    #[serde(skip_serializing_if = "is_display_default")]
    pub display: DisplaySettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            profiles: vec![],
            hostname: String::new(),
            ntp: String::new(),
            mqtt: Broker::default(),
            admin_token: Token::default(),
            content_token: Token::default(),
            content_enabled: true,
            oled_timeout: 120,
            welcome: String::new(),
            private_key: String::new(),
            display_firmware_url: String::new(),
            display_firmware_offer: false,
            display_firmware_force: false,
            time_zone: String::new(),
            display: DisplaySettings::defaults(),
        }
    }
}

fn bounded(s: &str, max: usize) -> bool {
    s.len() <= max && !s.contains('\0')
}

fn host(s: &str) -> bool {
    !s.is_empty() && s.len() <= 127 && s.bytes().all(|c| c.is_ascii_alphanumeric() || b".-:".contains(&c))
}

impl Profile {
    /// A profile from Politburo's settings record.
    pub(crate) fn from_managed(p: &hopaganda_proto::managed::WifiProfile) -> Self {
        Self {
            ssid: p.ssid.clone(),
            password: p.password.clone(),
            username: p.username.clone(),
            identity: p.identity.clone(),
            server_domain: p.server_domain.clone(),
            ca: p.ca.clone(),
            address: p.address.clone(),
            mask: p.mask.clone(),
            gateway: p.gateway.clone(),
            dns: p.dns.clone(),
        }
    }

    pub(crate) fn managed(&self) -> hopaganda_proto::managed::WifiProfile {
        hopaganda_proto::managed::WifiProfile {
            ssid: self.ssid.clone(),
            password: self.password.clone(),
            username: self.username.clone(),
            identity: self.identity.clone(),
            server_domain: self.server_domain.clone(),
            ca: self.ca.clone(),
            address: self.address.clone(),
            mask: self.mask.clone(),
            gateway: self.gateway.clone(),
            dns: self.dns.clone(),
        }
    }

    fn valid(&self) -> bool {
        let auth = if self.username.is_empty() {
            (8..=63).contains(&self.password.len()) && self.identity.is_empty() && self.server_domain.is_empty()
        } else {
            bounded(&self.username, 127)
                && bounded(&self.identity, 127)
                && host(&self.server_domain)
                && self.ca.contains("-----BEGIN CERTIFICATE-----")
        };
        let ipv4 = [&self.address, &self.mask, &self.gateway, &self.dns];
        let network = ipv4.iter().all(|v| v.is_empty())
            || (ipv4.iter().all(|v| {
                v.parse::<Ipv4Addr>()
                    .is_ok_and(|a| !a.is_unspecified() && !a.is_multicast())
            }) && self.mask.parse::<Ipv4Addr>().is_ok_and(|mask| {
                let bits = u32::from(mask);
                bits.leading_ones() + bits.trailing_zeros() == 32
            }));
        !self.ssid.is_empty()
            && bounded(&self.ssid, 32)
            && bounded(&self.ca, 8192)
            && !self.password.is_empty()
            && bounded(&self.password, 127)
            && auth
            && network
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        let broker = &self.mqtt;
        let endpoint = broker.uri.strip_prefix("mqtts://").or_else(|| {
            if broker.allow_plaintext {
                broker.uri.strip_prefix("mqtt://")
            } else {
                None
            }
        });
        if self.profiles.len() > 3
            || self.profiles.iter().any(|p| !p.valid())
            || self
                .profiles
                .iter()
                .enumerate()
                .any(|(i, p)| self.profiles[..i].iter().any(|other| other.ssid == p.ssid))
            || !hopaganda_proto::settings::valid_hostname(&self.hostname)
            || (!self.ntp.is_empty() && !host(&self.ntp))
            || !bounded(&broker.uri, 255)
            || (!broker.uri.is_empty()
                && !endpoint
                    .is_some_and(|s| !s.is_empty() && bounded(s, 255) && !s.contains(['@', '/', '?', '#', ' '])))
            || !bounded(&broker.username, 127)
            || !bounded(&broker.password, 255)
            || !bounded(&broker.ca, 8192)
            || broker.root.is_empty()
            || !bounded(&broker.root, 96)
            || broker.root.contains(['+', '#'])
            || broker.root.ends_with('/')
            || self.oled_timeout > 86400
            || !bounded(&self.welcome, 4000)
            || !bounded(&self.private_key, 8192)
            || !(self.display_firmware_url.is_empty()
                || (bounded(&self.display_firmware_url, 255)
                    && ["http://", "https://"]
                        .iter()
                        .any(|p| self.display_firmware_url.starts_with(p))
                    && !self.display_firmware_url.contains(char::is_whitespace)))
            || !self.admin_token.valid()
            || !self.content_token.valid()
            || self.content_token.same(&self.admin_token)
            // The shared grammar Politburo checks, and this relay's parser, which has to apply it.
            || !hopaganda_proto::settings::valid_time_zone(&self.time_zone)
            || (!self.time_zone.is_empty() && crate::timezone::Zone::parse(&self.time_zone).is_none())
            || self.display.validate().is_err()
            || self.display.hostname.is_some()
            || self.display.fields() | Field::Hostname.bit() | Field::AdminToken.bit()
                != DisplaySettings::defaults().fields() | Field::Hostname.bit() | Field::AdminToken.bit()
        {
            return Err(Error::Settings);
        }
        Ok(())
    }

    pub fn sanitized(&self) -> Result<Value> {
        let mut v = serde_json::to_value(self)?;
        if let Some(obj) = v.as_object_mut() {
            for field in ["admin_token", "content_token", "private_key"] {
                obj.remove(field);
            }
        }
        if let Some(profiles) = v["profiles"].as_array_mut() {
            for p in profiles {
                if let Some(obj) = p.as_object_mut() {
                    for field in ["password", "ca", "username", "identity"] {
                        obj.remove(field);
                    }
                }
            }
        }
        if let Some(obj) = v["mqtt"].as_object_mut() {
            for field in ["password", "username", "ca"] {
                obj.remove(field);
            }
        }
        // Display Wi-Fi passwords stay write-only; the admin token reads as whether one is set.
        if let Some(display) = v.get_mut("display").and_then(Value::as_object_mut) {
            display.insert("admin_token".into(), self.display.admin_token.is_some().into());
            if let Some(profiles) = display.get_mut("profiles").and_then(Value::as_array_mut) {
                for p in profiles {
                    if let Some(obj) = p.as_object_mut() {
                        obj.remove("password");
                    }
                }
            }
        } else if let Some(obj) = v.as_object_mut() {
            let mut display = serde_json::to_value(&self.display)?;
            display["admin_token"] = false.into();
            obj.insert("display".into(), display);
        }
        Ok(v)
    }

    /// Omitted secrets stay with their original peer even when profiles are reordered. Tokens come in as plain text
    /// and leave hashed, each with a salt from `salt`; a plain token from an older record is hashed too.
    ///
    /// `display` merges field by field. Its `admin_token` is a new token as text, `null` to send none, or left out to
    /// keep the current one.
    pub fn patch(&self, bytes: &[u8], mut salt: impl FnMut() -> [u8; 16]) -> Result<Self> {
        let mut update: Value = serde_json::from_slice(bytes)?;
        if let Some(display) = update.get_mut("display") {
            let Value::Object(changes) = display.take() else {
                return Err(Error::Settings);
            };
            let mut merged = serde_json::to_value(&self.display)?;
            let target = merged.as_object_mut().ok_or(Error::Settings)?;
            for (key, mut value) in changes {
                match key.as_str() {
                    "admin_token" => match value {
                        Value::Null => {
                            target.remove("admin_token");
                        }
                        Value::String(text) if valid_token(&text) => {
                            target.insert(key, serde_json::to_value(TokenHash::new(&text, salt()))?);
                        }
                        _ => return Err(Error::Settings),
                    },
                    "profiles" => {
                        for profile in value.as_array_mut().ok_or(Error::Settings)? {
                            let old = self
                                .display
                                .profiles
                                .iter()
                                .flatten()
                                .find(|p| profile["ssid"] == p.ssid);
                            if let (Some(old), Some(obj)) = (old, profile.as_object_mut())
                                && !obj.contains_key("password")
                            {
                                obj.insert("password".into(), old.password.clone().into());
                            }
                        }
                        target.insert(key, value);
                    }
                    _ => {
                        target.insert(key, value);
                    }
                }
            }
            *display = merged;
        }
        let mut base = serde_json::to_value(self)?;
        if let Some(profiles) = update.get_mut("profiles").and_then(Value::as_array_mut) {
            for profile in profiles {
                if let Some(old) = self.profiles.iter().find(|p| profile["ssid"] == p.ssid) {
                    let mut merged = serde_json::to_value(old)?;
                    merge(&mut merged, profile.take())?;
                    *profile = merged;
                }
            }
        }
        if let Some(mqtt) = update.get_mut("mqtt") {
            let mut merged = if mqtt.get("uri").is_some_and(|u| *u != self.mqtt.uri) {
                serde_json::to_value(Broker::default())?
            } else {
                base["mqtt"].take()
            };
            merge(&mut merged, mqtt.take())?;
            *mqtt = merged;
        }
        // A zone named as the page's list names it, such as Europe/Helsinki, is stored as its POSIX rule.
        if let Some(zone) = update.get_mut("time_zone")
            && let Some(rule) = zone.as_str().and_then(hopaganda_proto::settings::zone_rule)
        {
            *zone = Value::from(rule);
        }
        merge(&mut base, update)?;
        let mut result: Self = serde_json::from_value(base)?;
        result.validate()?;
        result.admin_token = result.admin_token.hashed(salt());
        result.content_token = result.content_token.hashed(salt());
        Ok(result)
    }
}

fn merge(base: &mut Value, patch: Value) -> Result<()> {
    let Value::Object(map) = patch else {
        return Err(Error::Settings);
    };
    base.as_object_mut().ok_or(Error::Settings)?.extend(map);
    Ok(())
}
