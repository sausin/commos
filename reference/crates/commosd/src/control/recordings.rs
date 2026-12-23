//! Call recording (control plane) — turns recorded RTP audio into a durable, queryable
//! [`Recording`] (Volume 7 recording; CMOS-02-DOM-013).
//!
//! Recording stores the media **as-is** — the negotiated payload (G.711 / PCMU) is written
//! byte-for-byte with **no transcoding** (the pure-Rust, no-codec-libs posture; the consumer
//! decodes, e.g. in the browser). The raw μ-law stream is stored as an `audio/basic` Object
//! (RFC 2046: 8 kHz mono μ-law); the [`Recording`] links it back to its [`Call`].
//!
//! The audio is already on disk when a call ends ([`crate::recorder`] streams it there); this
//! service moves it to its final place and indexes it, retrying until that succeeds.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use commos_core::common::Uuid;
use commos_core::entities::object::{Object, ObjectKind};
use commos_core::entities::recording::Recording;
use commos_core::event::{Correlation, Envelope};
use commos_core::events::recording_uploaded::RecordingUploaded;

use crate::control::objects::{Blob, ObjectError, ObjectService};
use crate::objectstore::ObjectStore;
use crate::recorder::{Finished, Recorder, RecordingWriter, SpoolRoot};
use crate::relay::RelaySignal;
use crate::store::{Page, Store, StoreError, Tx};

/// G.711 (PCMU/PCMA) is 8 kHz mono, one byte per sample → 8000 bytes per second. Used to
/// derive a recording's duration from its byte length.
const G711_BYTES_PER_SEC: u64 = 8000;
/// How often recordings that could not be stored (e.g. the NAS is offline) are tried again.
const RETRY_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, thiserror::Error)]
pub enum RecordingError {
    #[error("recording not found")]
    NotFound,
    #[error(transparent)]
    Object(#[from] ObjectError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The Recording service. Holds the object service (to read blobs), the backend new recordings
/// are stored in, and the store (metadata).
#[derive(Clone)]
pub struct RecordingService {
    objects: ObjectService,
    target: Arc<dyn ObjectStore>,
    store: Arc<dyn Store>,
    signal: RelaySignal,
    /// Set once [`start`](Self::start)ed; without it calls are not recorded.
    writer: Option<RecordingWriter>,
}

impl RecordingService {
    pub fn new(
        objects: ObjectService,
        target: Arc<dyn ObjectStore>,
        store: Arc<dyn Store>,
        signal: RelaySignal,
    ) -> Self {
        RecordingService { objects, target, store, signal, writer: None }
    }

    /// Start the disk writer and the task that stores each finished recording, including any an
    /// earlier run of this node left unfinished.
    pub fn start(&mut self, spool: Vec<SpoolRoot>, node: String) -> std::io::Result<()> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Finished>();
        self.writer = Some(RecordingWriter::start(spool, node, tx)?);
        let svc = RecordingService { writer: None, ..self.clone() };
        tokio::spawn(async move {
            let mut failed: Vec<Finished> = Vec::new();
            let mut retry = tokio::time::interval(RETRY_INTERVAL);
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let batch = tokio::select! {
                    f = rx.recv() => match f {
                        Some(f) => vec![f],
                        None => return,
                    },
                    _ = retry.tick(), if !failed.is_empty() => std::mem::take(&mut failed),
                };
                for f in batch {
                    match svc.store_finished(&f).await {
                        Ok(()) => tracing::info!(call_id = %f.key.call_id, bytes = f.bytes, "call recording saved"),
                        Err(e) => {
                            tracing::warn!(error = %e, call_id = %f.key.call_id, spool = %f.path.display(),
                                "storing call recording failed; will retry");
                            retry.reset(); // the interval is not polled while nothing has failed
                            failed.push(f);
                        }
                    }
                }
            }
        });
        Ok(())
    }

    /// Begin recording `call_id`, if recording is running. Dropping the handle finishes it.
    pub fn recorder(&self, tenant: Uuid, call_id: Uuid) -> Option<Recorder> {
        self.writer.as_ref().map(|w| w.recorder(tenant, call_id))
    }

    /// Move a finished recording to its final place, link it with a [`Recording`], and emit
    /// `RecordingUploaded` — metadata and event in one commit. Safe to repeat.
    async fn store_finished(&self, f: &Finished) -> Result<(), RecordingError> {
        let key = f.key;
        if self.store.get_object(key.tenant, key.object_id).await?.is_none() {
            let uri = self
                .target
                .put_file(key.tenant, key.object_id, &f.path)
                .await
                .map_err(ObjectError::from)?;
            // The captured payload is stored verbatim (no transcode). audio/basic == G.711 μ-law.
            let mut obj =
                Object::new(key.tenant, ObjectKind::Recording, uri.clone(), f.bytes, f.sha256.clone());
            obj.base.id = key.object_id;
            obj.content_type = Some("audio/basic".into());

            let mut rec = Recording::new(key.tenant, key.object_id);
            rec.call_id = Some(key.call_id);
            rec.bytes = Some(f.bytes);
            rec.duration_ms = Some(f.bytes * 1000 / G711_BYTES_PER_SEC);

            let ctx = Correlation::root(key.tenant);
            let ev = Envelope::new(
                RecordingUploaded {
                    recording_id: rec.base.id,
                    call_id: key.call_id,
                    object_id: key.object_id,
                    object_uri: Some(uri),
                    bytes: Some(f.bytes),
                },
                &ctx,
                format!("{}:RecordingUploaded", rec.base.id),
            )
            .to_json();
            self.store
                .commit(Tx {
                    objects: vec![obj],
                    recordings: vec![rec],
                    events: vec![ev],
                    ..Default::default()
                })
                .await?;
            self.signal.wake();
        }
        // A backend that copied rather than moved leaves the spool file behind.
        remove_if_present(f.path.clone()).await;
        Ok(())
    }

