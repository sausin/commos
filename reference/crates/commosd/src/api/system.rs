//! The box itself: its certificates, backups, and who is kept out.

use std::net::IpAddr;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio_stream::StreamExt;

use commos_core::entities::document::{Certificate, CertificatePurpose};

use super::admin::AdminContext;
use super::documents::{self, id_of};
use super::problem::Problem;
use crate::control::backup::{Backup, BackupError};
use crate::control::certificates::{self, CertificateError};
use crate::control::objects::Blob;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/certificates", get(certificates).post(issue))
        .route("/certificates/authority", get(authority))
        .route("/certificates/:id", get(documents::read::<Certificate>))
        .route("/certificates/:id/renew", post(renew))
        .route("/certificates/:id/revoke", post(revoke))
        .route("/backups", get(backups).post(back_up).put(upload).layer(axum::extract::DefaultBodyLimit::disable()))
        .route("/backups/:name", delete(delete_backup))
        .route("/backups/:name/content", get(download))
        .route("/backups/:name/restore", post(restore))
        .route("/blocked-addresses", get(blocked))
        .route("/blocked-addresses/:address", delete(unblock))
}

// --- certificates --------------------------------------------------------------------------------

fn cert(e: CertificateError) -> Problem {
    match e {
        CertificateError::Wrong(why) => Problem::bad_request(why),
        CertificateError::Unknown => Problem::not_found(e.to_string()),
        CertificateError::Store(e) => documents::failed(e),
    }
}

