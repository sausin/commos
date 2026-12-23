//! Queue (contact-centre control plane) — creates the contact-centre workload's Queue
//! entity.
//!
//! This is a contact-centre *peer* of [`crate::control::messaging::MessagingService`] and
//! [`crate::control::routing::Routing`] on the same substrate (CMOS-02-DOM-100): the same
//! commit-through-the-[`Store`] spine, proving the platform is workload-general. A
//! Queue has no lifecycle, so there are no state transitions.
//!
//! **No event on create.** A Queue is *configuration*, not an occurrence, and there is no
//! `QueueCreated` in the frozen event catalogue. So — unlike Channel/Call creation, which
//! commit an entity together with its canonical event atomically — this create persists the
//! Queue *without* emitting any event. The commit therefore carries an empty `events` vec.

use std::sync::Arc;

use commos_core::common::Uuid;
use commos_core::entities::queue::{Queue, QueueStrategy};

use crate::relay::RelaySignal;
use crate::store::{Store, StoreError, Tx};

/// The Queue service. Stateless between requests — all state lives in the [`Store`]
/// (CMOS-03-ARCH-010), so any node can serve any request.
#[derive(Clone)]
pub struct QueueService {
    store: Arc<dyn Store>,
    signal: RelaySignal,
}

impl QueueService {
    pub fn new(store: Arc<dyn Store>, signal: RelaySignal) -> Self {
        QueueService { store, signal }
    }

    /// Create a Queue and persist it. A Queue is configuration, not an occurrence, so the commit
    /// carries no event.
    pub async fn create_queue(&self, tenant: Uuid, input: QueueInput) -> Result<Queue, StoreError> {
        let mut queue = Queue::create(tenant, input.strategy);
        input.apply(&mut queue);
        self.save(queue).await
    }

    /// Replace a Queue's settings. `None` if there is no such queue.
    pub async fn update_queue(
        &self,
        tenant: Uuid,
        id: Uuid,
        input: QueueInput,
    ) -> Result<Option<Queue>, StoreError> {
        let Some(mut queue) = self.store.get_queue(tenant, id).await? else { return Ok(None) };
        input.apply(&mut queue);
        queue.base.touch();
        self.save(queue).await.map(Some)
    }

    pub async fn delete_queue(&self, tenant: Uuid, id: Uuid) -> Result<bool, StoreError> {
        self.store.delete_queue(tenant, id).await
    }

    async fn save(&self, queue: Queue) -> Result<Queue, StoreError> {
        self.store.commit(Tx { queues: vec![queue.clone()], ..Default::default() }).await?;
        self.signal.wake();
        Ok(queue)
    }
}

/// What a caller may set on a Queue.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct QueueInput {
    pub strategy: QueueStrategy,
    #[serde(default)]
    pub members: Vec<String>,
    pub sla_seconds: Option<i64>,
    pub max_wait_ms: Option<i64>,
    pub overflow_ref: Option<String>,
    pub label: Option<String>,
    pub tell_position: Option<bool>,
    pub callback_object_id: Option<Uuid>,
}

impl QueueInput {
    fn apply(self, q: &mut Queue) {
        q.strategy = self.strategy;
        q.members = self.members;
        q.sla_seconds = self.sla_seconds;
        q.max_wait_ms = self.max_wait_ms;
        q.overflow_ref = self.overflow_ref;
        q.label = self.label;
        q.tell_position = self.tell_position;
        q.callback_object_id = self.callback_object_id;
    }
}
