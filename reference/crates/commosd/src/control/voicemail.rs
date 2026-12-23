//! Voicemail (control plane) — turns a caller's captured RTP audio, left when a callee did
//! not answer, into a durable, queryable [`Voicemail`] (Volume 7; CMOS-02-DOM-013,
//! CMOS-07-SIP-044).
//!
//! Like [`RecordingService`](super::recordings::RecordingService), the media is stored
//! **as-is** — the negotiated payload (G.711 / PCMU) written byte-for-byte with **no
//! transcoding** (the pure-Rust, no-codec-libs posture; the consumer decodes). The raw μ-law
//! stream is stored as an `audio/basic` Object of `ObjectKind::Voicemail`; the [`Voicemail`]
//! links it to the mailbox owner and its originating [`Call`], and drives the
//! message-waiting indicator (MWI) the SIP plane pushes to the phone.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use commos_core::common::Uuid;
use commos_core::entities::object::ObjectKind;
use commos_core::entities::voicemail::Voicemail;
use commos_core::event::{Correlation, Envelope};
use commos_core::events::voicemail_received::VoicemailReceived;

use crate::control::objects::{ObjectError, ObjectService};
use crate::relay::RelaySignal;
use crate::store::{Page, Store, StoreError, Tx};

/// G.711 (PCMU/PCMA) is 8 kHz mono, one byte per sample → 8000 bytes per second. Used to
/// derive a voicemail's duration from its byte length.
const G711_BYTES_PER_SEC: u64 = 8000;

