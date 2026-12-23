//! SIP-style device registrations — **deliberately ephemeral, in-memory only** state
//! (CMOS-14-DEP-021).
//!
//! Registrations are the classic "who is reachable at which contact right now" binding a
//! SIP `REGISTER` establishes. They are high-churn, short-lived, and reconstructable from
//! the network on the next re-register, so they are intentionally kept OUT of the durable
//! system of record. Per the spec, "registrations live in the Redis/NATS-class / in-process
//! layer, not the system of record."
//!
//! The reference implementation collapses that class into this in-process registry: a plain
//! `Arc<Mutex<HashMap<..>>>`. This keeps write volume near zero — a device re-registering
//! every 60s must never translate into a durable disk write — so an SD-card Raspberry Pi
//! deployment survives for years instead of burning out its flash. There are, by design,
//! **NO database writes and NO events** on this path.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use commos_core::common::{Timestamp, Uuid};

use crate::sip::transport::Responder;

/// A live device registration: the binding between an address-of-record and the contact
/// URI where that AOR is currently reachable. Ephemeral — never persisted.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Registration {
    pub id: Uuid,
    pub tenant_id: Uuid,
    /// Address-of-record, e.g. `sip:100@example.com`.
    pub aor: String,
    /// Where the AOR is reachable right now, e.g. `sip:100@192.168.1.5:5060`.
    pub contact: String,
    pub user_agent: Option<String>,
    pub expires_at: Timestamp,
    pub created_at: Timestamp,
    pub renewed_at: Timestamp,
    /// The path the REGISTER came in on. A phone behind NAT, or on TLS, can only be reached back
    /// along it.
    #[serde(skip)]
    pub flow: Option<Responder>,
}

impl Registration {
    fn live(&self, now: Timestamp) -> bool {
        self.expires_at > now
    }

    /// The user-part of the AoR — the extension number.
    pub fn user(&self) -> &str {
        let s = self.aor.trim_start_matches('<');
        let s = s.split_once(':').map_or(s, |(_, rest)| rest);
        s.split(['@', ';', '>']).next().unwrap_or(s)
    }
}

/// Whose, at what address and, for a browser, which one.
type Key = (Uuid, String, Option<String>);

/// In-memory, tenant-scoped registration store. Cheap to clone (`Arc` handle); the whole
/// map is guarded by a single `Mutex` since the working set (devices per hub) is small.
///
/// Keyed by `(tenant_id, aor)` so a fresh REGISTER for an already-registered AOR is an
/// upsert (refresh) rather than a duplicate — matching SIP semantics. A browser is there as well as
/// the phone of the same extension, not instead of it, so it is known by its contact too.
#[derive(Clone)]
pub struct RegistrationRegistry {
    inner: Arc<Mutex<HashMap<Key, Registration>>>,
}

