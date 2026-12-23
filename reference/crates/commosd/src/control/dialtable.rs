//! The routing configuration a call needs, kept in memory.
//!
//! Setting up a call used to page through every extension, DID and gateway in the database. This
//! loads them once into maps. The copy is dropped as soon as anything is changed through this
//! node's API ([`DialTable::invalidate`]); a change made elsewhere (another node, or directly in the
//! database) is picked up within [`MAX_AGE`].
//!
//! If the database cannot be read, calls keep routing on the last good copy.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use commos_core::common::Uuid;
use commos_core::entities::call_flow::CallFlowState;
use commos_core::entities::did::Did;
use commos_core::entities::document::{Conference, ConferenceState, Policy};
use commos_core::entities::extension::Extension;
use commos_core::entities::forwarding::Forwarding;
use commos_core::entities::gateway::Gateway;
use commos_core::entities::trunk::Trunk;

use super::flow::Flow;
use crate::store::{Store, StoreError};

/// Longest a change made outside this process can go unnoticed.
const MAX_AGE: Duration = Duration::from_secs(10);
/// A number that is not in the copy makes it worth rereading, but no more often than this.
const MISS_RELOAD: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct Table {
    /// Extension number → its route's `destination_ref`.
    pub extensions: HashMap<String, String>,
    /// E.164 number → `destination_ref`.
    pub dids: HashMap<String, String>,
    /// E.164 number → the carrier it is with.
    pub did_carriers: HashMap<String, Uuid>,
    /// Extension number → its active forwarding rule (the first, if there are several).
    pub forwardings: HashMap<String, Vec<Forwarding>>,
    /// Extension number → its id.
    pub ids: HashMap<String, Uuid>,
    /// Extensions not to be disturbed.
    pub quiet: HashSet<String>,
    /// Who answers together: the members of each ring group and queue.
    pub teams: Vec<Vec<String>>,
    /// Published call flows.
    pub flows: HashMap<Uuid, Flow>,
    /// Conference rooms that can be joined, and their PINs.
    pub conferences: HashMap<Uuid, Option<String>>,
    /// Calling rules, in the order to try them.
    pub policies: Vec<Policy>,
    pub gateways: Vec<Gateway>,
    pub trunks: Vec<Trunk>,
}

impl Table {
    /// The settings of a gateway's trunk.
    pub fn trunk_of(&self, gw: &Gateway) -> Option<&Trunk> {
        self.trunks.iter().find(|t| t.carrier_id == gw.carrier_id)
    }

    /// Whether a number is with a carrier, which will refuse to show any that is not.
    pub fn is_with(&self, number: &str, carrier: Uuid) -> bool {
        self.did_carriers.get(number) == Some(&carrier)
    }

    /// The outside number that rings `ext`, to show as caller ID when it calls out through
    /// `carrier`.
    pub fn did_for(&self, ext: &str, carrier: Uuid) -> Option<&str> {
        use super::dest::Dest;
        self.dids
            .iter()
            .filter(|(n, dest)| self.is_with(n, carrier) && Dest::parse(dest) == Dest::Extension(ext.to_string()))
            .map(|(n, _)| n.as_str())
            .min()
    }
}

/// A table for each organisation.
pub struct DialTables {
    store: Arc<dyn Store>,
    all: Mutex<HashMap<Uuid, Arc<DialTable>>>,
}

impl DialTables {
    pub fn new(store: Arc<dyn Store>) -> Self {
        DialTables { store, all: Mutex::default() }
    }

    pub fn of(&self, tenant: Uuid) -> Arc<DialTable> {
        let mut all = self.all.lock().expect("dial tables");
        all.entry(tenant).or_insert_with(|| Arc::new(DialTable::new(self.store.clone(), tenant))).clone()
    }

    pub fn invalidate(&self) {
        self.all.lock().expect("dial tables").values().for_each(|t| t.invalidate());
    }
}

pub struct DialTable {
    store: Arc<dyn Store>,
    tenant: Uuid,
    current: Mutex<Option<(Instant, Arc<Table>)>>,
    /// Counts invalidations, so that a read already under way when one happens is not kept.
    changes: AtomicU64,
    /// Last good copy, for when the database is unavailable.
    fallback: Mutex<Arc<Table>>,
}

impl DialTable {
    pub fn new(store: Arc<dyn Store>, tenant: Uuid) -> Self {
        DialTable { store, tenant, current: Mutex::default(), changes: AtomicU64::new(0), fallback: Mutex::default() }
    }

    pub fn invalidate(&self) {
        self.changes.fetch_add(1, Ordering::SeqCst);
        *self.current.lock().expect("dial table") = None;
    }

    pub async fn get(&self) -> Arc<Table> {
        self.no_older_than(MAX_AGE).await
    }

    /// The table as it was last read, without waiting.
    pub fn last(&self) -> Arc<Table> {
        self.fallback.lock().expect("dial table").clone()
    }