#[derive(Debug, thiserror::Error)]
pub enum VoicemailError {
    #[error("voicemail not found")]
    NotFound,
    #[error(transparent)]
    Object(#[from] ObjectError),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The Voicemail service. Holds the object service (for the blob) and the store (metadata).
#[derive(Clone)]
pub struct VoicemailService {
    objects: ObjectService,
    store: Arc<dyn Store>,
    signal: RelaySignal,
    mailboxes: Arc<Mutex<HashMap<Uuid, Cached>>>,
    changes: tokio::sync::broadcast::Sender<String>,
}

/// An index, and when it was read.
type Cached = (std::time::Instant, Arc<MailboxIndex>);

/// Mailbox number → its messages: id, and whether read.
type MailboxIndex = HashMap<String, Vec<(Uuid, bool)>>;

impl VoicemailService {
    pub fn new(objects: ObjectService, store: Arc<dyn Store>, signal: RelaySignal) -> Self {
        let (changes, _) = tokio::sync::broadcast::channel(256);
        VoicemailService { objects, store, signal, mailboxes: Arc::default(), changes }
    }

    /// Store captured audio as a voicemail in `mailbox` (an extension number): write the bytes (μ-law) as an
    /// `audio/basic` Object of kind `VOICEMAIL`, link it with an unread [`Voicemail`], and emit
    /// `VoicemailReceived` — all durable.
    pub async fn save(
        &self,
        tenant: Uuid,
        call_id: Uuid,
        mailbox: Option<String>,
        audio: &[u8],
    ) -> Result<Voicemail, VoicemailError> {
        // The captured payload is stored verbatim (no transcode). audio/basic == G.711 μ-law.
        let obj = self
            .objects
            .put(tenant, ObjectKind::Voicemail, Some("audio/basic".into()), audio)
            .await?;

        let mut vm = Voicemail::new(tenant, obj.base.id);
        vm.mailbox = mailbox;
        vm.call_id = Some(call_id);
        vm.duration_ms = Some(obj.bytes * 1000 / G711_BYTES_PER_SEC);

        let ctx = Correlation::root(tenant);
        let ev = Envelope::new(
            VoicemailReceived { voicemail_id: vm.base.id, user_id: vm.user_id, object_id: obj.base.id },
            &ctx,
            format!("{}:VoicemailReceived", vm.base.id),
        )
        .to_json();

        self.store
            .commit(Tx { voicemails: vec![vm.clone()], events: vec![ev], ..Default::default() })
            .await?;
        self.changed(tenant, &vm).await;
        Ok(vm)
    }

    pub async fn get(&self, tenant: Uuid, id: Uuid) -> Result<Voicemail, VoicemailError> {
        self.store.get_voicemail(tenant, id).await?.ok_or(VoicemailError::NotFound)
    }

    pub async fn list(
        &self,
        tenant: Uuid,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<Page<Voicemail>, VoicemailError> {
        Ok(self.store.list_voicemails(tenant, limit, cursor).await?)
    }

    /// Fetch a voicemail's metadata and its audio bytes (from the linked Object).
    pub async fn get_audio(
        &self,
        tenant: Uuid,
        id: Uuid,
    ) -> Result<(Voicemail, Vec<u8>), VoicemailError> {
        let vm = self.get(tenant, id).await?;
        let (_obj, bytes) = self.objects.get_bytes(tenant, vm.object_id).await?;
        Ok((vm, bytes))
    }

    /// Mark a voicemail read (the mailbox owner has listened to it). Idempotent: an
    /// already-read voicemail is returned unchanged with no write (SD-card longevity).
    pub async fn mark_read(&self, tenant: Uuid, id: Uuid) -> Result<Voicemail, VoicemailError> {
        let mut vm = self.get(tenant, id).await?;
        if vm.mark_read() {
            self.store
                .commit(Tx { voicemails: vec![vm.clone()], ..Default::default() })
                .await?;
            self.changed(tenant, &vm).await;
        }
        Ok(vm)
    }

    /// The mailbox a voicemail is in.
    pub async fn mailbox_of(&self, tenant: Uuid, vm: &Voicemail) -> Result<Option<String>, StoreError> {
        if vm.mailbox.is_some() {
            return Ok(vm.mailbox.clone());
        }
        let Some(call_id) = vm.call_id else { return Ok(None) };
        let call = self.store.get_call(tenant, call_id).await?;
        Ok(call.and_then(|c| user_part(&c.to_ref).map(str::to_string)))
    }

    /// All voicemails for the extension `number`'s mailbox, ordered for dial-in playback:
    /// **unheard (new) first**, and newest-first within each group.
    pub async fn list_for_mailbox(&self, tenant: Uuid, number: &str) -> Result<Vec<Voicemail>, VoicemailError> {
        let index = self.index(tenant).await?;
        let mut msgs = Vec::new();
        for id in index.get(&number.to_ascii_lowercase()).into_iter().flatten() {
            // One can have been deleted since the index was built.
            msgs.extend(self.store.get_voicemail(tenant, id.0).await?);
        }
        // UUIDv7 ids sort by creation time.
        msgs.sort_by_key(|v| (v.read, std::cmp::Reverse(v.base.id.to_string())));
        Ok(msgs)
    }

    /// Which messages are in which mailbox, and whether each is read. Phones ask for their count
    /// every time they re-register, so it is kept rather than searched for.
    async fn index(&self, tenant: Uuid) -> Result<Arc<MailboxIndex>, VoicemailError> {
        /// Longest a message taken or read through another node can go unnoticed.
        const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(30);
        if let Some((at, idx)) = self.mailboxes.lock().expect("mailbox index").get(&tenant) {
            if at.elapsed() < MAX_AGE {
                return Ok(idx.clone());
            }
        }
        let started = std::time::Instant::now();
        let mut idx = MailboxIndex::new();
        let mut cursor = None;
        loop {
            let page = self.store.list_voicemails(tenant, 200, cursor).await?;
            for vm in page.items {
                if let Some(number) = self.mailbox_of(tenant, &vm).await? {
                    idx.entry(number.to_ascii_lowercase()).or_default().push((vm.base.id, vm.read));
                }
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let idx = Arc::new(idx);
        self.mailboxes.lock().expect("mailbox index").insert(tenant, (started, idx.clone()));
        Ok(idx)
    }

    /// Forget the index: a message was taken, read or deleted.
    async fn changed(&self, tenant: Uuid, vm: &Voicemail) {
        self.mailboxes.lock().expect("mailbox index").remove(&tenant);
        self.signal.wake();
        if let Ok(Some(mailbox)) = self.mailbox_of(tenant, vm).await {
            let _ = self.changes.send(mailbox);
        }
    }

    /// The mailboxes whose messages change, as they do.
    pub fn watch(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.changes.subscribe()
    }

    /// Permanently delete a voicemail: remove its audio Object bytes and its metadata row. Used
    /// when the mailbox owner presses delete during `*97` retrieval. Idempotent-ish: a missing
    /// voicemail is reported as `NotFound`.
    pub async fn delete(&self, tenant: Uuid, id: Uuid) -> Result<(), VoicemailError> {
        let vm = self.get(tenant, id).await?;
        // Delete the blob first; a leftover row with no object is worse than an orphaned blob.
        let _ = self.store.delete_object(tenant, vm.object_id).await?;
        if !self.store.delete_voicemail(tenant, id).await? {
            return Err(VoicemailError::NotFound);
        }
        self.changed(tenant, &vm).await;
        Ok(())
    }

    /// Summarise a mailbox for the message-waiting indicator (MWI): `(new, old)` = unread and
    /// read voicemail counts for the extension `number` (drives `Voice-Message: new/old`).
    pub async fn mailbox_summary(&self, tenant: Uuid, number: &str) -> Result<(u32, u32), VoicemailError> {
        let index = self.index(tenant).await?;
        let msgs = index.get(&number.to_ascii_lowercase()).map_or(&[][..], |v| v);
        let old = msgs.iter().filter(|m| m.1).count() as u32;
        Ok((msgs.len() as u32 - old, old))
    }
}

/// The user-part of a SIP URI: `sip:200@example.com` → `200`. Tolerates a leading `<` and the
/// `sip:`/`sips:`/`tel:` schemes; returns `None` for a domain-only URI (no `@`).
fn user_part(uri: &str) -> Option<&str> {
    let s = uri
        .trim()
        .trim_start_matches('<')
        .trim_start_matches("sips:")
        .trim_start_matches("sip:")
        .trim_start_matches("tel:");
    let user = s.split_once('@')?.0.trim();
    (!user.is_empty()).then_some(user)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objectstore::{LocalObjectStore, ObjectStore};
    use crate::store::MemStore;

    fn svc() -> (VoicemailService, Arc<dyn Store>) {
        let root = std::env::temp_dir().join(format!("commos-vm-{}", Uuid::now_v7()));
        let blob: Arc<dyn ObjectStore> = Arc::new(LocalObjectStore::new(root));
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let objects = ObjectService::new(blob, store.clone(), RelaySignal::new());
        (VoicemailService::new(objects, store.clone(), RelaySignal::new()), store)
    }

    #[tokio::test]
    async fn save_links_mailbox_object_and_derives_duration() {
        let (vm_svc, store) = svc();
        let t = Uuid::now_v7();
        let call = Uuid::now_v7();
        // 16000 bytes of "audio" → 2 seconds of G.711.
        let audio = vec![0x7fu8; 16000];
        let vm = vm_svc.save(t, call, Some("200".into()), &audio).await.unwrap();
        assert_eq!(vm.call_id, Some(call));
        // The call dialled somebody else (say, a menu); the message is still in 200's mailbox.
        assert_eq!(vm_svc.mailbox_summary(t, "200").await.unwrap(), (1, 0));
        assert_eq!(vm.duration_ms, Some(2000));
        assert!(!vm.read);

        // The audio round-trips through the object store.
        let (_v, bytes) = vm_svc.get_audio(t, vm.base.id).await.unwrap();
        assert_eq!(bytes.len(), 16000);
        assert_eq!(vm_svc.list(t, 50, None).await.unwrap().items.len(), 1);
        // A VoicemailReceived event was queued.
        assert_eq!(store.peek_outbox(10).await.unwrap().len(), 1);
    }

    /// Persist an inbound Call to `to` so `mailbox_summary` can match voicemails by the
    /// dialled callee's SIP user-part.
    async fn seed_call(store: &Arc<dyn Store>, tenant: Uuid, to: &str) -> Uuid {
        use commos_core::entities::call::{Call, Direction};
        let call = Call::originate(tenant, Direction::Inbound, "sip:caller@x", to);
        let id = call.base.id;
        store.commit(Tx { calls: vec![call], ..Default::default() }).await.unwrap();
        id
    }

    #[tokio::test]
    async fn mark_read_is_idempotent_and_updates_summary() {
        let (vm_svc, store) = svc();
        let t = Uuid::now_v7();
        let call = seed_call(&store, t, "sip:200@host").await;
        let vm = vm_svc.save(t, call, None, &[0u8; 8000]).await.unwrap();
        assert_eq!(vm_svc.mailbox_summary(t, "200").await.unwrap(), (1, 0));

        let read = vm_svc.mark_read(t, vm.base.id).await.unwrap();
        assert!(read.read);
        assert_eq!(read.base.version, 1);
        assert_eq!(vm_svc.mailbox_summary(t, "200").await.unwrap(), (0, 1));

        // A second mark is a no-op: version stays 1.
        let again = vm_svc.mark_read(t, vm.base.id).await.unwrap();
        assert_eq!(again.base.version, 1);
    }

    #[tokio::test]
    async fn list_for_mailbox_orders_unheard_first_and_deletes() {
        let (vm_svc, store) = svc();
        let t = Uuid::now_v7();
        // Three messages for mailbox 200; mark the first read so ordering can be checked.
        let c1 = seed_call(&store, t, "sip:200@host").await;
        let c2 = seed_call(&store, t, "sip:200@host").await;
        let c3 = seed_call(&store, t, "sip:201@host").await; // different mailbox
        let first = vm_svc.save(t, c1, None, &[0u8; 8000]).await.unwrap();
        let second = vm_svc.save(t, c2, None, &[0u8; 8000]).await.unwrap();
        vm_svc.save(t, c3, None, &[0u8; 8000]).await.unwrap();
        vm_svc.mark_read(t, first.base.id).await.unwrap();

        let msgs = vm_svc.list_for_mailbox(t, "200").await.unwrap();
        // Only mailbox 200's two messages, unheard (second) before read (first).
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].base.id, second.base.id);
        assert!(!msgs[0].read);
        assert_eq!(msgs[1].base.id, first.base.id);
        assert!(msgs[1].read);

        // Delete removes the row and its audio, and drops it from the mailbox summary.
        vm_svc.delete(t, second.base.id).await.unwrap();
        assert_eq!(vm_svc.list_for_mailbox(t, "200").await.unwrap().len(), 1);
        assert!(vm_svc.get_audio(t, second.base.id).await.is_err());
        // Deleting a missing voicemail is a NotFound.
        assert!(matches!(vm_svc.delete(t, second.base.id).await, Err(VoicemailError::NotFound)));
    }

    #[tokio::test]
    async fn summary_is_scoped_to_the_dialled_mailbox() {
        let (vm_svc, store) = svc();
        let t = Uuid::now_v7();
        let call_200a = seed_call(&store, t, "sip:200@host").await;
        let call_201 = seed_call(&store, t, "sip:201@elsewhere").await;
        let call_200b = seed_call(&store, t, "<sip:200@host:5060>").await;
        vm_svc.save(t, call_200a, None, &[0u8; 8000]).await.unwrap();
        vm_svc.save(t, call_201, None, &[0u8; 8000]).await.unwrap();
        vm_svc.save(t, call_200b, None, &[0u8; 8000]).await.unwrap();
        // Two mailbox-200 voicemails (matched across differing hosts/brackets), one for 201.
        assert_eq!(vm_svc.mailbox_summary(t, "200").await.unwrap(), (2, 0));
        assert_eq!(vm_svc.mailbox_summary(t, "201").await.unwrap(), (1, 0));
        assert_eq!(vm_svc.mailbox_summary(t, "999").await.unwrap(), (0, 0));
    }
}
