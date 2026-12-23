//! Parked calls: put aside by one person, to be picked up from any phone.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use commos_core::common::{Timestamp, Uuid};
use serde::Serialize;

/// The code that parks a call; with a place's number after it, the code that takes it back.
pub const CODE: &str = "*70";
const PLACES: std::ops::RangeInclusive<u8> = 1..=9;

#[derive(Clone, Debug, Serialize)]
pub struct Parked {
    pub place: u8,
    /// What to dial to take the call.
    pub code: String,
    pub call_id: Uuid,
    pub caller: String,
    pub parked_by: Option<String>,
    pub since: Timestamp,
}

/// The places calls can be parked in.
#[derive(Clone, Default)]
pub struct Parking(Arc<Mutex<BTreeMap<u8, Parked>>>);

/// The place a dialled number names: `Some(None)` for any (`*70`), `Some(Some(3))` for `*703`.
pub fn place(dialled: &str) -> Option<Option<u8>> {
    match dialled.strip_prefix(CODE)? {
        "" => Some(None),
        n => n.parse().ok().filter(|p| n.len() == 1 && PLACES.contains(p)).map(Some),
    }
}

impl Parking {
    /// Take a free place, `wanted` if it is.
    pub fn take(&self, wanted: Option<u8>, call_id: Uuid) -> Option<u8> {
        let mut lot = self.0.lock().expect("parking");
        let free = wanted.into_iter().chain(PLACES).find(|p| !lot.contains_key(p))?;
        let code = format!("{CODE}{free}");
        lot.insert(free, Parked { place: free, code, call_id, caller: String::new(), parked_by: None, since: Timestamp::now() });
        Some(free)
    }

    pub fn describe(&self, place: u8, caller: &str, parked_by: Option<&str>) {
        if let Some(p) = self.0.lock().expect("parking").get_mut(&place) {
            p.caller = caller.into();
            p.parked_by = parked_by.map(Into::into);
        }
    }

    pub fn free(&self, place: u8) {
        self.0.lock().expect("parking").remove(&place);
    }

    pub fn at(&self, place: u8) -> Option<Parked> {
        self.0.lock().expect("parking").get(&place).cloned()
    }

    pub fn all(&self) -> Vec<Parked> {
        self.0.lock().expect("parking").values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        assert_eq!((place("*70"), place("*703"), place("*7012"), place("*72")), (Some(None), Some(Some(3)), None, None));
        assert_eq!(place("*700"), None);
        let lot = Parking::default();
        let id = Uuid::now_v7();
        assert_eq!((lot.take(Some(2), id), lot.take(Some(2), id), lot.take(None, id)), (Some(2), Some(1), Some(3)));
        lot.free(2);
        assert!(lot.at(2).is_none());
        assert_eq!(lot.all().len(), 2);
    }
}
