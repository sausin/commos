//! Canonical events about the platform itself rather than a call — Rust projections of the
//! schemas of the same names in `contracts/json-schema/events/`.
//!
//! These carry no behaviour, so they are declared rather than written out; the test at the bottom
//! holds every declaration to its schema.

use serde::{Deserialize, Serialize};

use crate::common::{Timestamp, Uuid};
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
    CertificateIssued from "/certificates" about certificate_id { certificate_id: Uuid, subject: String }
    CertificateRenewed from "/certificates" about certificate_id { certificate_id: Uuid }
    CertificateRevoked from "/certificates" about certificate_id { certificate_id: Uuid, reason: String }
    AIJobQueued from "/ai/jobs" about job_id { job_id: Uuid, kind: String }
    AIJobStarted from "/ai/jobs" about job_id { job_id: Uuid }
    AIJobCompleted from "/ai/jobs" about job_id {
        job_id: Uuid, kind: String, consumer_key: String, result_object_id: Option<Uuid>, input_refs: Vec<String>,
    }
    AIJobFailed from "/ai/jobs" about job_id { job_id: Uuid, error: Option<String> }
    AuditEntryRecorded from "/audit" about audit_id { audit_id: Uuid, action: String, actor_ref: String }
    AuthenticationRequested from "/identities" about method { user_id: Option<Uuid>, method: String }
    AuthenticationSucceeded from "/identities" about user_id { identity_id: Uuid, user_id: Uuid, method: String }
    AuthenticationFailed from "/identities" about method { user_id: Option<Uuid>, method: String, reason: String }
    IdentityAuthenticated from "/identities" about identity_id {
        identity_id: Uuid, user_id: Uuid, device_id: Option<Uuid>, method: String, assurance_level: String,
    }
    IdentityExpired from "/identities" about identity_id { identity_id: Uuid }
    IdentityRevoked from "/identities" about identity_id { identity_id: Uuid, reason: Option<String> }
    /// An automation did what it is there for, because of the event named.
    AutomationTriggered from "/automations" about automation_id { automation_id: Uuid, trigger_event_id: Option<Uuid> }
    CapabilityGranted from "/users" about user_id { user_id: Uuid, capability: String }
    CapabilityRevoked from "/users" about user_id { user_id: Uuid, capability: String }
    ExportReady from "/billing/exports" about export_id { export_id: Uuid, object_id: Uuid }
    MessageDelivered from "/messages" about message_id { message_id: Uuid }
    MessageRead from "/messages" about message_id { message_id: Uuid, reader_ref: Option<String> }
    OrganisationUpdated from "/organisations" about organisation_id { organisation_id: Uuid }
    PluginInstalled from "/plugins" about plugin_id { plugin_id: Uuid, name: String, plugin_version: String }
    PluginDisabled from "/plugins" about plugin_id { plugin_id: Uuid }
    PluginUninstalled from "/plugins" about plugin_id { plugin_id: Uuid }
    PolicyUpdated from "/policies" about policy_id { policy_id: Uuid }
    /// A phone has been told to fetch its settings.
    ProvisioningStarted from "/devices" about device_id { device_id: Uuid }
    ProvisioningFinished from "/devices" about device_id { device_id: Uuid, result: String }
    /// A phone came on line. `device_id` is the phone, or the registration if we have no such phone.
    RegistrationSucceeded from "/registrations" about device_id {
        device_id: Uuid, extension: String, source_ip: Option<String>, expires_at: Timestamp,
    }
    /// It has not been heard of since.
    RegistrationLost from "/registrations" about device_id { device_id: Uuid, extension: String, last_seen_at: Timestamp }
    SecretReferenceUpdated from "/secrets" about secret_ref { secret_ref: String }
    ThreadClosed from "/threads" about thread_id { thread_id: Uuid }
    VideoRoomEnded from "/video-rooms" about room_id { room_id: Uuid, duration_ms: u64 }
    /// How well a call could be heard.
    MediaQualityReported from "/calls" about call_id { call_id: Uuid, mos: f64, jitter_ms: f64, packet_loss: f64 }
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
