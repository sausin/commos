//! Work handed to programs outside CommOS, and what they say about it (Volume 11 §4).

use commos_core::common::{EntityBase, Uuid};
use commos_core::entities::document::{AIJob, AIJobStatus};
use commos_core::event::{Correlation, Envelope, EventPayload};
use commos_core::events::platform::{AIJobCompleted, AIJobFailed, AIJobQueued, AIJobStarted};

use super::routing::Routing;
use crate::store::{Doc, StoreError, Tx};

async fn save<E: EventPayload>(routing: &Routing, job: &AIJob, event: E) -> Result<(), StoreError> {
    let key = format!("{}:{}", job.base.id, E::TYPE);
    let event = Envelope::new(event, &Correlation::root(job.base.tenant_id), key).to_json();
    routing.commit(Tx { documents: vec![Doc::of(job)?], events: vec![event], ..Default::default() }).await
}

pub async fn queue(
    routing: &Routing,
    tenant: Uuid,
    kind: String,
    consumer_key: Option<String>,
    input_refs: Vec<String>,
) -> Result<AIJob, StoreError> {
    let job = AIJob {
        base: EntityBase::new(tenant),
        kind,
        consumer_key,
        input_refs,
        status: AIJobStatus::Queued,
        result_object_id: None,
    };
    save(routing, &job, AIJobQueued { job_id: job.base.id, kind: job.kind.clone() }).await?;
    Ok(job)
}

/// Move a job on. `None` if it cannot go there from where it is.
pub async fn advance(
    routing: &Routing,
    mut job: AIJob,
    to: AIJobStatus,
    result: Option<Uuid>,
    error: Option<String>,
) -> Result<Option<AIJob>, StoreError> {
    use AIJobStatus::*;
    if !matches!((job.status, to), (Queued, Running) | (Queued | Running, Completed | Failed)) {
        return Ok(None);
    }
    job.status = to;
    job.result_object_id = result;
    job.base.touch();
    let job_id = job.base.id;
    match to {
        Running => save(routing, &job, AIJobStarted { job_id }).await?,
        Completed => {
            let done = AIJobCompleted {
                job_id,
                kind: job.kind.clone(),
                consumer_key: job.consumer_key.clone().unwrap_or_else(|| "unknown".into()),
                result_object_id: result,
                input_refs: job.input_refs.clone(),
            };
            save(routing, &job, done).await?
        }
        _ => save(routing, &job, AIJobFailed { job_id, error }).await?,
    }
    Ok(Some(job))
}
