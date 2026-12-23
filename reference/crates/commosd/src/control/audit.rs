//! The record of who changed what (Volume 9 §10). Entries are only ever added.
//!
//! Each entry's `hash` covers its own content and the hash of the one before, so an entry that is
//! altered, removed or slipped in later breaks the chain from there on: [`Audit::check`].

use std::sync::Arc;

use commos_core::common::{EntityBase, Timestamp, Uuid};
use commos_core::entities::document::{AuditEntry, Document};
use commos_core::event::{Correlation, Envelope};
use commos_core::events::platform::AuditEntryRecorded;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use tokio::sync::Mutex;

use super::routing::Routing;
use crate::store::{Doc, Store, StoreError, Tx};

/// Something done.
pub struct Deed {
    pub actor: String,
    /// `extensions.create`, say.
    pub action: String,
    /// `extensions/<id>`, say.
    pub target: String,
    /// What the target is called.
    pub name: Option<String>,
    /// The version it is at now.
    pub version: Option<u64>,
}

#[derive(Clone)]
pub struct Audit {
    store: Arc<dyn Store>,
    routing: Routing,
    /// The hash of each tenant's last entry. Held while adding one, so that they form one chain.
    last: Arc<Mutex<HashMap<Uuid, String>>>,
}

#[derive(serde::Serialize)]
pub struct Checked {
    pub entries: usize,
    pub intact: bool,
    /// The first entry that is not as it was written, or that does not follow the one before.
    pub broken_at: Option<Uuid>,
}

fn hash_of(e: &AuditEntry) -> String {
    let mut h = Sha256::new();
    let parts = [
        &e.base.id.to_string(),
        &e.at.to_string(),
        &e.actor_ref,
        &e.action,
        &e.target_ref,
        e.target_name.as_deref().unwrap_or_default(),
        e.after_ref.as_deref().unwrap_or_default(),
        e.previous_hash.as_deref().unwrap_or_default(),
    ];
    for p in parts {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

impl Audit {
    pub fn new(store: Arc<dyn Store>, routing: Routing) -> Audit {
        Audit { store, routing, last: Arc::default() }
    }

    pub async fn record(&self, tenant: Uuid, deed: Deed) -> Result<(), StoreError> {
        let mut last = self.last.lock().await;
        let previous = match last.get(&tenant) {
            Some(h) => Some(h.clone()),
            None => {
                let page = self.store.list_documents(AuditEntry::TABLE, tenant, 1, Some("newest".into())).await?;
                page.items.first().and_then(|e| e["hash"].as_str()).map(str::to_string)
            }
        };
        let mut entry = AuditEntry {
            base: EntityBase::new(tenant),
            actor_ref: deed.actor,
            action: deed.action,
            target_ref: deed.target,
            target_name: deed.name,
            before_ref: None,
            after_ref: deed.version.map(|v| format!("version {v}")),
            at: Timestamp::now(),
            previous_hash: previous,
            hash: None,
        };
        let hash = hash_of(&entry);
        entry.hash = Some(hash.clone());
        let event = AuditEntryRecorded {
            audit_id: entry.base.id,
            action: entry.action.clone(),
            actor_ref: entry.actor_ref.clone(),
        };
        let event = Envelope::new(event, &Correlation::root(tenant), format!("{}:AuditEntryRecorded", entry.base.id));
        let tx = Tx { documents: vec![Doc::of(&entry)?], events: vec![event.to_json()], ..Default::default() };
        self.routing.commit(tx).await?;
        last.insert(tenant, hash);
        Ok(())
    }

    /// Go through the whole record and see that it is as it was written.
    pub async fn check(&self, tenant: Uuid) -> Result<Checked, StoreError> {
        let (mut entries, mut cursor, mut previous) = (0, None, None);
        loop {
            let page = self.store.list_documents(AuditEntry::TABLE, tenant, 200, cursor).await?;
            for e in page.items {
                entries += 1;
                let id = e["id"].as_str().and_then(|s| Uuid::parse(s).ok());
                let ok = serde_json::from_value::<AuditEntry>(e)
                    .ok()
                    .filter(|e| e.previous_hash == previous && e.hash.as_ref() == Some(&hash_of(e)));
                match ok {
                    Some(e) => previous = e.hash,
                    None => return Ok(Checked { entries, intact: false, broken_at: id }),
                }
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                // Entries cut off the end leave a whole chain, but not the one we were adding to.
                let last = self.last.lock().await.get(&tenant).cloned();
                let intact = last.is_none() || last == previous;
                return Ok(Checked { entries, intact, broken_at: None });
            }
        }
    }
}
