use crate::{Error, Result};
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

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub profiles: Vec<Profile>,
    pub hostname: String,
    pub ntp: String,
    pub mqtt: Broker,
    pub admin_token: String,
    pub content_token: String,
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            profiles: vec![],
            hostname: String::new(),
            ntp: String::new(),
            mqtt: Broker::default(),
            admin_token: String::new(),
            content_token: String::new(),
            content_enabled: true,
            oled_timeout: 120,
            welcome: String::new(),
            private_key: String::new(),
            display_firmware_url: String::new(),
            display_firmware_offer: false,
            display_firmware_force: false,
            time_zone: String::new(),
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
            || (!self.hostname.is_empty()
                && (!host(&self.hostname) || self.hostname.len() > 31 || self.hostname.contains(['.', ':'])))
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
            || [&self.admin_token, &self.content_token]
                .iter()
                .any(|t| !t.is_empty() && (!(16..=128).contains(&t.len()) || !t.bytes().all(|b| b.is_ascii_graphic())))
            || (!self.content_token.is_empty() && self.content_token == self.admin_token)
            || (!self.time_zone.is_empty() && crate::timezone::Zone::parse(&self.time_zone).is_none())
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
        Ok(v)
    }

    /// Omitted secrets stay with their original peer even when profiles are reordered.
    pub fn patch(&self, bytes: &[u8]) -> Result<Self> {
        let mut update: Value = serde_json::from_slice(bytes)?;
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
        merge(&mut base, update)?;
        let result: Self = serde_json::from_value(base)?;
        result.validate()?;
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
