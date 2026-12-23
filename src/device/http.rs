// SPDX-License-Identifier: MIT
use super::*;
use crate::api::body_limit;
use anyhow::Context as _;
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    extract::{Request as HttpRequest, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response as HttpResponse},
    routing::{MethodFilter, get, on},
};
use esp_idf_svc::io::vfs::MountedEventfs;
use http_body_util::LengthLimitError;
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{
    error::Error as _,
    net::{IpAddr, Ipv6Addr, SocketAddr},
};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    time::{sleep, timeout},
};

const MAX_CONNECTIONS: usize = 6;
const BODY_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(45);
const AP_ADDRESS: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 42, 42, 1));
const ASSETS: &[(&str, &str, &[u8])] = &[
    (
        "/",
        "text/html; charset=utf-8",
        include_bytes!(concat!(env!("OUT_DIR"), "/index.html.gz")),
    ),
    (
        "/index.css",
        "text/css; charset=utf-8",
        include_bytes!(concat!(env!("OUT_DIR"), "/index.css.gz")),
    ),
    (
        "/form.js",
        "text/javascript; charset=utf-8",
        include_bytes!(concat!(env!("OUT_DIR"), "/form.js.gz")),
    ),
    (
        "/zones.js",
        "text/javascript; charset=utf-8",
        include_bytes!(concat!(env!("OUT_DIR"), "/zones.js.gz")),
    ),
    (
        "/logo.png",
        "image/png",
        include_bytes!(concat!(env!("OUT_DIR"), "/logo.png.gz")),
    ),
    (
        "/favicon.svg",
        "image/svg+xml",
        include_bytes!(concat!(env!("OUT_DIR"), "/favicon.svg.gz")),
    ),
];
const CSP: &str = "default-src 'self'; frame-ancestors 'none'; base-uri 'none'";

pub(super) fn start(d: Arc<Device>) -> std::io::Result<thread::JoinHandle<anyhow::Result<()>>> {
    thread::Builder::new()
        .name("http".into())
        .stack_size(40960)
        .spawn(move || {
            // Mio's poll backend needs one eventfd to wake the current-thread runtime.
            let _eventfs = MountedEventfs::mount(1).context("Mount HTTP eventfd")?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(serve(d))
        })
}

