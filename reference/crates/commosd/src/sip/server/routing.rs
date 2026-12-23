//! What a dialled number means, and which trunk an outside call goes through.

use super::*;
use crate::control::dest::Dest;
use crate::control::rules::Say;
use crate::control::{dialplan, policy};
use commos_core::entities::gateway::{Gateway, GatewayHealth, GatewayKind};

/// Why a call cannot go out.
pub(super) enum NoWayOut {
    /// Policy forbids it.
    Denied,
    /// Whoever it is has to say who they are first.
    WhoIsIt,
    /// It is not a number that can be dialled outside.
    NotANumber,
    /// There is no trunk set up.
    NoTrunk,
}

impl SipServer {
    /// Point out extensions that cannot be dialled because the number means something else.
    pub async fn warn_about_shadowed_extensions(&self) {
        for number in self.svc.table.get().await.extensions.keys().filter(|n| self.is_emergency(n)) {
            tracing::warn!(%number, "this extension has the number of an emergency service, which is what \
                dialling it calls. Give the phone another number.");
        }
    }

    /// Whether `number` is one of our extensions.
    pub(super) async fn is_ours(&self, number: &str) -> bool {
        !number.is_empty()
            && (!self.svc.registrations.for_user(self.cfg.tenant, number).is_empty()
                || self.svc.table.get().await.extensions.contains_key(number))
    }

    /// Whether `number` always calls the emergency services, whatever else it might mean here.
    pub(super) fn is_emergency(&self, number: &str) -> bool {
        self.cfg.emergency_numbers.iter().any(|n| n == number)
            || policy::national_emergency_numbers(&self.cfg.default_cc).contains(&number)
    }

    /// The emergency number `dialled` reaches, if it does: also with the leading 9 that people used
    /// to an office switchboard put in front (`9911`), where that means nothing else.
    pub(super) async fn emergency_number(&self, dialled: &str) -> Option<String> {
        if self.is_emergency(dialled) {
            return Some(dialled.into());
        }
        if self.is_ours(dialled).await {
            return None;
        }
        if let Some(n) = dialled.strip_prefix('9').filter(|n| self.is_emergency(n)) {
            return Some(n.into());
        }
        policy::is_emergency(dialled).then(|| dialled.into())
    }

    /// What a number dialled by a party (or named in a request URI) means.
    pub(super) async fn dialled(&self, number: &str, caller: &str) -> Dest {
        if let Some(n) = self.emergency_number(number).await {
            return Dest::External(n);
        }
        match number {
            "*97" => return Dest::Mailbox(Some(caller.to_string())),
            "*98" => return Dest::Mailbox(None),
            "*43" => return Dest::Echo,
            code if features::is_code(code) => return Dest::Code(code.into()),
            _ => {}
        }
        let e164 = dialplan::normalize_e164(number, &self.cfg.default_cc);
        let mut table = self.svc.table.get().await;
        for attempt in 0..2 {
            if table.extensions.contains_key(number) {
                return Dest::Extension(number.into());
            }
            if let Some(dest) = e164.as_ref().and_then(|n| table.dids.get(n)) {
                return Dest::parse(dest);
            }
            if attempt == 0 {
                if !self.svc.registrations.for_user(self.cfg.tenant, number).is_empty() {
                    break;
                }
                // It may only just have been added.
                table = self.svc.table.get_after_miss().await;
            }
        }
        match e164 {
            Some(_) if !self.is_ours(number).await => Dest::External(number.into()),
            _ => Dest::Extension(number.into()),
        }
    }

    /// The gateways to try for an outside `number`, best first, and the number to ask them for.
    /// `payer` is the extension whose doing the call is, which decides what is allowed.
    pub(super) async fn way_out(&self, number: &str, payer: &str, identified: bool) -> Result<(Vec<Gateway>, String), NoWayOut> {
        let emergency = self.emergency_number(number).await;
        let to = match &emergency {
            Some(n) => n.clone(),
            None => dialplan::normalize_e164(number, &self.cfg.default_cc).ok_or(NoWayOut::NotANumber)?,
        };
        if emergency.is_none() {
            let rule = self.rule_for(payer, &to).await;
            match rule {
                Some(Say::No) => {
                    tracing::info!(number = %to, %payer, "outside call refused by a calling rule");
                    return Err(NoWayOut::Denied);
                }
                Some(Say::AskWho) if !identified => return Err(NoWayOut::WhoIsIt),
                _ => {}
            }
            if let Err(reason) = self.svc.routing.check_egress(self.cfg.tenant, &to, rule.is_some()) {
                tracing::warn!(number = %to, %reason, "outside call refused by policy");
                return Err(NoWayOut::Denied);
            }
        }
        let table = self.svc.table.get().await;
        let mut gateways: Vec<Gateway> = table
            .gateways
            .iter()
            .filter(|g| g.kind == GatewayKind::Sip && g.address.as_deref().is_some_and(|a| !a.is_empty()))
            .filter(|g| g.is_enabled() || emergency.is_some())
            .cloned()
            .collect();
        // One that seems to be down comes last, but is still tried: it may only be ignoring our checks.
        gateways.sort_by_key(|g| (!g.is_enabled(), g.health != GatewayHealth::Online));
        if gateways.is_empty() {
            tracing::error!(number = %to, emergency = emergency.is_some(),
                "OUTSIDE CALL FAILED: no trunk is set up (or all are turned off). Add one in the dashboard under Outside lines.");
            return Err(NoWayOut::NoTrunk);
        }
        Ok((gateways, to))
    }
}
