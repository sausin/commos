//! PSTN / SIP trunking (control plane) — config CRUD for carriers, gateways, trunks, and DIDs,
//! plus the routing lookups the SIP plane uses to place outbound calls and route inbound DIDs.
//!
//! These are *configuration* entities (peers of Queue/Extension, CMOS-02-DOM-100): create/
//! update/delete persist the entity with no event (no `*Created` exists in the frozen catalogue).
//! Whether a gateway answers is observed by the SIP plane, which reports it here:
//! `GatewayOffline`/`GatewayRecovered`, and [`LinesStatus`] for what an operator needs to know.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use commos_core::common::Uuid;
use commos_core::event::{Correlation, Envelope};
use commos_core::events::platform::{GatewayOffline, GatewayRecovered};
use commos_core::entities::carrier::{Carrier, CarrierKind};
use commos_core::entities::did::Did;
use commos_core::entities::gateway::{Gateway, GatewayHealth, GatewayKind};
use commos_core::entities::trunk::Trunk;

use crate::relay::RelaySignal;
use crate::store::{Page, Store, StoreError, Tx};

#[derive(Debug, thiserror::Error)]
pub enum TrunkingError {
    #[error("entity not found")]
    NotFound,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// How logging in to a carrier went.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Login {
    /// It takes no login, or has not been tried.
    #[default]
    None,
    Ok,
    NoAnswer,
    /// Refused, with the SIP status.
    Refused(u16),
}

/// How a gateway is doing right now.
#[derive(Clone, Debug, Default)]
pub struct LineStatus {
    pub answering: bool,
    pub login: Login,
    /// What is wrong, in words.
    pub problem: Option<String>,
}

/// The state of every gateway being watched. Kept in memory: it is about now.
#[derive(Clone, Default)]
pub struct LinesStatus(Arc<Mutex<HashMap<Uuid, LineStatus>>>);

impl LinesStatus {
    pub fn set(&self, gateway: Uuid, status: LineStatus) {
        self.0.lock().expect("line status").insert(gateway, status);
    }
    pub fn remove(&self, gateway: Uuid) {
        self.0.lock().expect("line status").remove(&gateway);
    }
    pub fn get(&self, gateway: Uuid) -> Option<LineStatus> {
        self.0.lock().expect("line status").get(&gateway).cloned()
    }
}

/// The trunking service. Stateless between requests — all state lives in the [`Store`].
#[derive(Clone)]
pub struct TrunkingService {
    store: Arc<dyn Store>,
    signal: RelaySignal,
    /// How each gateway is doing, as the SIP plane sees it.
    pub status: LinesStatus,
}

impl TrunkingService {
    pub fn new(store: Arc<dyn Store>, signal: RelaySignal) -> Self {
        TrunkingService { store, signal, status: LinesStatus::default() }
    }

    // ---- Carriers ---------------------------------------------------------------------------

    pub async fn create_carrier(
        &self,
        tenant: Uuid,
        name: String,
        kind: CarrierKind,
        rating_profile_id: Option<Uuid>,
    ) -> Result<Carrier, TrunkingError> {
        let mut c = Carrier::new(tenant, name, kind);
        c.rating_profile_id = rating_profile_id;
        self.commit_carrier(c.clone()).await?;
        Ok(c)
    }
    pub async fn get_carrier(&self, tenant: Uuid, id: Uuid) -> Result<Carrier, TrunkingError> {
        self.store.get_carrier(tenant, id).await?.ok_or(TrunkingError::NotFound)
    }
    pub async fn list_carriers(&self, tenant: Uuid, limit: usize, cursor: Option<String>) -> Result<Page<Carrier>, TrunkingError> {
        Ok(self.store.list_carriers(tenant, limit, cursor).await?)
    }
    pub async fn delete_carrier(&self, tenant: Uuid, id: Uuid) -> Result<(), TrunkingError> {
        self.store.delete_carrier(tenant, id).await?.then_some(()).ok_or(TrunkingError::NotFound)
    }
    pub async fn rename_carrier(&self, tenant: Uuid, id: Uuid, name: String) -> Result<Carrier, TrunkingError> {
        let mut c = self.get_carrier(tenant, id).await?;
        c.name = name;
        c.base.touch();
        self.commit_carrier(c.clone()).await?;
        Ok(c)
    }
    async fn commit_carrier(&self, c: Carrier) -> Result<(), TrunkingError> {
        self.store.commit(Tx { carriers: vec![c], ..Default::default() }).await?;
        self.signal.wake();
        Ok(())
    }

    // ---- Gateways ---------------------------------------------------------------------------

