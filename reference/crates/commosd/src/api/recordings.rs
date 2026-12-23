//! `/v1/recordings` — the call-recording surface (Volume 7; CMOS-02-DOM-013).
//!
//! List recordings, read one's metadata, or download its audio as a WAV file. Audio is stored **as
//! captured** — the negotiated payload with **no transcoding** (the pure-Rust, no-codec-libs
//! posture); the bare payload is available from the linked Object (`/v1/objects/{id}/content`).
//! Recordings are produced by the SIP media plane on hangup when `record_calls` is enabled; this
//! surface is read-only. Tenant-scoped throughout.

use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::IntoResponse;
use axum::Json;
use serde::Serialize;

use commos_core::common::Uuid;
use commos_core::entities::recording::Recording;

use super::auth::TenantContext;
use super::calls::ListParams;
use super::problem::Problem;
use crate::audio::AudioFormat;
use crate::control::recordings::RecordingError;
use crate::state::AppState;

fn rid(s: &str) -> Result<Uuid, Problem> {
    Uuid::parse(s).map_err(|_| Problem::bad_request("id is not a valid UUIDv7"))
}

/// Map a recording-service error onto the right Problem status.
fn rerr(e: RecordingError) -> Problem {
    match e {
        RecordingError::NotFound => Problem::not_found("no such recording"),
        RecordingError::Object(e) => Problem::internal(e.to_string()),
        RecordingError::Store(e) => Problem::internal(e.to_string()),
    }
}

#[derive(Serialize)]
pub struct RecordingPage {
    pub items: Vec<Recording>,
    pub next_cursor: Option<String>,
}

/// `GET /v1/recordings`
pub async fn list_recordings(
    State(st): State<AppState>,
    t: TenantContext,
    Query(p): Query<ListParams>,
) -> Result<Json<RecordingPage>, Problem> {
    let limit = p.limit.unwrap_or(50).clamp(1, 200);
    let page = st.recordings.list(t.tenant_id, limit, p.cursor).await.map_err(rerr)?;
    Ok(Json(RecordingPage { items: page.items, next_cursor: page.next_cursor }))
}

/// `GET /v1/recordings/{id}` — the Recording metadata (call, object, bytes, duration).
pub async fn get_recording(
    State(st): State<AppState>,
    t: TenantContext,
    Path(id): Path<String>,
) -> Result<Json<Recording>, Problem> {
    let rec = st.recordings.get(t.tenant_id, rid(&id)?).await.map_err(rerr)?;
    Ok(Json(rec))
}

/// `GET /v1/recordings/{id}/content` — download the audio as a WAV file. The audio inside is what
/// was captured; only a header is added. Audio in a codec WAV cannot carry is sent as captured.
pub async fn get_recording_content(
    State(st): State<AppState>,
    t: TenantContext,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    let id = rid(&id)?;
    let (obj, blob) = st.recordings.open_audio(t.tenant_id, id).await.map_err(rerr)?;
    let format = AudioFormat::from_content_type(obj.content_type.as_deref().unwrap_or_default());
    let (head, content_type, ext) = match format.wav_header(obj.bytes) {
        Some(head) => (head, "audio/wav", "wav"),
        None => (Vec::new(), format.content_type(), "raw"),
    };
    Ok((
        [
            (header::CONTENT_TYPE, content_type.to_string()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"recording-{id}.{ext}\"")),
            (header::CONTENT_LENGTH, (head.len() as u64 + obj.bytes).to_string()),
        ],
        super::objects::blob_body(head, blob),
    ))
}
