//! `Extension` entity — Rust projection of
//! `contracts/json-schema/entities/Extension.schema.json`.
//!
//! An Extension is a dialable number bound to a routing target: it maps a short `number`
//! onto a `route_id` so inbound work reaches the right destination. It is *configuration*,
//! not an occurrence: it carries no lifecycle state machine (peer of Queue in this respect,
//! CMOS-02-DOM-100).

use serde::{Deserialize, Serialize};

use crate::common::{EntityBase, Timestamp, Uuid};

/// Somebody at this phone for a while: a guest in the room, a colleague at a shared desk.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Occupant {
    /// Shown on other phones when they call.
    pub name: String,
    /// What the phone itself shows, if that is not the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display: Option<String>,
    /// Whether the phonebook has them under their name. Guests' names are nobody else's business.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub listed: bool,
    pub since: Timestamp,
}

/// The Extension entity. `EntityBase` is flattened so the wire shape is
/// `allOf: [EntityBase] + Extension properties`, matching the schema. `number` and
/// `route_id` are required; `label` is optional.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Extension {
    #[serde(flatten)]
    pub base: EntityBase,
    pub number: String,
    pub route_id: Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The phone does not ring; callers are treated as if nobody answered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub do_not_disturb: bool,
    /// The phone that is set up as this extension: 12 lowercase hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// Left out of the directory phones show.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unlisted: bool,
    /// Numbers the phone's own keys show the state of, and call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watches: Vec<String>,
    /// Who is checked in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occupant: Option<Occupant>,
}

impl Extension {
    /// Create a new Extension mapping `number` onto `route_id`, with no label. Callers set
    /// `label` directly on the returned value.
    pub fn new(tenant: Uuid, number: impl Into<String>, route_id: Uuid) -> Self {
        Extension {
            base: EntityBase::new(tenant),
            number: number.into(),
            route_id,
            label: None,
            do_not_disturb: false,
            mac: None,
            unlisted: false,
            watches: Vec::new(),
            occupant: None,
        }
    }

    /// The MAC of the phone set up as this extension. Setup once kept it as the label.
    pub fn phone_mac(&self) -> Option<&str> {
        self.mac.as_deref().or(self.label.as_deref().filter(|l| is_mac(l)))
    }

    /// What people call it, if it has a name.
    pub fn name(&self) -> Option<&str> {
        self.label.as_deref().map(str::trim).filter(|l| !l.is_empty() && !is_mac(l))
    }

    /// What a phonebook calls it, if it has a name.
    pub fn listed_name(&self) -> Option<&str> {
        self.occupant.as_ref().filter(|o| o.listed).map(|o| o.name.as_str()).or(self.name())
    }

    /// Give it a name, keeping hold of the phone.
    pub fn rename(&mut self, label: Option<String>) {
        self.mac = self.phone_mac().map(str::to_string);
        self.label = label;
    }
}

fn is_mac(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renaming_keeps_the_phone() {
        let mut e = Extension::new(Uuid::now_v7(), "101", Uuid::now_v7());
        e.label = Some("001565aabbcc".into()); // as setup used to leave it
        assert_eq!((e.name(), e.phone_mac()), (None, Some("001565aabbcc")));
        e.rename(Some("Front desk".into()));
        assert_eq!((e.name(), e.phone_mac()), (Some("Front desk"), Some("001565aabbcc")));
        e.rename(None);
        assert_eq!(e.phone_mac(), Some("001565aabbcc"));
    }

    #[test]
    fn new_starts_v0() {
        let t = Uuid::now_v7();
        let route = Uuid::now_v7();
        let ext = Extension::new(t, "1001", route);
        assert_eq!(ext.number, "1001");
        assert_eq!(ext.route_id, route);
        assert_eq!(ext.base.version, 0);
        assert_eq!(ext.base.tenant_id, t);
    }

    #[test]
    fn serialised_field_names_match_schema() {
        let route = Uuid::now_v7();
        let mut ext = Extension::new(Uuid::now_v7(), "1001", route);
        ext.label = Some("Front desk".into());
        let json = serde_json::to_value(&ext).unwrap();
        // Flattened EntityBase + Extension properties.
        assert_eq!(json["number"], "1001");
        assert_eq!(json["route_id"], route.to_string());
        assert_eq!(json["label"], "Front desk");
        assert!(json.get("id").is_some());
        assert!(json.get("tenant_id").is_some());
        // Round-trips.
        let back: Extension = serde_json::from_value(json).unwrap();
        assert_eq!(back.number, "1001");
        assert_eq!(back.route_id, route);
    }

    #[test]
    fn none_label_is_omitted() {
        let ext = Extension::new(Uuid::now_v7(), "1001", Uuid::now_v7());
        let json = serde_json::to_value(&ext).unwrap();
        assert!(json.get("label").is_none());
    }
}