async fn certificates(State(st): State<AppState>, a: AdminContext) -> Result<Json<Value>, Problem> {
    let mut items: Vec<Certificate> = crate::store::all_documents(&*st.store, a.tenant_id).await.map_err(documents::failed)?;
    items.reverse();
    Ok(Json(json!({
        "items": items,
        "next_cursor": null,
        "in_use": st.certificates.is_serving(),
        "own_files": st.certificates.is_operators(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    subject: String,
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    purpose: CertificatePurpose,
    #[serde(default = "days")]
    days: u32,
}

fn days() -> u32 {
    certificates::DAYS
}

async fn issue(State(st): State<AppState>, a: AdminContext, Json(i): Json<Issue>) -> Result<impl IntoResponse, Problem> {
    let r = certificates::Request { subject: i.subject, names: i.names, purpose: i.purpose, days: i.days };
    Ok((StatusCode::CREATED, Json(st.certificates.issue(a.tenant_id, r).await.map_err(cert)?)))
}

async fn renew(State(st): State<AppState>, a: AdminContext, Path(id): Path<String>) -> Result<Json<Certificate>, Problem> {
    let c = st.certificates.renew(a.tenant_id, id_of(&id)?).await.map_err(cert)?;
    if st.certificates.is_serving() {
        st.certificates.tend().await.map_err(|e| Problem::internal(e.to_string()))?;
    }
    Ok(Json(c))
}

#[derive(Default, Deserialize)]
struct Why {
    #[serde(default)]
    reason: String,
}

async fn revoke(
    State(st): State<AppState>,
    a: AdminContext,
    Path(id): Path<String>,
    why: Option<Json<Why>>,
) -> Result<Json<Certificate>, Problem> {
    let why = why.unwrap_or_default().0.reason;
    st.certificates.revoke(a.tenant_id, id_of(&id)?, why).await.map(Json).map_err(cert)
}

async fn authority(State(st): State<AppState>, _: AdminContext) -> Result<Response, Problem> {
    match st.certificates.authority_certificate() {
        Some(pem) => Ok(authority_file(pem)),
        None => Err(Problem::not_found("no certificate has been issued yet")),
    }
}

/// What a browser or phone takes a certificate authority from.
pub(super) fn authority_file(pem: String) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "application/x-x509-ca-cert"),
        (header::CONTENT_DISPOSITION, "attachment; filename=\"commos-authority.crt\""),
    ];
    (headers, pem).into_response()
}

// --- backups -------------------------------------------------------------------------------------

fn bad(e: BackupError) -> Problem {
    match e {
        BackupError::Refused(why) => Problem::new(StatusCode::CONFLICT, "backup_refused", why),
        BackupError::Unknown => Problem::not_found(e.to_string()),
        BackupError::Io(e) => Problem::internal(e.to_string()),
    }
}

async fn backups(State(st): State<AppState>, a: AdminContext) -> Result<Json<Value>, Problem> {
    a.owns_the_box()?;
    Ok(Json(json!({
        "items": st.backups.list(),
        "next_cursor": null,
        "directory": st.backups.dir().display().to_string(),
        "encrypted": st.backups.has_password(),
        "nightly": st.backups.keep(),
    })))
}

#[derive(Default, Deserialize)]
struct With {
    #[serde(default)]
    recordings: bool,
}

async fn back_up(State(st): State<AppState>, a: AdminContext, with: Option<Json<With>>) -> Result<(StatusCode, Json<Backup>), Problem> {
    a.owns_the_box()?;
    let made = st.backups.create(false, with.unwrap_or_default().0.recordings).await.map_err(bad)?;
    Ok((StatusCode::CREATED, Json(made)))
}

/// Bring a backup here from somewhere else, to be restored.
async fn upload(State(st): State<AppState>, a: AdminContext, body: Body) -> Result<(StatusCode, Json<Backup>), Problem> {
    a.owns_the_box()?;
    let io = |e: std::io::Error| Problem::internal(e.to_string());
    let mut body = body.into_data_stream();
    let first = match body.next().await {
        Some(Ok(b)) if !b.is_empty() => b,
        _ => return Err(Problem::bad_request("send the backup's file as the body")),
    };
    let encrypted = first.starts_with(b"COMMOSB1");
    if !encrypted && !first.starts_with(&[0x1f, 0x8b]) {
        return Err(Problem::bad_request("that is not a CommOS backup"));
    }
    let (part, name) = st.backups.incoming(encrypted);
    let mut file = tokio::fs::File::from_std(crate::files::create_private(&part).map_err(io)?);
    let mut next = Some(Ok(first));
    while let Some(chunk) = next {
        let written = match chunk {
            Ok(c) => file.write_all(&c).await.map_err(io),
            Err(e) => Err(Problem::bad_request(format!("it did not arrive whole: {e}"))),
        };
        if let Err(p) = written {
            let _ = tokio::fs::remove_file(&part).await;
            return Err(p);
        }
        next = body.next().await;
    }
    file.sync_all().await.map_err(io)?;
    tokio::fs::rename(&part, part.with_file_name(&name)).await.map_err(io)?;
    let made = st.backups.list().into_iter().find(|b| b.name == name);
    Ok((StatusCode::CREATED, Json(made.ok_or_else(|| Problem::internal("the backup is gone"))?)))
}

async fn download(State(st): State<AppState>, a: AdminContext, Path(name): Path<String>) -> Result<Response, Problem> {
    a.owns_the_box()?;
    let path = st.backups.path(&name).map_err(bad)?;
    let file = tokio::fs::File::open(path).await.map_err(|e| Problem::internal(e.to_string()))?;
    let size = file.metadata().await.map_err(|e| Problem::internal(e.to_string()))?.len();
    let headers = [
        (header::CONTENT_TYPE, "application/octet-stream".to_string()),
        (header::CONTENT_LENGTH, size.to_string()),
        (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{name}\"")),
    ];
    Ok((headers, super::objects::blob_body(Vec::new(), Blob::File(file))).into_response())
}

async fn delete_backup(State(st): State<AppState>, a: AdminContext, Path(name): Path<String>) -> Result<StatusCode, Problem> {
    a.owns_the_box()?;
    st.backups.delete(&name).map_err(bad)?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Default, Deserialize)]
struct Restore {
    password: Option<String>,
}

/// Check a backup and, if it is sound, start again with it.
async fn restore(
    State(st): State<AppState>,
    a: AdminContext,
    Path(name): Path<String>,
    r: Option<Json<Restore>>,
) -> Result<(StatusCode, Json<Value>), Problem> {
    a.owns_the_box()?;
    st.backups.prepare(&name, r.unwrap_or_default().0.password).await.map_err(bad)?;
    // Once this has been answered, and put in the activity log.
    let restart = st.restart.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        restart.request();
    });
    Ok((StatusCode::ACCEPTED, Json(json!({ "restarting": true }))))
}

// --- who is kept out -----------------------------------------------------------------------------

async fn blocked(State(st): State<AppState>, a: AdminContext) -> Result<Json<Value>, Problem> {
    a.owns_the_box()?;
    Ok(Json(json!({ "items": st.door.blocked(), "next_cursor": null, "ignored": st.door.ignored() })))
}

async fn unblock(State(st): State<AppState>, a: AdminContext, Path(address): Path<IpAddr>) -> Result<StatusCode, Problem> {
    a.owns_the_box()?;
    match st.door.unblock(address) {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(Problem::not_found("it is not blocked")),
    }
}