impl RegistrationRegistry {
    pub fn new() -> Self {
        RegistrationRegistry {
            inner: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Upsert a registration by `(tenant, aor)`.
    ///
    /// If the AOR is already registered, refresh its `contact`, `user_agent`, and
    /// `expires_at` while preserving the original `id` and `created_at` (a re-register is
    /// the same binding renewed). Otherwise mint a new registration.
    ///
    /// `expires_at` is computed as `now + expires_secs`. NO durable writes, NO events.
    pub fn register(
        &self,
        tenant: Uuid,
        aor: String,
        contact: String,
        user_agent: Option<String>,
        expires_secs: u64,
        flow: Option<Responder>,
    ) -> Registration {
        let now = Timestamp::now();
        // now + expires_secs, staying on the contract's Timestamp type.
        let expires_at = Timestamp::from_offset(
            now.into_offset() + time::Duration::seconds(expires_secs as i64),
        );

        let mut map = self.inner.lock().expect("registration mutex not poisoned");
        let browser = flow.as_ref().is_some_and(Responder::is_web).then(|| contact.clone());
        let key = (tenant, aor.clone(), browser);
        let reg = match map.get(&key) {
            Some(existing) => Registration {
                // Refresh: keep identity + birth time, renew the binding.
                id: existing.id,
                tenant_id: tenant,
                aor,
                contact,
                user_agent,
                expires_at,
                created_at: existing.created_at,
                renewed_at: now,
                flow,
            },
            None => Registration {
                id: Uuid::now_v7(),
                tenant_id: tenant,
                aor,
                contact,
                user_agent,
                expires_at,
                created_at: now,
                renewed_at: now,
                flow,
            },
        };
        // A phone that signs off is not there to be rung. One that stops renewing is left for
        // `take_expired`, and until then nobody is told of it.
        if reg.live(now) {
            map.insert(key, reg.clone());
        } else {
            map.remove(&key);
        }
        reg
    }

    /// Remove those that have not been renewed, and return them.
    pub fn take_expired(&self) -> Vec<Registration> {
        let now = Timestamp::now();
        let mut map = self.inner.lock().expect("registration mutex not poisoned");
        let gone: Vec<_> = map.iter().filter(|(_, r)| !r.live(now)).map(|(k, _)| k.clone()).collect();
        gone.iter().filter_map(|k| map.remove(k)).collect()
    }

    /// Note which phones are connected, to be read once by [`Self::bring_back`]. Those on a connection
    /// are left out: it ends with us, which tells them to make a new one.
    pub fn save(&self, path: &std::path::Path) -> std::io::Result<()> {
        let now = Timestamp::now();
        let all: Vec<_> = {
            let map = self.inner.lock().expect("registration mutex not poisoned");
            let udp = |r: &&Registration| r.live(now) && r.flow.as_ref().is_some_and(Responder::is_datagram);
            map.values().filter(udp).cloned().collect()
        };
        let all: Vec<_> = all.iter().map(|r| (r, r.flow.as_ref().map(Responder::peer))).collect();
        crate::files::write_private(path, &serde_json::to_vec(&all)?)
    }

    /// Take the phones noted in `path` to be where they were, until their time is up.
    pub fn bring_back(&self, path: &std::path::Path, socket: &Arc<tokio::net::UdpSocket>) {
        let Ok(raw) = std::fs::read(path) else { return };
        // It is true now, and not the next time.
        let _ = std::fs::remove_file(path);
        let all: Vec<(Registration, std::net::SocketAddr)> = serde_json::from_slice(&raw).unwrap_or_default();
        let now = Timestamp::now();
        let mut map = self.inner.lock().expect("registration mutex not poisoned");
        for (mut r, dst) in all.into_iter().filter(|(r, _)| r.live(now)) {
            r.flow = Some(Responder::Udp { socket: socket.clone(), dst });
            map.entry((r.tenant_id, r.aor.clone(), None)).or_insert(r);
        }
    }

    /// Total live registrations across all tenants (for the `commos_registrations` gauge).
    pub fn total(&self) -> u64 {
        let now = Timestamp::now();
        let map = self.inner.lock().expect("registration mutex not poisoned");
        map.values().filter(|r| r.live(now)).count() as u64
    }

    /// The live registrations whose AoR names `user` (an extension number).
    pub fn for_user(&self, tenant: Uuid, user: &str) -> Vec<Registration> {
        let now = Timestamp::now();
        let map = self.inner.lock().expect("registration mutex not poisoned");
        map.values()
            .filter(|r| r.tenant_id == tenant && r.live(now) && r.user().eq_ignore_ascii_case(user))
            .cloned()
            .collect()
    }

    /// All registrations for a tenant (tenant-scoped; other tenants are invisible).
    pub fn list(&self, tenant: Uuid) -> Vec<Registration> {
        let now = Timestamp::now();
        let map = self.inner.lock().expect("registration mutex not poisoned");
        map.values()
            .filter(|r| r.tenant_id == tenant && r.live(now))
            .cloned()
            .collect()
    }

    /// Fetch a single registration by id, scoped to the tenant.
    pub fn get(&self, tenant: Uuid, id: Uuid) -> Option<Registration> {
        let map = self.inner.lock().expect("registration mutex not poisoned");
        map.values()
            .find(|r| r.tenant_id == tenant && r.id == id && r.live(Timestamp::now()))
            .cloned()
    }

    /// Remove a registration by id within the tenant. Returns whether one was found.
    pub fn unregister(&self, tenant: Uuid, id: Uuid) -> bool {
        let mut map = self.inner.lock().expect("registration mutex not poisoned");
        let key = map
            .iter()
            .find(|(_, r)| r.tenant_id == tenant && r.id == id)
            .map(|(k, _)| k.clone());
        match key {
            Some(k) => map.remove(&k).is_some(),
            None => false,
        }
    }
}

impl Default for RegistrationRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tenant() -> Uuid {
        Uuid::now_v7()
    }

    #[test]
    fn register_then_list() {
        let reg = RegistrationRegistry::new();
        let t = tenant();
        let r = reg.register(
            t,
            "sip:100@example.com".to_string(),
            "sip:100@192.168.1.5:5060".to_string(),
            Some("Acme/1.0".to_string()),
            3600,
            None,
        );
        let items = reg.list(t);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, r.id);
        assert_eq!(items[0].aor, "sip:100@example.com");
        assert_eq!(items[0].contact, "sip:100@192.168.1.5:5060");
    }