    pub async fn get(&self, tenant: Uuid, id: Uuid) -> Result<Recording, RecordingError> {
        self.store.get_recording(tenant, id).await?.ok_or(RecordingError::NotFound)
    }

    pub async fn list(
        &self,
        tenant: Uuid,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<Page<Recording>, RecordingError> {
        Ok(self.store.list_recordings(tenant, limit, cursor).await?)
    }

    /// Fetch a recording's metadata and its audio (from the linked Object).
    pub async fn open_audio(&self, tenant: Uuid, id: Uuid) -> Result<(Recording, Blob), RecordingError> {
        let rec = self.get(tenant, id).await?;
        let (_obj, blob) = self.objects.open(tenant, rec.object_id).await?;
        Ok((rec, blob))
    }
}

async fn remove_if_present(path: PathBuf) {
    match tokio::fs::remove_file(&path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(error = %e, path = %path.display(), "could not remove spooled recording");
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objectstore::{LocalObjectStore, WithRecordingsDir};
    use crate::recorder::tests::{root, tmp};
    use crate::store::MemStore;
    use tokio::io::AsyncReadExt;

    async fn read(blob: Blob) -> Vec<u8> {
        match blob {
            Blob::Bytes(b) => b,
            Blob::File(mut f) => {
                let mut v = Vec::new();
                f.read_to_end(&mut v).await.unwrap();
                v
            }
        }
    }

    async fn wait_for_one(svc: &RecordingService, tenant: Uuid) -> Recording {
        for _ in 0..500 {
            if let Some(r) = svc.list(tenant, 50, None).await.unwrap().items.pop() {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("recording was never stored");
    }

    #[tokio::test]
    async fn a_call_is_recorded_indexed_and_leaves_no_spool_file() {
        let dir = tmp("recsvc");
        let blob: Arc<dyn ObjectStore> = Arc::new(LocalObjectStore::new(&dir));
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let objects = ObjectService::new(blob.clone(), store.clone(), RelaySignal::new());
        let mut svc = RecordingService::new(objects, blob, store.clone(), RelaySignal::new());
        let (t, call) = (Uuid::now_v7(), Uuid::now_v7());
        assert!(svc.recorder(t, call).is_none(), "off until started");
        svc.start(vec![root(&dir, false)], "n".into()).unwrap();

        // 16000 bytes of "audio" → 2 seconds of G.711.
        svc.recorder(t, call).unwrap().write(&[0x7f; 16000]);
        let rec = wait_for_one(&svc, t).await;
        assert_eq!((rec.call_id, rec.bytes, rec.duration_ms), (Some(call), Some(16000), Some(2000)));
        let (_, blob) = svc.open_audio(t, rec.base.id).await.unwrap();
        assert_eq!(read(blob).await, vec![0x7f; 16000]);
        assert_eq!(store.peek_outbox(10).await.unwrap().len(), 1, "RecordingUploaded queued");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The NAS is away when a call ends: the recording waits locally, then moves over once the
    /// share is back, and storing it twice does not index it twice.
    #[tokio::test]
    async fn a_recording_made_while_the_share_was_away_is_moved_there_later() {
        let (local, nas) = (tmp("loc"), tmp("nas"));
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let target: Arc<dyn ObjectStore> = Arc::new(LocalObjectStore::recordings(&nas));
        let blob = Arc::new(WithRecordingsDir {
            default: Arc::new(LocalObjectStore::new(&local)),
            recordings: target.clone(),
        });
        let objects = ObjectService::new(blob, store.clone(), RelaySignal::new());
        let svc = RecordingService::new(objects, target, store.clone(), RelaySignal::new());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let roots = vec![root(&nas, true), root(&local, false)];
        let writer = RecordingWriter::start(roots, "n".into(), tx).unwrap();
        let t = Uuid::now_v7();
        writer.recorder(t, Uuid::now_v7()).write(b"audio");
        let f = rx.recv().await.unwrap();

        assert!(svc.store_finished(&f).await.is_err());
        assert!(f.path.exists(), "kept until it is stored");
        std::fs::create_dir(&nas).unwrap();
        svc.store_finished(&f).await.unwrap();
        svc.store_finished(&f).await.unwrap();
        assert!(!f.path.exists());
        let recs = svc.list(t, 50, None).await.unwrap().items;
        assert_eq!(recs.len(), 1);
        assert_eq!(read(svc.open_audio(t, recs[0].base.id).await.unwrap().1).await, b"audio");
        assert!(nas.join(t.to_string()).join(f.key.object_id.to_string()).exists());
        for d in [local, nas] {
            std::fs::remove_dir_all(d).ok();
        }
    }
}
