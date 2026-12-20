// SPDX-License-Identifier: MIT
//! Requests to Politburo's device listener: HTTPS with TLS 1.3, the listener's certificate pinned (or captured on
//! first contact), a bearer secret and the contract's timeouts. Answers go to the portable core as they came.
use super::*;
use crate::managed::Outcome;
use esp_idf_svc::http::{
    Method,
    client::{Configuration, EspHttpConnection, FollowRedirectsPolicy},
};

/// Largest answer read: a JSON body, as the contract bounds it.
const MAX_ANSWER: usize = hopaganda_proto::managed::MAX_BODY_BYTES;

/// One request to the device listener.
pub(super) struct Call<'a> {
    pub host: &'a str,
    pub port: u16,
    pub method: &'a str,
    pub path: &'a str,
    /// The certificate to require, or none to capture the first one.
    pub pin: Option<[u8; 32]>,
    pub secret: Option<&'a str>,
    /// A JSON body, or with `digest` a backup archive.
    pub body: Option<&'a [u8]>,
    /// The archive's `Content-Digest`: the body is sent as `application/octet-stream`.
    pub digest: Option<&'a str>,
}

pub(super) fn call(c: &Call<'_>) -> Outcome {
    let unreachable = |cert, reason: String| Outcome::Unreachable { cert, reason };
    let method = match c.method {
        "GET" => Method::Get,
        "POST" => Method::Post,
        "PUT" => Method::Put,
        _ => return unreachable(None, format!("unsupported method {}", c.method)),
    };
    let Ok(mut http) = EspHttpConnection::new(&Configuration {
        // Connect and handshake, then each read and write.
        timeout: Some(Duration::from_secs(15)),
        follow_redirects_policy: FollowRedirectsPolicy::FollowNone,
        crt_bundle_attach: Some(tls::attach),
        ..Default::default()
    }) else {
        return unreachable(None, "no memory for the connection".into());
    };
    let url = format!("https://{}:{}{}", c.host, c.port, c.path);
    let auth = c.secret.map(|s| format!("Bearer {s}"));
    let length = c.body.map_or(0, <[u8]>::len).to_string();
    let mut headers = vec![("Content-Length", length.as_str()), ("User-Agent", "hopaganda-relay")];
    if let Some(auth) = &auth {
        headers.push(("Authorization", auth));
    }
    if let Some(digest) = c.digest {
        headers.push(("Content-Type", "application/octet-stream"));
        headers.push(("Content-Digest", digest));
    } else if c.body.is_some() {
        headers.push(("Content-Type", "application/json"));
    }
    // The handshake runs inside initiate_request; the guard keeps the pin for this connection only.
    let handshake = tls::Handshake::begin(c.pin);
    let requested = http.initiate_request(method, &url, &headers);
    let (cert, _) = handshake.seen();
    drop(handshake);
    if let Err(e) = requested {
        return unreachable(cert, format!("{e}"));
    }
    let Some(cert) = cert else {
        return unreachable(None, "no server certificate".into());
    };
    if let Some(body) = c.body
        && let Err(e) = http.write_all(body)
    {
        return unreachable(Some(cert), format!("{e:?}"));
    }
    if let Err(e) = http.initiate_response() {
        return unreachable(Some(cert), format!("{e}"));
    }
    let status = http.status();
    let retry_after_s = http.header("Retry-After").and_then(|v| v.trim().parse::<u64>().ok());
    let mut body = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        match http.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) if body.len() + n <= MAX_ANSWER => body.extend_from_slice(&buffer[..n]),
            Ok(_) => return unreachable(Some(cert), "answer over 16 KiB".into()),
            Err(e) => return unreachable(Some(cert), format!("{e}")),
        }
    }
    Outcome::Answer {
        cert,
        status,
        body,
        retry_after_s,
    }
}