    pub async fn create_gateway(
        &self,
        tenant: Uuid,
        carrier_id: Uuid,
        kind: GatewayKind,
        address: Option<String>,
        health: GatewayHealth,
    ) -> Result<Gateway, TrunkingError> {
        let g = Gateway {
            base: commos_core::common::EntityBase::new(tenant),
            carrier_id,
            kind,
            address,
            health,
            enabled: None,
        };
        self.store.commit(Tx { gateways: vec![g.clone()], ..Default::default() }).await?;
        self.signal.wake();
        Ok(g)
    }
    pub async fn get_gateway(&self, tenant: Uuid, id: Uuid) -> Result<Gateway, TrunkingError> {
        self.store.get_gateway(tenant, id).await?.ok_or(TrunkingError::NotFound)
    }
    pub async fn list_gateways(&self, tenant: Uuid, limit: usize, cursor: Option<String>) -> Result<Page<Gateway>, TrunkingError> {
        Ok(self.store.list_gateways(tenant, limit, cursor).await?)
    }
    /// Change a gateway: only what is given.
    pub async fn update_gateway(
        &self,
        tenant: Uuid,
        id: Uuid,
        address: Option<String>,
        enabled: Option<bool>,
        health: Option<GatewayHealth>,
    ) -> Result<Gateway, TrunkingError> {
        let mut g = self.get_gateway(tenant, id).await?;
        g.address = address.or(g.address);
        g.enabled = enabled.or(g.enabled);
        g.health = health.unwrap_or(g.health);
        g.base.touch();
        self.store.commit(Tx { gateways: vec![g.clone()], ..Default::default() }).await?;
        self.signal.wake();
        Ok(g)
    }
    /// Record whether a gateway answers. Returns whether that is news.
    pub async fn observe_health(&self, tenant: Uuid, id: Uuid, health: GatewayHealth) -> Result<bool, TrunkingError> {
        let mut g = self.get_gateway(tenant, id).await?;
        if g.health == health {
            return Ok(false);
        }
        g.health = health;
        g.base.touch();
        let ctx = Correlation::root(tenant);
        let key = format!("{id}:health:{}", g.base.version);
        let event = match health {
            GatewayHealth::Online => Envelope::new(GatewayRecovered { gateway_id: id }, &ctx, key).to_json(),
            GatewayHealth::Offline => Envelope::new(GatewayOffline { gateway_id: id }, &ctx, key).to_json(),
        };
        self.store.commit(Tx { gateways: vec![g], events: vec![event], ..Default::default() }).await?;
        self.signal.wake();
        Ok(true)
    }
    pub async fn delete_gateway(&self, tenant: Uuid, id: Uuid) -> Result<(), TrunkingError> {
        self.store.delete_gateway(tenant, id).await?.then_some(()).ok_or(TrunkingError::NotFound)
    }

    // ---- Trunks -----------------------------------------------------------------------------

