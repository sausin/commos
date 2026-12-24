//! Entities the platform stores and serves without treating them specially — Rust projections of the
//! schemas of the same names in `contracts/json-schema/entities/`.
//!
//! Each is kept in a table of its own and needs nothing written for it beyond a line here; the test
//! at the bottom holds every one to its schema.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::common::{Currency, EntityBase, Timestamp, Uuid};

/// An entity stored as a document.
pub trait Document: Serialize + DeserializeOwned + Clone + Send + Sync + 'static {
    /// Its table, which is also its path in the API (with `-` for `_`).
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

fn yes() -> bool {
    true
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

macro_rules! states {
    ($($(#[$doc:meta])* $name:ident { $first:ident $(, $rest:ident)* $(,)? })*) => {$(
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        pub enum $name {
            #[default]
            $first,
            $($rest,)*
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                Serialize::serialize(self, f)
            }
        }
    )*};
}

states! {
    /// How far an [`AIJob`] has got.
    AIJobStatus { Queued, Running, Completed, Failed }
    /// Where a [`Plugin`] is in its life.
    PluginState { Installed, Enabled, Disabled, Failed, Uninstalled }
    /// Where an [`Identity`] is in its life.
    IdentityState { Requested, Authenticated, Active, Expired, Revoked }
    /// Whether a [`Certificate`] is still good.
    CertificateState { Active, Revoked }
    /// Who a [`Certificate`] is for.
    CertificatePurpose { Server, Device, Service }
    /// How sure an [`Identity`] is.
    AssuranceLevel { Low, Medium, High }
}

/// How somebody proves who they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum AuthMethod {
    Pin,
    Rfid,
    Nfc,
    Qr,
    Bluetooth,
    Fido2,
    Proximity,
    Face,
    Sso,
    Oidc,
    Saml,
    Ldap,
}

impl std::fmt::Display for AuthMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Serialize::serialize(self, f)
    }
}

/// An object of whatever the user likes.
pub type Free = serde_json::Map<String, serde_json::Value>;

documents! {
    /// Work for a program outside CommOS (a transcriber, say): what to look at, and what came of it.
    AIJob in "ai_jobs" {
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        consumer_key: Option<String>,
        #[serde(default)]
        input_refs: Vec<String>,
        #[serde(default)]
        status: AIJobStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_object_id: Option<Uuid>,
    }
    /// Something somebody did. The hashes tie it to the entry before: see `control::audit`.
    AuditEntry in "audit" {
        actor_ref: String,
        action: String,
        target_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before_ref: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_ref: Option<String>,
        at: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
    }
    /// Something to do whenever something happens: see `control::automations`.
    Automation in "automations" {
        trigger: Free,
        action: Free,
        #[serde(default = "yes")]
        enabled: bool,
    }
    /// How another program signs in, and what it may do. `hash` is of the key, which itself is not kept.
    ApiKey in "api_keys" {
        name: String,
        capabilities: Vec<String>,
        hash: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
        /// To the hour.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_used_at: Option<Timestamp>,
    }
    /// The name of something a user may be allowed to do.
    Capability in "capabilities" {
        key: String,
        #[serde(default)]
        description: String,
    }
    /// Who pays.
    CostCentre in "cost_centres" {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<Uuid>,
    }
    /// A part of the organisation.
    Department in "departments" {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_centre_id: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<Uuid>,
    }
    /// Proof that a user is who they say, for a while.
    Identity in "identities" {
        user_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_id: Option<Uuid>,
        method: AuthMethod,
        state: IdentityState,
        assurance_level: AssuranceLevel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
    }
    /// The tenant itself; its id is the tenant's.
    Organisation in "organisations" {
        name: String,
        slug: String,
        default_currency: Currency,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings: Option<Free>,
    }
    /// A certificate the platform's own authority has issued. Its private key is never part of it.
    Certificate in "certificates" {
        subject: String,
        #[serde(default)]
        names: Vec<String>,
        #[serde(default)]
        purpose: CertificatePurpose,
        #[serde(default)]
        state: CertificateState,
        serial: String,
        fingerprint: String,
        not_before: Timestamp,
        not_after: Timestamp,
        /// Where its key is kept.
        key_ref: String,
        /// The certificate and its authority's, PEM.
        chain: String,
    }
    /// A record of an extension to the platform.
    Plugin in "plugins" {
        name: String,
        plugin_version: String,
        #[serde(default)]
        capabilities: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resource_limits: Option<Free>,
        #[serde(default)]
        state: PluginState,
    }
    /// Where a secret is kept; never the secret itself.
    SecretReference in "secret_references" {
        name: String,
        secret_ref: String,
    }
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
        conditions: Option<Free>,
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
