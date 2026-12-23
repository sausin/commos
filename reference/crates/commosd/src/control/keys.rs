//! API keys: how another program signs in, such as a hotel's booking system or an assistant that
//! speaks MCP. Each has a name, may do only what it was given, and can be withdrawn.
//!
//! A key is `cmos_` and, in base64url, the organisation it is for, its own id and 32 random bytes.
//! Only a hash of it is kept, so it can be shown just once. The hash needs no salt or slowness: what
//! it hides cannot be guessed.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use commos_core::common::{EntityBase, Timestamp, Uuid};
use commos_core::entities::document::{ApiKey, Document};
use sha2::{Digest, Sha256};

use crate::store::{Doc, Store, StoreError, Tx};

pub const PREFIX: &str = "cmos_";

/// What a key can be allowed to do. Left out are the box's own affairs, and giving out permissions:
/// a key must not be able to make a stronger one.
pub const CAPABILITIES: &[&str] = &[
    "desks.manage", "calls.view", "calls.originate", "calls.control", "voicemail.view", "recordings.view",
    "devices.view", "provision.devices", "numbering.manage", "routing.manage", "carriers.manage", "conf.manage",
    "users.manage", "policy.manage", "org.manage", "billing.view", "billing.export", "billing.manage",
    "objects.rw", "integrations.manage", "messaging.send", "messaging.manage", "video.manage", "cc.manage",
    "ai.jobs", "audit.view", "plugins.manage", "secrets.manage", "certs.manage",
];

/// How often it is written down that a key is in use.
const NOTED_EVERY: time::Duration = time::Duration::hours(1);
/// How long somebody's program has to collect the key they have allowed it.
const COLLECT_WITHIN: Duration = Duration::from_secs(300);

/// Permission given in the dashboard, which the program it was given to can turn into a key once.
#[derive(Clone)]
pub struct Allowed {
    pub tenant: Uuid,
    pub name: String,
    pub capabilities: Vec<String>,
    pub client_id: String,
    pub redirect_uri: String,
    /// PKCE: the hash of something that only whoever asked knows.
    pub challenge: String,
}

#[derive(Clone)]
pub struct Keys {
    store: Arc<dyn Store>,
    allowed: Arc<Mutex<Vec<(String, Instant, Allowed)>>>,
}

fn random() -> [u8; 32] {
    let mut b = [0; 32];
    getrandom::getrandom(&mut b).expect("the system gives random numbers");
    b
}

fn hash(secret: &[u8]) -> String {
    B64.encode(Sha256::digest(secret))
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |d, (x, y)| d | (x ^ y)) == 0
}

/// The organisation, the id and the secret that a key is made of.
fn parts(key: &str) -> Option<(Uuid, Uuid, Vec<u8>)> {
    let b = B64.decode(key.strip_prefix(PREFIX)?).ok()?;
    let id = |b: &[u8]| Uuid::parse(&uuid::Uuid::from_slice(b).ok()?.to_string()).ok();
    (b.len() == 64).then_some(())?;
    Some((id(&b[..16])?, id(&b[16..32])?, b[32..].to_vec()))
}

/// What is wrong with a request for a key, if anything is.
pub fn problem(name: &str, capabilities: &[String]) -> Option<String> {
    if name.trim().is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Some("name must be 1 to 80 characters, on one line".into());
    }
    capabilities.iter().find(|c| !CAPABILITIES.contains(&c.as_str())).map(|c| format!("a key cannot be given {c}"))
}

impl Keys {
    pub fn new(store: Arc<dyn Store>) -> Self {
        Keys { store, allowed: Default::default() }
    }

    /// Make a key. The key itself is only ever returned here.
    pub async fn make(
        &self,
        tenant: Uuid,
        name: &str,
        capabilities: Vec<String>,
        expires_at: Option<Timestamp>,
    ) -> Result<(ApiKey, String), StoreError> {
        let base = EntityBase::new(tenant);
        let secret = random();
        let bytes = |id: Uuid| uuid::Uuid::parse_str(&id.to_string()).map(|u| *u.as_bytes()).unwrap_or_default();
        let key = format!("{PREFIX}{}", B64.encode([&bytes(tenant)[..], &bytes(base.id)[..], &secret[..]].concat()));
        let made = ApiKey { base, name: name.trim().into(), capabilities, hash: hash(&secret), expires_at, last_used_at: None };
        self.save(&made).await?;
        Ok((made, key))
    }

    async fn save(&self, k: &ApiKey) -> Result<(), StoreError> {
        self.store.commit(Tx { documents: vec![Doc::of(k)?], ..Default::default() }).await
    }

