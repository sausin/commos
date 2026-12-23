//! What has to be looked at now and then: phones that have stopped renewing, proof of identity
//! that has run out, and objects past the date somebody said to keep them until.

use std::time::Duration;

use commos_core::common::{Timestamp, Uuid};

use super::identities::Identities;
use super::objects::ObjectService;
use super::phones::Phones;

const EVERY: Duration = Duration::from_secs(15);
/// Going through every object takes a while, and nobody minds an hour.
const ROUNDS_PER_HOUR: u32 = 240;

pub async fn run(phones: Phones, identities: Identities, objects: ObjectService, tenant: Uuid) {
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut round = 0u32;
    loop {
        every.tick().await;
        phones.sweep().await;
        identities.expire().await;
        if round % ROUNDS_PER_HOUR == ROUNDS_PER_HOUR / 60 {
            expire_objects(&objects, tenant).await;
        }
        round = round.wrapping_add(1);
    }
}

async fn expire_objects(objects: &ObjectService, tenant: Uuid) {
    let now = Timestamp::now();
    let mut cursor = None;
    loop {
        let page = match objects.list(tenant, 200, cursor).await {
            Ok(p) => p,
            Err(e) => return tracing::warn!(error = %e, "cannot look for expired objects"),
        };
        for o in page.items {
            if o.retention.as_ref().and_then(|r| r.expires_at).is_some_and(|t| t <= now) {
                match objects.delete(tenant, o.base.id).await {
                    Ok(()) => tracing::info!(object = %o.base.id, kind = ?o.kind, "deleted an object that was to be kept only until now"),
                    Err(e) => tracing::warn!(error = %e, object = %o.base.id, "cannot delete an expired object"),
                }
            }
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return;
        }
        // It can wait for whatever else wants the database.
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
