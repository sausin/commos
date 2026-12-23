//! Canonical events about the platform itself rather than a call — Rust projections of the
//! schemas of the same names in `contracts/json-schema/events/`.
//!
//! These carry no behaviour, so they are declared rather than written out; the test at the bottom
//! holds every declaration to its schema.

use serde::{Deserialize, Serialize};

use crate::common::Uuid;
use crate::event::EventPayload;

macro_rules! events {
    ($($(#[$doc:meta])* $name:ident from $source:literal about $subject:ident { $($field:ident: $ty:ty),* $(,)? })*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Debug, Serialize, Deserialize)]
            pub struct $name {
                $(pub $field: $ty,)*
            }

            impl EventPayload for $name {
                const TYPE: &'static str = stringify!($name);
                const SOURCE: &'static str = $source;

                fn subject(&self) -> String {
                    self.$subject.to_string()
                }
            }
        )*

        #[cfg(test)]
        const DECLARED: &[(&str, &[&str])] = &[$((stringify!($name), &[$(stringify!($field)),*])),*];
    };
}

events! {
    /// A carrier's server stopped answering.
    GatewayOffline from "/gateways" about gateway_id { gateway_id: Uuid }
    /// It answers again.
    GatewayRecovered from "/gateways" about gateway_id { gateway_id: Uuid }
    /// The first person came into a conference.
    ConferenceStarted from "/conferences" about conference_id { conference_id: Uuid }
    /// The last one left.
    ConferenceEnded from "/conferences" about conference_id { conference_id: Uuid, duration_ms: u64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_match_their_schemas() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../contracts/json-schema/events");
        for (name, fields) in DECLARED {
            let text = std::fs::read_to_string(format!("{dir}/{name}.schema.json")).unwrap();
            let schema: serde_json::Value = serde_json::from_str(&text).unwrap();
            let data = &schema["properties"]["data"];
            for f in *fields {
                assert!(data["properties"].get(f).is_some(), "{name}: the schema has no {f}");
            }
            for r in data["required"].as_array().into_iter().flatten() {
                assert!(fields.contains(&r.as_str().unwrap()), "{name}: {r} is required");
            }
        }
    }
}