    /// Whose key this is, if it is one and still good.
    pub async fn check(&self, key: &str) -> Result<Option<ApiKey>, StoreError> {
        let Some((tenant, id, secret)) = parts(key) else { return Ok(None) };
        let Some(found) = self.store.get_document(ApiKey::TABLE, tenant, id).await? else { return Ok(None) };
        let Ok(mut k) = serde_json::from_value::<ApiKey>(found) else { return Ok(None) };
        let now = Timestamp::now();
        if !same(&k.hash, &hash(&secret)) || k.expires_at.is_some_and(|e| e.into_offset() <= now.into_offset()) {
            return Ok(None);
        }
        if k.last_used_at.is_none_or(|t| now.into_offset() - t.into_offset() >= NOTED_EVERY) {
            k.last_used_at = Some(now);
            k.base.touch();
            // Fails if it has just been withdrawn, or noted by another request.
            if let Err(e) = self.save(&k).await {
                tracing::debug!(error = %e, "did not note that a key was used");
            }
        }
        Ok(Some(k))
    }

    /// Let a program have a key. Returns the code it can be collected with.
    pub fn allow(&self, a: Allowed) -> String {
        let code = B64.encode(random());
        let mut all = self.allowed.lock().expect("not poisoned");
        all.retain(|(_, at, _)| at.elapsed() < COLLECT_WITHIN);
        all.push((code.clone(), Instant::now(), a));
        code
    }

    /// Turn a code into a key. It works once, whether or not the rest is right.
    pub async fn collect(
        &self,
        code: &str,
        client_id: &str,
        redirect_uri: Option<&str>,
        verifier: &str,
    ) -> Result<Option<(ApiKey, String)>, StoreError> {
        let a = {
            let mut all = self.allowed.lock().expect("not poisoned");
            let Some(i) = all.iter().position(|(c, ..)| same(c, code)) else { return Ok(None) };
            let (_, at, a) = all.swap_remove(i);
            let good = at.elapsed() < COLLECT_WITHIN
                && a.client_id == client_id
                && redirect_uri.is_none_or(|r| r == a.redirect_uri)
                && same(&a.challenge, &hash(verifier.as_bytes()));
            if !good {
                return Ok(None);
            }
            a
        };
        self.make(a.tenant, &a.name, a.capabilities, None).await.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::mem::MemStore;

    fn keys() -> (Keys, Arc<dyn Store>, Uuid) {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        (Keys::new(store.clone()), store, Uuid::now_v7())
    }

    #[tokio::test]
    async fn a_key_works_until_it_is_withdrawn_or_too_old() {
        let (keys, store, tenant) = keys();
        let (made, key) = keys.make(tenant, " Bookings ", vec!["desks.manage".into()], None).await.unwrap();
        assert!(!serde_json::to_string(&made).unwrap().contains(&key[key.len() - 40..]), "the key itself is not kept");
        let k = keys.check(&key).await.unwrap().unwrap();
        assert_eq!((k.name.as_str(), k.base.tenant_id, k.base.version), ("Bookings", tenant, 1));
        assert_eq!(keys.check(&key).await.unwrap().unwrap().base.version, 1, "being used is noted now and then only");

        // Another secret, or another organisation, with the same id.
        let mut b = B64.decode(&key[PREFIX.len()..]).unwrap();
        b[63] ^= 1;
        assert!(keys.check(&format!("{PREFIX}{}", B64.encode(&b))).await.unwrap().is_none());
        b[63] ^= 1;
        b[15] ^= 1;
        assert!(keys.check(&format!("{PREFIX}{}", B64.encode(&b))).await.unwrap().is_none());
        for nonsense in ["", "cmos_", "cmos_abc", "tenant:x"] {
            assert!(keys.check(nonsense).await.unwrap().is_none());
        }

        assert!(store.delete_document(ApiKey::TABLE, tenant, made.base.id).await.unwrap());
        assert!(keys.check(&key).await.unwrap().is_none());
        let past = Timestamp::from_offset(Timestamp::now().into_offset() - time::Duration::seconds(1));
        let (_, old) = keys.make(tenant, "Old", vec![], Some(past)).await.unwrap();
        assert!(keys.check(&old).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn what_was_allowed_is_collected_once_by_whoever_asked() {
        let (keys, _, tenant) = keys();
        // RFC 7636, appendix B.
        let (verifier, challenge) = ("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk", "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let allow = || {
            keys.allow(Allowed {
                tenant,
                name: "Claude".into(),
                capabilities: vec!["calls.view".into()],
                client_id: "c".into(),
                redirect_uri: "https://a.example/cb".into(),
                challenge: challenge.into(),
            })
        };
        let code = allow();
        let (k, key) = keys.collect(&code, "c", Some("https://a.example/cb"), verifier).await.unwrap().unwrap();
        assert_eq!((k.name.as_str(), k.capabilities.as_slice()), ("Claude", &["calls.view".to_string()][..]));
        assert!(keys.check(&key).await.unwrap().is_some());
        assert!(keys.collect(&code, "c", None, verifier).await.unwrap().is_none());
        assert!(keys.collect(&allow(), "c", None, "something else").await.unwrap().is_none());
        assert!(keys.collect(&allow(), "d", None, verifier).await.unwrap().is_none());
        assert!(keys.collect(&allow(), "c", Some("https://b.example/cb"), verifier).await.unwrap().is_none());
    }
}
