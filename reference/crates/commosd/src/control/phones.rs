//! Phones coming and going, told to whoever is listening. One that merely renews its registration
//! has done neither.

use std::sync::Arc;

use commos_core::common::Uuid;
use commos_core::entities::extension::Extension;
use commos_core::events::platform::{RegistrationLost, RegistrationSucceeded};

use super::cache::Cached;
use super::registrations::{Registration, RegistrationRegistry};
use super::routing::Routing;
use crate::store::{Store, StoreError};

#[derive(Clone)]
pub struct Phones {
    store: Arc<dyn Store>,
    routing: Routing,
    registrations: RegistrationRegistry,
    /// Extension number → the phone it is on.
    devices: Cached<(String, Uuid)>,
}

impl Phones {
    pub fn new(store: Arc<dyn Store>, routing: Routing, registrations: RegistrationRegistry) -> Phones {
        Phones { store, routing, registrations, devices: Cached::default() }
    }

    async fn load(&self, tenant: Uuid) -> Result<Vec<(String, Uuid)>, StoreError> {
        let mut by_mac = std::collections::HashMap::new();
        let mut cursor = None;
        loop {
            let page = self.store.list_devices(tenant, 200, cursor).await?;
            by_mac.extend(page.items.into_iter().filter_map(|d| Some((d.mac?, d.base.id))));
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        let mut phones = Vec::new();
        loop {
            let page = self.store.list_extensions(tenant, 200, cursor).await?;
            let phone = |e: Extension| Some((e.number.clone(), *by_mac.get(e.phone_mac()?)?));
            phones.extend(page.items.into_iter().filter_map(phone));
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(phones);
            }
        }
    }

    /// The extension a phone is.
    pub async fn number_of(&self, tenant: Uuid, device: Uuid) -> Option<String> {
        let phones = self.load(tenant).await.ok()?;
        phones.into_iter().find(|(_, d)| *d == device).map(|(n, _)| n)
    }

    async fn device(&self, reg: &Registration) -> Uuid {
        let phones = self.devices.get(reg.tenant_id, || self.load(reg.tenant_id)).await.unwrap_or_default();
        phones.iter().find(|(n, _)| n == reg.user()).map_or(reg.id, |(_, id)| *id)
    }

    /// A phone has registered that was not there before.
    pub async fn came(&self, reg: &Registration, from: std::net::IpAddr) {
        let event = RegistrationSucceeded {
            device_id: self.device(reg).await,
            extension: reg.user().to_string(),
            source_ip: Some(from.to_string()),
            expires_at: reg.expires_at,
        };
        if let Err(e) = self.routing.note(reg.tenant_id, event).await {
            tracing::warn!(error = %e, "cannot record that a phone came on line");
        }
    }

    pub async fn left(&self, reg: &Registration) {
        tracing::warn!(extension = reg.user(), "a phone has gone off line");
        let event = RegistrationLost {
            device_id: self.device(reg).await,
            extension: reg.user().to_string(),
            last_seen_at: reg.renewed_at,
        };
        if let Err(e) = self.routing.note(reg.tenant_id, event).await {
            tracing::warn!(error = %e, "cannot record that a phone went off line");
        }
    }

    /// Notice those that have stopped renewing.
    pub async fn sweep(&self) {
        for reg in self.registrations.take_expired() {
            self.left(&reg).await;
        }
    }
}
