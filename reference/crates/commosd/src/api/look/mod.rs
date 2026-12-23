//! What the pages have in common: a style sheet, which each page carries inside it, and the typeface it
//! uses, Atkinson Hyperlegible Next (© its Project Authors, SIL Open Font License, in `OFL.txt`): made
//! to tell every letter and digit apart. It comes from this program, so it works without internet.

use axum::extract::Path;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

pub const CSS: &str = include_str!("look.css");

/// `GET /look/{file}`
pub async fn file(Path(name): Path<String>) -> Response {
    let (kind, bytes): (&str, &'static [u8]) = match name.as_str() {
        "atkinson.woff2" => ("font/woff2", include_bytes!("atkinson.woff2")),
        "atkinson-ext.woff2" => ("font/woff2", include_bytes!("atkinson-ext.woff2")),
        "OFL.txt" => ("text/plain; charset=utf-8", include_bytes!("OFL.txt")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    ([(CONTENT_TYPE, kind), (CACHE_CONTROL, "public, max-age=2592000")], bytes).into_response()
}
