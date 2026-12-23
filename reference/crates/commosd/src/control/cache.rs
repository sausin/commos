//! What an administrator has set up, kept in memory per tenant so that using it costs nothing.
//!
//! Dropped when anything is changed through this node's API; a change made elsewhere is noticed
//! within [`MAX_AGE`].

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use commos_core::common::Uuid;

use crate::store::StoreError;

const MAX_AGE: Duration = Duration::from_secs(10);

/// A list per tenant, and when it was read.
type Lists<T> = HashMap<Uuid, (Instant, Arc<Vec<T>>)>;

pub struct Cached<T> {
    lists: Arc<Mutex<Lists<T>>>,
}

impl<T> Clone for Cached<T> {
    fn clone(&self) -> Self {
        Cached { lists: self.lists.clone() }
    }
}

impl<T> Default for Cached<T> {
    fn default() -> Self {
        Cached { lists: Arc::default() }
    }
}

impl<T> Cached<T> {
    pub fn invalidate(&self) {
        self.lists.lock().expect("cache").clear();
    }

    /// The tenant's list, read with `load` if need be. An old one is better than none.
    pub async fn get<F>(&self, tenant: Uuid, load: impl FnOnce() -> F) -> Result<Arc<Vec<T>>, StoreError>
    where
        F: Future<Output = Result<Vec<T>, StoreError>>,
    {
        let old = self.lists.lock().expect("cache").get(&tenant).cloned();
        if let Some((at, list)) = &old {
            if at.elapsed() < MAX_AGE {
                return Ok(list.clone());
            }
        }
        // Dated from before the read, so a change made during it is not missed for long.
        let at = Instant::now();
        let list = match (load().await, old) {
            (Ok(list), _) => Arc::new(list),
            (Err(_), Some((_, list))) => list,
            (Err(e), None) => return Err(e),
        };
        self.lists.lock().expect("cache").insert(tenant, (at, list.clone()));
        Ok(list)
    }
}
