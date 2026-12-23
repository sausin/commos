//! What has to be looked at now and then: phones that have stopped renewing, proof of identity
//! that has run out, and objects past the date somebody said to keep them until.

use std::sync::Arc;
use std::time::Duration;

use commos_core::common::{Timestamp, Uuid};

use super::backup::Backups;
use super::certificates::Certificates;
use super::identities::Identities;
use super::objects::ObjectService;
use super::phones::Phones;
use crate::sip::door::Door;
use crate::store::Store;

const EVERY: Duration = Duration::from_secs(15);
/// Going through every object takes a while, and nobody minds an hour.
const ROUNDS_PER_HOUR: u32 = 240;

/// Everything there is to look after.
pub struct Rounds {
    pub phones: Phones,
    pub identities: Identities,
    pub objects: ObjectService,
    pub store: Arc<dyn Store>,
    /// Tenant of the box's owner.
    pub owner: Uuid,
    pub door: Arc<Door>,
    pub certificates: Certificates,
    pub backups: Backups,
    /// Where it is night when backups are made.
    pub zone: jiff::tz::TimeZone,
}

pub async fn run(r: Rounds) {
    let mut every = tokio::time::interval(EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut round = 0u32;
    loop {
        every.tick().await;
        r.phones.sweep().await;
        r.identities.expire().await;
        r.door.sweep();
        if round % ROUNDS_PER_HOUR == ROUNDS_PER_HOUR / 60 {
            hourly(&r).await;
        }
        round = round.wrapping_add(1);
    }
}

async fn hourly(r: &Rounds) {
    let mut tenants = vec![r.owner];
    match r.store.organisations().await {
        Ok(all) => tenants.extend(all.iter().map(|o| o.base.id).filter(|id| *id != r.owner)),
        Err(e) => tracing::warn!(error = %e, "cannot look up who shares this box"),
    }
    for t in tenants {
        expire_objects(&r.objects, t).await;
    }
    if r.certificates.is_serving() {
        if let Err(e) = r.certificates.tend().await {
            tracing::error!(error = %e, "cannot look after this box's certificate");
        }
    }
    // Not waited for: it can take a while.
    let (backups, now) = (r.backups.clone(), jiff::Timestamp::now().to_zoned(r.zone.clone()));
    tokio::spawn(async move { backups.tend(&now).await });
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