async fn serve(d: Arc<Device>) -> anyhow::Result<()> {
    // lwIP listens on both address families when binding the IPv6 wildcard.
    let listener = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 80))
        .await
        .context("Bind HTTP port 80")?;
    let app = router(d.clone());
    d.status.http_listening.store(true, Relaxed);
    println!("Axum HTTP server listening on port 80");

    // Keep connection buffers and socket use bounded alongside MQTT and OTA.
    let connections = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .max_buf_size(8192)
        .keep_alive(false);
    loop {
        let permit = connections.clone().acquire_owned().await?;
        let (stream, _) = match listener.accept().await {
            Ok(connection) => connection,
            Err(error) => {
                drop(permit);
                eprintln!("HTTP accept failed: {error}");
                sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let connection = http.serve_connection(TokioIo::new(stream), TowerToHyperService::new(app.clone()));
        tokio::spawn(async move {
            let _permit = permit;
            let _ = timeout(CONNECTION_TIMEOUT, connection).await;
        });
    }
}

/// The page's tabs have addresses of their own, so that a reload or a bookmark returns to one. The page is the same.
const TABS: [&str; 4] = ["/content", "/displays", "/settings", "/maintenance"];

fn router(d: Arc<Device>) -> Router {
    let mut app = Router::new();
    let tabs = ASSETS[..1]
        .iter()
        .flat_map(|&(_, mime, page)| TABS.map(|path| (path, mime, page)));
    for (path, mime, gzip) in ASSETS.iter().copied().chain(tabs) {
        app = app.route(
            path,
            get(move |headers: HeaderMap| async move {
                if headers
                    .get(header::ACCEPT_ENCODING)
                    .is_some_and(|value| !value.to_str().is_ok_and(accepts_gzip))
                {
                    return (
                        StatusCode::NOT_ACCEPTABLE,
                        [(header::VARY, "Accept-Encoding")],
                        "This asset requires gzip support.\n",
                    )
                        .into_response();
                }
                (
                    [
                        (header::CONTENT_TYPE, mime),
                        (header::CONTENT_SECURITY_POLICY, CSP),
                        (header::VARY, "Accept-Encoding"),
                        (header::CONTENT_ENCODING, "gzip"),
                    ],
                    gzip,
                )
                    .into_response()
            }),
        );
    }
    app.route(
        "/api/v1/{*path}",
        on(
            MethodFilter::GET
                .or(MethodFilter::PUT)
                .or(MethodFilter::POST)
                .or(MethodFilter::DELETE),
            api,
        ),
    )
    .with_state(d)
}

fn accepts_gzip(header: &str) -> bool {
    let mut wildcard = false;
    for entry in header.split(',') {
        let (coding, quality) = match entry.split_once(';') {
            Some((coding, params)) => (
                coding,
                params
                    .trim()
                    .split_once('=')
                    .is_some_and(|(key, value)| key.trim().eq_ignore_ascii_case("q") && positive_quality(value)),
            ),
            None => (entry, true),
        };
        if coding.trim().eq_ignore_ascii_case("gzip") {
            return quality;
        }
        if coding.trim() == "*" {
            wildcard = quality;
        }
    }
    wildcard
}

fn positive_quality(value: &str) -> bool {
    // HTTP quality values have a range of 0 to 1 and at most three decimal digits.
    match value.trim().as_bytes() {
        b"1" => true,
        [b'1', b'.', fraction @ ..] => fraction.len() <= 3 && fraction.iter().all(|&digit| digit == b'0'),
        [b'0', b'.', fraction @ ..] => {
            fraction.len() <= 3
                && fraction.iter().all(u8::is_ascii_digit)
                && fraction.iter().any(|&digit| digit != b'0')
        }
        _ => false,
    }
}

async fn api(State(d): State<Arc<Device>>, req: HttpRequest) -> HttpResponse {
    let (parts, body) = req.into_parts();
    let path = parts.uri.path();
    if d.restricted && path != "/api/v1/status" || d.status.pending.load(Relaxed) && parts.method != Method::GET {
        return json_response(StatusCode::SERVICE_UNAVAILABLE, b"{}" as &[u8]);
    }
    let Some(address) = parts
        .headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(literal_ip)
    else {
        return json_response(StatusCode::FORBIDDEN, b"{}" as &[u8]);
    };
    if parts.headers.get("X-Hopaganda").is_none_or(|value| value != "1") {
        return json_response(StatusCode::FORBIDDEN, b"{}" as &[u8]);
    }
    let maintenance = d.status.recovery.load(Relaxed) && address == AP_ADDRESS;
    let limit = body_limit(parts.method.as_str(), path);
    let body = match read_body(body, limit).await {
        Ok(body) => body,
        Err(status) => return json_response(status, b"{}" as &[u8]),
    };
    if maintenance && path != "/api/v1/status" {
        d.last_activity.store(seconds() as u32, Relaxed);
    }
    let token = parts
        .headers
        .get(header::AUTHORIZATION)
        .and_then(|token| token.to_str().ok())
        .and_then(|token| token.strip_prefix("Bearer "))
        .unwrap_or_default();
    let request = Request {
        method: parts.method.as_str(),
        path,
        token,
        maintenance_ap: maintenance,
        body: &body,
        uptime: seconds(),
        utc: utc(),
        metrics: d.metrics(),
    };
    let Response { status, body, action } = d.with(|r| r.handle(request));
    if let Action::Preview(input) = action {
        return preview(&d, *input).await;
    }
    if !d.schedule(action) {
        return json_response(StatusCode::SERVICE_UNAVAILABLE, br#"{"error":"unavailable"}"# as &[u8]);
    }

    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if status == StatusCode::OK && matches!(path, "/api/v1/content/frame" | "/api/v1/content/preview") {
        return (
            status,
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Body::from(body),
        )
            .into_response();
    }
    let mut response = json_response(status, body);
    if status == StatusCode::OK && path == "/api/v1/backup" {
        response.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=relay.backup"),
        );
    }
    response
}

/// Render unsaved editor content for the page on a PSRAM task, without blocking this runtime, and keep the result
/// for `GET /content/preview`.
async fn preview(d: &Arc<Device>, input: RenderInput) -> HttpResponse {
    if d.previewing.swap(true, Relaxed) {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            br#"{"error":"A preview is already rendering"}"# as &[u8],
        );
    }
    let (done, result) = tokio::sync::oneshot::channel();
    let job = render_job(input, 0, d.with(|r| r.preview_panel()), "Preview");
    let result = match spawn_task(c"render", RENDER_STACK, StackIn::Psram, move || {
        let _ = done.send(job());
    }) {
        Ok(()) => result.await.unwrap_or_else(|_| Err("The render task failed.".into())),
        Err(e) => Err(e),
    };
    d.previewing.store(false, Relaxed);
    let Response { status, body, .. } = d.with(|r| r.preview_rendered(result));
    json_response(
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        body,
    )
}

fn literal_ip(host: &str) -> Option<IpAddr> {
    host.parse::<SocketAddr>().map(|address| address.ip()).ok().or_else(|| {
        host.strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host)
            .parse()
            .ok()
    })
}

async fn read_body(body: Body, limit: usize) -> std::result::Result<Bytes, StatusCode> {
    match timeout(BODY_TIMEOUT, to_bytes(body, limit)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(error)) if error.source().is_some_and(|source| source.is::<LengthLimitError>()) => {
            Err(StatusCode::PAYLOAD_TOO_LARGE)
        }
        Ok(Err(_)) => Err(StatusCode::BAD_REQUEST),
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT),
    }
}

fn json_response(status: StatusCode, body: impl Into<Body>) -> HttpResponse {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body.into(),
    )
        .into_response()
}
