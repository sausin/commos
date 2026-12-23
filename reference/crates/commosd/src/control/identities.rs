//! Knowing who somebody is: PINs, and the [`Identity`] that a right one gets them.
//!
//! PINs are kept as a keyed hash, so what is in the database is no use without the key beside it.
//! No two users have the same PIN, so on a phone the PIN alone says who it is.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use commos_core::common::{EntityBase, Timestamp, Uuid};
use commos_core::entities::document::{AssuranceLevel, AuthMethod, Identity, IdentityState};
use commos_core::entities::user::{User, UserState};
use commos_core::event::{Correlation, Envelope, EventPayload};
use commos_core::events::platform::{
    AuthenticationFailed, AuthenticationSucceeded, IdentityAuthenticated, IdentityExpired, IdentityRevoked,
};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use super::lockout::Lockout;
use super::routing::Routing;
use crate::store::{Doc, Store, StoreError, Tx};

/// How a user proves who they are, where, and for how long that is to be believed.
pub struct Claim {
    pub method: AuthMethod,
    /// Whose PIN it should be, if they said.
    pub user: Option<Uuid>,
    pub device: Option<Uuid>,
    pub pin: String,
    /// Where they are asking from, which is what has to wait after too many wrong ones.
    pub from: String,
    pub lasting: Duration,
}

#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("not recognised")]
    Wrong,
    #[error("too many wrong answers; try again in {} seconds", .0.as_secs() + 1)]
    Wait(Duration),
    #[error("only PIN is set up here")]
    Unsupported,
    #[error("a PIN is 4 to 12 digits")]
    BadPin,
    #[error("that PIN cannot be used; choose another")]
    Taken,
    #[error("no such user")]
    NoSuchUser,
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Clone)]
pub struct Identities {
    store: Arc<dyn Store>,
    routing: Routing,
    key: Arc<[u8]>,
    lockout: Lockout<(Uuid, String)>,
    /// Those in force.
    live: Arc<Mutex<HashMap<Uuid, Identity>>>,
}

fn event<E: EventPayload>(tenant: Uuid, e: E) -> serde_json::Value {
    let key = format!("{}:{}:{}", e.subject(), E::TYPE, Uuid::now_v7());
    Envelope::new(e, &Correlation::root(tenant), key).to_json()
}

/// Where a user's PIN is kept.
fn of_user(user: Uuid) -> String {
    format!("pin:{user}")
}

/// Where the user a PIN belongs to is kept.
fn owner_of(hash: &str) -> String {
    format!("pin-of:{hash}")
}

/// What is kept there when there is none. These share a table with SIP passwords, so it must not
/// be anything that could be guessed and logged in with.
fn nothing() -> String {
    format!("none:{}{}", Uuid::now_v7(), Uuid::now_v7())
}

impl Identities {
    pub fn new(store: Arc<dyn Store>, routing: Routing, key: &[u8]) -> Identities {
        Identities { store, routing, key: key.into(), lockout: Lockout::default(), live: Arc::default() }
    }