    pub async fn create_trunk(
        &self,
        tenant: Uuid,
        carrier_id: Uuid,
        channels_max: Option<i64>,
        codecs: Vec<String>,
        auth: Option<serde_json::Value>,
    ) -> Result<Trunk, TrunkingError> {
        let mut t = Trunk::new(tenant, carrier_id);
        t.channels_max = channels_max;
        t.codecs = codecs;
        t.auth = auth;
        self.store.commit(Tx { trunks: vec![t.clone()], ..Default::default() }).await?;
        self.signal.wake();
        Ok(t)
    }
    pub async fn get_trunk(&self, tenant: Uuid, id: Uuid) -> Result<Trunk, TrunkingError> {
        self.store.get_trunk(tenant, id).await?.ok_or(TrunkingError::NotFound)
    }
    pub async fn list_trunks(&self, tenant: Uuid, limit: usize, cursor: Option<String>) -> Result<Page<Trunk>, TrunkingError> {
        Ok(self.store.list_trunks(tenant, limit, cursor).await?)
    }
    /// Change a trunk: only what is given. Within `auth`, settings that are not mentioned stay as they
    /// are, and `null` removes one, so that the password need not be sent to change something else.
    pub async fn update_trunk(
        &self,
        tenant: Uuid,
        id: Uuid,
        channels_max: Option<i64>,
        codecs: Option<Vec<String>>,
        auth: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Trunk, TrunkingError> {
        let mut t = self.get_trunk(tenant, id).await?;
        t.channels_max = channels_max.or(t.channels_max);
        t.codecs = codecs.unwrap_or(t.codecs);
        if let Some(changes) = auth {
            let mut now = t.auth.take().and_then(|a| a.as_object().cloned()).unwrap_or_default();
            now.extend(changes);
            now.retain(|_, v| !v.is_null());
            t.auth = (!now.is_empty()).then(|| now.into());
        }
        t.base.touch();
        self.store.commit(Tx { trunks: vec![t.clone()], ..Default::default() }).await?;
        self.signal.wake();
        Ok(t)
    }
    pub async fn delete_trunk(&self, tenant: Uuid, id: Uuid) -> Result<(), TrunkingError> {
        self.store.delete_trunk(tenant, id).await?.then_some(()).ok_or(TrunkingError::NotFound)
    }

    // ---- DIDs -------------------------------------------------------------------------------

    pub async fn create_did(
        &self,
        tenant: Uuid,
        e164: String,
        carrier_id: Uuid,
        destination_ref: String,
    ) -> Result<Did, TrunkingError> {
        let d = Did::new(tenant, e164, carrier_id, destination_ref);
        self.store.commit(Tx { dids: vec![d.clone()], ..Default::default() }).await?;
        self.signal.wake();
        Ok(d)
    }
    pub async fn get_did(&self, tenant: Uuid, id: Uuid) -> Result<Did, TrunkingError> {
        self.store.get_did(tenant, id).await?.ok_or(TrunkingError::NotFound)
    }
    pub async fn list_dids(&self, tenant: Uuid, limit: usize, cursor: Option<String>) -> Result<Page<Did>, TrunkingError> {
        Ok(self.store.list_dids(tenant, limit, cursor).await?)
    }
    /// Change where a number's calls go, or which carrier it is with.
    pub async fn update_did(
        &self,
        tenant: Uuid,
        id: Uuid,
        carrier_id: Option<Uuid>,
        destination_ref: Option<String>,
    ) -> Result<Did, TrunkingError> {
        let mut d = self.get_did(tenant, id).await?;
        d.carrier_id = carrier_id.unwrap_or(d.carrier_id);
        d.destination_ref = destination_ref.unwrap_or(d.destination_ref);
        d.base.touch();
        self.store.commit(Tx { dids: vec![d.clone()], ..Default::default() }).await?;
        self.signal.wake();
        Ok(d)
    }
    pub async fn delete_did(&self, tenant: Uuid, id: Uuid) -> Result<(), TrunkingError> {
        self.store.delete_did(tenant, id).await?.then_some(()).ok_or(TrunkingError::NotFound)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemStore;

    fn svc() -> TrunkingService {
        TrunkingService::new(Arc::new(MemStore::new()), RelaySignal::new())
    }

    #[tokio::test]
    async fn carrier_gateway_trunk_did_crud() {
        let s = svc();
        let t = Uuid::now_v7();
        let carrier = s.create_carrier(t, "Acme".into(), CarrierKind::SipTrunk, None).await.unwrap();
        let gw = s
            .create_gateway(t, carrier.base.id, GatewayKind::Sip, Some("gw.acme:5060".into()), GatewayHealth::Online)
            .await
            .unwrap();
        let auth = serde_json::json!({"username": "u", "password": "p", "caller_id": "+1"});
        let trunk = s.create_trunk(t, carrier.base.id, Some(30), vec!["PCMU".into()], Some(auth)).await.unwrap();
        let change = serde_json::json!({"username": "v", "caller_id": null}).as_object().cloned();
        let trunk = s.update_trunk(t, trunk.base.id, None, None, change).await.unwrap();
        assert_eq!(trunk.credentials(), Some(("v".into(), "p".into())), "the password is kept");
        assert_eq!((trunk.caller_id(), trunk.channels_max), (None, Some(30)));
        let did = s.create_did(t, "+14155550100".into(), carrier.base.id, "sip:200@host".into()).await.unwrap();

        assert_eq!(s.list_carriers(t, 50, None).await.unwrap().items.len(), 1);
        assert_eq!(s.list_gateways(t, 50, None).await.unwrap().items.len(), 1);
        assert_eq!(s.list_trunks(t, 50, None).await.unwrap().items.len(), 1);
        assert_eq!(s.get_did(t, did.base.id).await.unwrap().destination_ref, "sip:200@host");

        assert!(s.observe_health(t, gw.base.id, GatewayHealth::Offline).await.unwrap());
        assert!(!s.observe_health(t, gw.base.id, GatewayHealth::Offline).await.unwrap(), "no news");
        let off = s.update_gateway(t, gw.base.id, Some("new.acme".into()), Some(false), None).await.unwrap();
        assert_eq!((off.health, off.is_enabled(), off.base.version), (GatewayHealth::Offline, false, 2));

        s.delete_did(t, did.base.id).await.unwrap();
        assert!(matches!(s.get_did(t, did.base.id).await, Err(TrunkingError::NotFound)));
    }

    #[tokio::test]
    async fn reads_are_tenant_scoped() {
        let s = svc();
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let c = s.create_carrier(a, "A".into(), CarrierKind::Pstn, None).await.unwrap();
        assert!(matches!(s.get_carrier(b, c.base.id).await, Err(TrunkingError::NotFound)));
    }
}
