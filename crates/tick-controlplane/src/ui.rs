//! The embedded web UI: one HTML page plus its script and stylesheet, compiled into the binary.
//! The page holds no data; it reads the admin JSON API with a token the user pastes in.
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// `GET /`, `/ui`, `/ui/`.
pub const INDEX_HTML: &str = include_str!("ui/index.html");
/// `GET /ui/app.js`.
pub const APP_JS: &str = include_str!("ui/app.js");
/// `GET /ui/app.css`.
pub const APP_CSS: &str = include_str!("ui/app.css");

/// Same-origin only: no inline script or style, no frames, no forms that navigate, no plugins.
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
    connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
    frame-ancestors 'none'";

/// An embedded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asset {
    Index,
    Script,
    Style,
}

impl Asset {
    /// The body and content type.
    pub fn content(self) -> (&'static str, &'static str) {
        match self {
            Asset::Index => (INDEX_HTML, "text/html; charset=utf-8"),
            Asset::Script => (APP_JS, "text/javascript; charset=utf-8"),
            Asset::Style => (APP_CSS, "text/css; charset=utf-8"),
        }
    }
}

/// The response for an asset, with the security headers on every file.
pub fn response(a: Asset) -> Response {
    let (body, ct) = a.content();
    let mut resp = (StatusCode::OK, body).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}
