//! `/dashboard` — the administrator's console (non-normative).
//!
//! One self-contained page (no external scripts, fonts or images, so it works with no internet)
//! that uses the same `/v1` API as everybody else. The page, `dashboard.html`, is markup and
//! style; `dashboard.js` is a small set of helpers followed by one section per tab, of which Settings has a
//! file of its own, `settings.js`.
//!
//! Whoever can load the page has already given the admin password (or is on the local network of
//! a system that has none), so it comes with a session of its own and never asks for a token.

use std::sync::OnceLock;

use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::response::{Html, IntoResponse};

use super::admin::ADMIN_DEV_TENANT;
use crate::state::AppState;

/// `GET /dashboard`
pub async fn dashboard(State(st): State<AppState>) -> impl IntoResponse {
    let token = if st.admin.is_dev_mode() {
        format!("tenant:{ADMIN_DEV_TENANT}")
    } else {
        format!("admin:{}", st.admin.start_session())
    };
    // The page holds a session, so it must not be kept.
    ([(CACHE_CONTROL, "no-store")], Html(page().replacen("__TOKEN__", &token, 1)))
}

fn page() -> &'static str {
    static PAGE: OnceLock<String> = OnceLock::new();
    PAGE.get_or_init(|| {
        let html = include_str!("dashboard.html").replacen("__OWNER__", ADMIN_DEV_TENANT, 1);
        html.replacen("__JS__", include_str!("dashboard.js"), 1).replacen("__SETTINGS__", include_str!("settings.js"), 1)
    })
}