    #[test]
    fn refresh_keeps_id_and_created_at() {
        let reg = RegistrationRegistry::new();
        let t = tenant();
        let first = reg.register(
            t,
            "sip:100@example.com".to_string(),
            "sip:100@192.168.1.5:5060".to_string(),
            None,
            3600, None);
        // Re-register the same AOR from a new contact.
        let second = reg.register(
            t,
            "sip:100@example.com".to_string(),
            "sip:100@10.0.0.9:5060".to_string(),
            Some("Acme/2.0".to_string()),
            120,
            None,
        );
        assert_eq!(first.id, second.id, "refresh keeps the same id");
        assert_eq!(first.created_at, second.created_at, "created_at is preserved");
        assert_eq!(second.contact, "sip:100@10.0.0.9:5060", "contact is refreshed");
        // Still a single binding for the AOR, not a duplicate.
        assert_eq!(reg.list(t).len(), 1);
    }

    #[test]
    fn unregister_removes_and_reports() {
        let reg = RegistrationRegistry::new();
        let t = tenant();
        let r = reg.register(
            t,
            "sip:100@example.com".to_string(),
            "sip:100@192.168.1.5:5060".to_string(),
            None,
            3600, None);
        assert!(reg.get(t, r.id).is_some());
        assert!(reg.unregister(t, r.id), "found and removed");
        assert!(reg.get(t, r.id).is_none());
        assert!(!reg.unregister(t, r.id), "second remove finds nothing");
        assert!(reg.list(t).is_empty());
    }

    #[tokio::test]
    async fn phones_are_still_there_after_a_restart() {
        let file = std::env::temp_dir().join(format!("commos-phones-{}", Uuid::now_v7()));
        let socket = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let dst = "192.168.1.5:5062".parse().unwrap();
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let (before, t) = (RegistrationRegistry::new(), tenant());
        let udp = || Some(Responder::Udp { socket: socket.clone(), dst });
        let tcp = Responder::Stream { tx, peer: dst, wire: crate::sip::transport::Wire::Tcp };
        for (n, flow) in [("100", udp()), ("101", Some(tcp)), ("102", None)] {
            before.register(t, format!("sip:{n}@x"), format!("sip:{n}@192.168.1.5"), None, 3600, flow);
        }
        before.save(&file).unwrap();

        let after = RegistrationRegistry::new();
        after.bring_back(&file, &socket);
        let all = after.list(t);
        assert_eq!((all.len(), all[0].user(), all[0].id), (1, "100", before.for_user(t, "100")[0].id));
        assert_eq!(all[0].flow.as_ref().unwrap().peer(), dst);
        // Only once: whoever crashes next has no such note.
        let later = RegistrationRegistry::new();
        later.bring_back(&file, &socket);
        assert_eq!(later.total(), 0);
    }

    #[test]
    fn registrations_are_tenant_scoped() {
        let reg = RegistrationRegistry::new();
        let a = tenant();
        let b = tenant();
        let ra = reg.register(
            a,
            "sip:100@example.com".to_string(),
            "sip:100@192.168.1.5:5060".to_string(),
            None,
            3600, None);
        assert!(reg.list(b).is_empty(), "other tenant sees nothing");
        assert!(reg.get(b, ra.id).is_none(), "cannot read across tenants");
        assert!(!reg.unregister(b, ra.id), "cannot delete across tenants");
    }
}
