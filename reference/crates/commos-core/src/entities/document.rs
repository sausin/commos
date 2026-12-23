//! Entities the platform stores and serves without treating them specially — Rust projections of the
//! schemas of the same names in `contracts/json-schema/entities/`.
//!
//! Each is kept in a table of its own and needs nothing written for it beyond a line here; the test
//! at the bottom holds every one to its schema.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::common::EntityBase;

/// An entity stored as a document.
pub trait Document: Serialize + DeserializeOwned + Clone + Send + Sync + 'static {
    /// Its table, which is also its path in the API.
    const TABLE: &'static str;
    const NAME: &'static str;
    fn base(&self) -> &EntityBase;
    fn base_mut(&mut self) -> &mut EntityBase;
}

macro_rules! documents {
    ($($(#[$doc:meta])* $name:ident in $table:literal { $($(#[$attr:meta])* $field:ident: $ty:ty),* $(,)? })*) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Debug, Serialize, Deserialize)]
            pub struct $name {
                #[serde(flatten)]
                pub base: EntityBase,
                $($(#[$attr])* pub $field: $ty,)*
            }

            impl Document for $name {
                const TABLE: &'static str = $table;
                const NAME: &'static str = stringify!($name);
                fn base(&self) -> &EntityBase {
                    &self.base
                }
                fn base_mut(&mut self) -> &mut EntityBase {
                    &mut self.base
                }
            }
        )*

        /// Every table that holds documents.
        pub const TABLES: &[&str] = &[$($table),*];

        #[cfg(test)]
        const DECLARED: &[(&str, &[&str])] = &[$((stringify!($name), &[$(stringify!($field)),*])),*];
    };
}

/// What a [`Policy`] does when it applies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PolicyEffect {
    Allow,
    Deny,
    RequireIdentity,
    RequireApproval,
}

/// Whether a [`Conference`] can still be joined.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConferenceState {
    #[default]
    Active,
    Ended,
}

documents! {
    /// A room that people call to talk together. `participants` is who is there now, and is not
    /// stored. Callers from outside are asked for the `pin`, if there is one.
    Conference in "conferences" {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default)]
        state: ConferenceState,
        #[serde(default)]
        participants: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pin: Option<String>,
    }
    /// A rule about who may call whom. `subject` is who it is about: `*`, `extension:200`,
    /// `extension:2*`, `caller:+4479*` (somebody outside calling in) or `route:international`
    /// (everybody, for that class of call). `conditions` narrow it to `destinations` (a list of
    /// `INTERNAL`, `NATIONAL`, `INTERNATIONAL`) or `numbers` (a list of numbers, `*` at the end
    /// matching anything).
    Policy in "policies" {
        subject: String,
        effect: PolicyEffect,
        #[serde(skip_serializing_if = "Option::is_none")]
        conditions: Option<serde_json::Map<String, serde_json::Value>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        priority: Option<i64>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_match_their_schemas() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../contracts/json-schema/entities");
        for (name, fields) in DECLARED {
            let text = std::fs::read_to_string(format!("{dir}/{name}.schema.json")).unwrap();
            let schema: serde_json::Value = serde_json::from_str(&text).unwrap();
            let raw = |f: &str| f.trim_start_matches("r#").to_string();
            for f in *fields {
                assert!(schema["properties"].get(raw(f)).is_some(), "{name}: the schema has no {f}");
            }
            for r in schema["required"].as_array().into_iter().flatten() {
                assert!(fields.iter().any(|f| raw(f) == r.as_str().unwrap()), "{name}: {r} is required");
            }
        }
    }
}