    /// The table again, reread if it is not brand new — for when a number was not found.
    pub async fn get_after_miss(&self) -> Arc<Table> {
        self.no_older_than(MISS_RELOAD).await
    }

    async fn no_older_than(&self, age: Duration) -> Arc<Table> {
        if let Some((at, t)) = &*self.current.lock().expect("dial table") {
            if at.elapsed() < age {
                return t.clone();
            }
        }
        let started = Instant::now();
        let changes = self.changes.load(Ordering::SeqCst);
        match self.load().await {
            Ok(t) => {
                let t = Arc::new(t);
                let mut current = self.current.lock().expect("dial table");
                if self.changes.load(Ordering::SeqCst) == changes {
                    *current = Some((started, t.clone()));
                }
                drop(current);
                *self.fallback.lock().expect("dial table") = t.clone();
                t
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot read routing configuration; using the last copy");
                self.fallback.lock().expect("dial table").clone()
            }
        }
    }

    async fn load(&self) -> Result<Table, StoreError> {
        macro_rules! all {
            ($list:ident) => {{
                let mut out = Vec::new();
                let mut cursor = None;
                loop {
                    let page = self.store.$list(self.tenant, 200, cursor).await?;
                    out.extend(page.items);
                    cursor = page.next_cursor;
                    if cursor.is_none() {
                        break out;
                    }
                }
            }};
        }
        let extensions: Vec<Extension> = all!(list_extensions);
        let dids: Vec<Did> = all!(list_dids);
        let routes: HashMap<Uuid, String> =
            all!(list_routes).into_iter().map(|r| (r.base.id, r.destination_ref)).collect();
        let mut forwardings = HashMap::<_, Vec<_>>::new();
        for f in all!(list_forwardings) {
            if f.is_active() {
                forwardings.entry(f.number.clone()).or_default().push(f);
            }
        }
        let mut teams: Vec<Vec<String>> = all!(list_ring_groups).into_iter().map(|g| g.members).collect();
        teams.extend(all!(list_queues).into_iter().map(|q| q.members));
        let mut flows = HashMap::new();
        for cf in all!(list_call_flows) {
            let Some(version) = cf.published_version else { continue };
            let graph = match cf.state {
                // Edited since it was published; calls follow what was.
                CallFlowState::Draft => {
                    let r = self.store.get_call_flow_revision(self.tenant, cf.base.id, version).await?;
                    r.map(|r| r.graph).unwrap_or_default()
                }
                _ => cf.graph,
            };
            match Flow::parse(&graph) {
                Ok(f) => drop(flows.insert(cf.base.id, f)),
                Err(problems) => tracing::warn!(flow = %cf.name, ?problems, "call flow cannot be followed"),
            }
        }
        let rooms: Vec<Conference> = crate::store::all_documents(&*self.store, self.tenant).await?;
        let rooms = rooms.into_iter().filter(|c| c.state == ConferenceState::Active);
        let mut policies = crate::store::all_documents(&*self.store, self.tenant).await?;
        super::rules::sort(&mut policies);
        Ok(Table {
            ids: extensions.iter().map(|e| (e.number.clone(), e.base.id)).collect(),
            quiet: extensions.iter().filter(|e| e.do_not_disturb).map(|e| e.number.clone()).collect(),
            flows,
            policies,
            conferences: rooms.map(|c| (c.base.id, c.pin)).collect(),
            teams,
            extensions: extensions
                .into_iter()
                .filter_map(|e| Some((e.number, routes.get(&e.route_id)?.clone())))
                .collect(),
            did_carriers: dids.iter().map(|d| (d.e164.clone(), d.carrier_id)).collect(),
            dids: dids.into_iter().map(|d| (d.e164, d.destination_ref)).collect(),
            forwardings,
            gateways: all!(list_gateways),
            trunks: all!(list_trunks),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MemStore, Tx};
    use commos_core::entities::route::Route;

    #[tokio::test]
    async fn new_extensions_are_seen_after_invalidate_or_a_miss() {
        let store: Arc<dyn Store> = Arc::new(MemStore::new());
        let t = Uuid::now_v7();
        let table = DialTable::new(store.clone(), t);
        assert!(table.get().await.extensions.is_empty());

        let route = Route::new(t, "sip:200@pbx");
        let ext = Extension::new(t, "200", route.base.id);
        let carrier = Uuid::now_v7();
        let did = Did::new(t, "+14155550100", carrier, "sip:200@pbx");
        store
            .commit(Tx { routes: vec![route], extensions: vec![ext], dids: vec![did], ..Default::default() })
            .await
            .unwrap();
        assert!(table.get().await.extensions.is_empty(), "still the cached copy");
        table.invalidate();
        let now = table.get().await;
        assert_eq!(now.extensions["200"], "sip:200@pbx");
        assert_eq!(now.did_for("200", carrier), Some("+14155550100"));
        assert_eq!(now.did_for("200", t), None, "not that carrier's number");
        assert_eq!(now.did_for("201", carrier), None);
    }
}
