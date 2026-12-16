// SPDX-License-Identifier: MIT
use super::*;
use esp_idf_svc::{
    http::server::{Configuration, EspHttpConnection, EspHttpServer, Method, Request as HttpRequest},
    io::Write,
};
use std::net::{IpAddr, SocketAddr};

const PAGE: &[u8] = include_bytes!("../../web/index.html");
const LOGO: &[u8] = include_bytes!("../../images/hopaganda-logo.png");
const CSP: &str = "default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'";

pub(super) fn start(d: Arc<Device>) -> anyhow::Result<EspHttpServer<'static>> {
    let mut server = EspHttpServer::new(&Configuration {
        stack_size: 40960,
        uri_match_wildcard: true,
        ..Default::default()
    })?;
    for (path, mime, bytes) in [
        ("/", "text/html; charset=utf-8", PAGE),
        ("/logo.png", "image/png", LOGO),
    ] {
        server.fn_handler(path, Method::Get, move |request| -> anyhow::Result<()> {
            request
                .into_response(
                    200,
                    Some("OK"),
                    &[("Content-Type", mime), ("Content-Security-Policy", CSP)],
                )?
                .write_all(bytes)?;
            Ok(())
        })?;
    }
    for (method, name) in [
        (Method::Get, "GET"),
        (Method::Put, "PUT"),
        (Method::Post, "POST"),
        (Method::Delete, "DELETE"),
    ] {
        let device = d.clone();
        server.fn_handler("/api/v1/*", method, move |req| api(req, name, &device))?;
    }
    Ok(server)
}

fn api(mut req: HttpRequest<&mut EspHttpConnection<'_>>, method: &str, d: &Arc<Device>) -> anyhow::Result<()> {
    let path = req.uri().to_owned();
    let host = req.header("Host").unwrap_or_default();
    let address = host.parse::<SocketAddr>().map(|a| a.ip()).or_else(|_| {
        host.strip_prefix('[')
            .and_then(|v| v.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<IpAddr>()
    });
    let maintenance =
        d.status.recovery.load(Relaxed) && address.as_ref().is_ok_and(|v| *v == IpAddr::from([10, 42, 42, 1]));
    let limit = if path == "/api/v1/restore" { MAX_ARCHIVE } else { 16384 };
    let size = req
        .header("Content-Length")
        .unwrap_or("0")
        .parse::<usize>()
        .unwrap_or(usize::MAX);
    let status = if d.restricted && path != "/api/v1/status" || d.status.pending.load(Relaxed) && method != "GET" {
        503
    } else if address.is_err() || req.header("X-Hopaganda") != Some("1") {
        403
    } else if size > limit {
        413
    } else {
        0
    };
    if status != 0 {
        req.into_response(
            status,
            None,
            &[("Content-Type", "application/json"), ("Connection", "close")],
        )?
        .write_all(b"{}")?;
        return Ok(());
    }
    let mut body = vec![0; size];
    let begin = seconds();
    let mut used = 0;
    while used < size {
        let n = req.read(&mut body[used..])?;
        anyhow::ensure!(n != 0 && seconds() - begin <= 20, "Incomplete upload");
        used += n;
    }
    if maintenance && path != "/api/v1/status" {
        d.last_activity.store(seconds() as u32, Relaxed);
    }
    let token = req
        .header("Authorization")
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or_default();
    let request = Request {
        method,
        path: &path,
        token,
        maintenance_ap: maintenance,
        body: &body,
        uptime: seconds(),
        utc: utc(),
        metrics: d.metrics(),
    };
    let Response {
        mut status,
        mut body,
        action,
    } = d.with(|r| r.handle(request));
    if !d.schedule(action) {
        status = 503;
        body = br#"{"error":"unavailable"}"#.to_vec();
    }
    let mut headers = vec![("Content-Type", "application/json"), ("Cache-Control", "no-store")];
    if status == 200 && path == "/api/v1/backup" {
        headers.push(("Content-Disposition", "attachment; filename=relay.backup"));
    }
    req.into_response(status, None, &headers)?.write_all(&body)?;
    Ok(())
}