    fn hash(&self, tenant: Uuid, pin: &str) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.key).expect("a key of any length will do");
        mac.update(tenant.to_string().as_bytes());
        mac.update(pin.as_bytes());
        mac.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
    }

    async fn owner(&self, tenant: Uuid, hash: &str) -> Result<Option<Uuid>, StoreError> {
        let owner = self.store.get_sip_credential(tenant, &owner_of(hash)).await?;
        Ok(owner.and_then(|o| Uuid::parse(&o).ok()))
    }

    pub async fn has_pin(&self, tenant: Uuid, user: Uuid) -> Result<bool, StoreError> {
        let kept = self.store.get_sip_credential(tenant, &of_user(user)).await?;
        Ok(kept.is_some_and(|k| !k.starts_with("none:")))
    }

    /// Give a user a PIN, or take it away.
    pub async fn set_pin(&self, tenant: Uuid, user: Uuid, pin: Option<&str>) -> Result<(), IdentityError> {
        self.store.get_user(tenant, user).await?.ok_or(IdentityError::NoSuchUser)?;
        let new = match pin {
            Some(p) if !(4..=12).contains(&p.len()) || !p.bytes().all(|b| b.is_ascii_digit()) => {
                return Err(IdentityError::BadPin);
            }
            Some(p) => Some(self.hash(tenant, p)),
            None => None,
        };
        if let Some(h) = &new {
            if self.owner(tenant, h).await?.is_some_and(|o| o != user) {
                return Err(IdentityError::Taken);
            }
        }
        let old = self.store.get_sip_credential(tenant, &of_user(user)).await?;
        if let Some(old) = old.filter(|o| !o.starts_with("none:") && Some(o) != new.as_ref()) {
            self.store.put_sip_credential(tenant, &owner_of(&old), &nothing()).await?;
        }
        if let Some(h) = &new {
            self.store.put_sip_credential(tenant, &owner_of(h), &user.to_string()).await?;
        }
        self.store.put_sip_credential(tenant, &of_user(user), &new.unwrap_or_else(nothing)).await?;
        Ok(())
    }

    async fn whose(&self, tenant: Uuid, claim: &Claim) -> Result<Option<User>, StoreError> {
        let Some(owner) = self.owner(tenant, &self.hash(tenant, &claim.pin)).await? else { return Ok(None) };
        if claim.user.is_some_and(|u| u != owner) {
            return Ok(None);
        }
        Ok(self.store.get_user(tenant, owner).await?.filter(|u| u.state == UserState::Active))
    }

    pub async fn authenticate(&self, tenant: Uuid, claim: Claim) -> Result<Identity, IdentityError> {
        if claim.method != AuthMethod::Pin {
            return Err(IdentityError::Unsupported);
        }
        let method = claim.method.to_string();
        let from = (tenant, claim.from.clone());
        if let Some(wait) = self.lockout.wait(&from) {
            return Err(IdentityError::Wait(wait));
        }
        let Some(user) = self.whose(tenant, &claim).await? else {
            self.lockout.wrong(from);
            tracing::warn!(from = %claim.from, "wrong PIN");
            let failed = AuthenticationFailed { user_id: claim.user, method, reason: "not recognised".into() };
            self.routing.note(tenant, failed).await?;
            return Err(IdentityError::Wrong);
        };
        self.lockout.right(&from);
        let until = Timestamp::now().into_offset() + claim.lasting;
        let identity = Identity {
            base: EntityBase::new(tenant),
            user_id: user.base.id,
            device_id: claim.device,
            method: claim.method,
            state: IdentityState::Active,
            assurance_level: AssuranceLevel::Low,
            expires_at: Some(Timestamp::from_offset(until)),
        };
        let (identity_id, user_id) = (identity.base.id, identity.user_id);
        let events = vec![
            event(tenant, AuthenticationSucceeded { identity_id, user_id, method: method.clone() }),
            event(tenant, IdentityAuthenticated {
                identity_id,
                user_id,
                device_id: identity.device_id,
                method,
                assurance_level: identity.assurance_level.to_string(),
            }),
        ];
        self.routing.commit(Tx { documents: vec![Doc::of(&identity)?], events, ..Default::default() }).await?;
        self.live.lock().expect("identities").insert(identity_id, identity.clone());
        Ok(identity)
    }

    async fn end(&self, mut identity: Identity, state: IdentityState) {
        let (tenant, identity_id) = (identity.base.tenant_id, identity.base.id);
        identity.state = state;
        identity.base.touch();
        let event = match state {
            IdentityState::Revoked => event(tenant, IdentityRevoked { identity_id, reason: Some("user".into()) }),
            _ => event(tenant, IdentityExpired { identity_id }),
        };
        let saved = match Doc::of(&identity) {
            Ok(doc) => self.routing.commit(Tx { documents: vec![doc], events: vec![event], ..Default::default() }).await,
            Err(e) => Err(e),
        };
        if let Err(e) = saved {
            tracing::warn!(error = %e, "cannot record the end of an identity");
        }
    }

    fn take(&self, which: impl Fn(&Identity) -> bool) -> Vec<Identity> {
        let mut live = self.live.lock().expect("identities");
        let ids: Vec<Uuid> = live.iter().filter(|(_, i)| which(i)).map(|(id, _)| *id).collect();
        ids.iter().filter_map(|id| live.remove(id)).collect()
    }

    /// Stop believing in those whose time is up.
    pub async fn expire(&self) {
        let now = Timestamp::now();
        for i in self.take(|i| i.expires_at.is_some_and(|t| t <= now)) {
            self.end(i, IdentityState::Expired).await;
        }
    }

    /// Stop believing in a user, who may no longer use the platform.
    pub async fn revoke(&self, tenant: Uuid, user: Uuid) {
        for i in self.take(|i| i.base.tenant_id == tenant && i.user_id == user) {
            self.end(i, IdentityState::Revoked).await;
        }
    }
}
