//! REGISTER, and requests within a call.

use super::*;
use crate::sip::dtmf;

impl SipServer {
    /// INFO: a key pressed on a phone that does not send them with its audio.
    pub(super) async fn on_info(&self, resp: &Responder, msg: &SipMessage) -> std::io::Result<()> {
        let Some(d) = self.dialog_of(msg) else {
            return self.reply(resp, msg, 481, "Call/Transaction Does Not Exist").await;
        };
        if let Some(digit) = dtmf::parse_info_dtmf(&String::from_utf8_lossy(msg.body())) {
            d.tell(Event::Digit(d.id, digit));
        }
        self.reply(resp, msg, 200, "OK").await
    }

    /// BYE: a party hung up.
    pub(super) async fn on_bye(&self, resp: &Responder, msg: &SipMessage) -> std::io::Result<()> {
        let known = self.dialog_of(msg).filter(|d| d.sent(msg));
        let Some(d) = known else {
            return self.reply(resp, msg, 481, "Call/Transaction Does Not Exist").await;
        };
        if d.end() {
            self.forget(&d);
            d.tell(Event::Gone(d.id));
        }
        self.reply(resp, msg, 200, "OK").await
    }

    /// REGISTER: bind the AoR to its contact and confirm with a `200 OK`.
    pub(super) async fn on_register(
        self: &Arc<Self>,
        resp: &Responder,
        msg: &SipMessage,
    ) -> std::io::Result<()> {
        let src = resp.peer();
        // Digest auth gate (Volume 9): an unauthenticated REGISTER is challenged with 401 +
        // WWW-Authenticate; the phone re-sends with credentials we verify against its stored
        // per-device secret. Auth is enforced when configured, and always for a public source.
        let authed_user = if self.auth_required_from(resp) {
            match self.digest_ok(msg, "REGISTER", src.ip()).await {
                Some(user) => Some(user),
                None => {
                    tracing::info!(%src, "SIP REGISTER challenged (digest auth required)");
                    return self.send_challenge(resp, msg).await;
                }
            }
        } else {
            None
        };

        let aor = match msg.register_aor() {
            Some(a) if !a.is_empty() => a,
            _ => {
                tracing::debug!(%src, "REGISTER without a usable To/From AoR");
                return self.reply(resp, msg, 400, "Bad Request").await;
            }
        };

        // Identity binding: a device authenticated as `user` may only register its own AoR. This
        // stops a device that holds one extension's credential from hijacking another extension's
        // registration (and thus its calls/voicemail) by putting a different AoR in To/From.
        if let Some(user) = &authed_user {
            if !user_part(&aor).is_some_and(|u| u.eq_ignore_ascii_case(user)) {
                tracing::warn!(
                    %src, authed = %user, aor = %aor,
                    "SIP REGISTER rejected: authenticated user does not own the registered AoR"
                );
                return self.reply(resp, msg, 403, "Forbidden").await;
            }
        }
        let expires = msg.expires();
        let contact = msg.contact_uri().unwrap_or_else(|| format!("sip:{}", src));

        let before = user_part(&aor).map(|u| !self.svc.registrations.for_user(self.cfg.tenant, u).is_empty());
        let reg = self.svc.registrations.register(
            self.cfg.tenant,
            aor.clone(),
            contact.clone(),
            msg.user_agent().map(str::to_string),
            expires,
            Some(resp.clone()),
        );
        tracing::info!(%aor, %contact, expires, registration_id = %reg.id, "SIP REGISTER");

        let extra = [
            ("Contact", format!("<{contact}>;expires={expires}")),
            ("Expires", expires.to_string()),
        ];
        let sent = resp.send(message::response_with(msg, 200, "OK", &extra).as_bytes()).await;

        // A returning phone should light its message-waiting lamp, after the 200 OK so that the
        // response is never delayed.
        let (was_here, is_here) = (before == Some(true), expires > 0);
        let server = self.clone();
        tokio::spawn(async move {
            match (was_here, is_here) {
                (false, true) => server.svc.phones.came(&reg, src.ip()).await,
                (true, false) if server.svc.registrations.for_user(reg.tenant_id, reg.user()).is_empty() => {
                    server.svc.phones.left(&reg).await
                }
                _ => {}
            }
            if server.cfg.voicemail_enabled && is_here {
                server.show_waiting(reg.user(), true).await;
            }
        });
        sent
    }
}
