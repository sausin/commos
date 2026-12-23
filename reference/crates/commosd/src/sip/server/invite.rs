//! Calls arriving, and INVITEs within them.

use super::*;
use super::call::{Call, Event};
use super::party::{Party, Who};
use super::sdp::{as_answer, requested_direction, with_direction};
use super::uac::Invite;
use crate::sip::codec::AudioMedia;

impl SipServer {
    pub(super) async fn on_invite(self: &Arc<Self>, resp: &Responder, msg: SipMessage) -> std::io::Result<()> {
        let src = resp.peer();
        if let Some(d) = self.dialog_of(&msg) {
            match d.repeats(&msg) {
                Some(Some(said)) => return resp.send(said.as_bytes()).await,
                Some(None) => return self.reply(resp, &msg, 100, "Trying").await,
                None if msg.to_tag().is_some() && !d.is_gone() => return self.on_reinvite(resp, &msg, &d).await,
                None => {}
            }
        }
        if msg.to_tag().is_some() {
            return self.reply(resp, &msg, 481, "Call/Transaction Does Not Exist").await;
        }

        let from = msg.header("From").and_then(extract_uri).unwrap_or_else(|| format!("sip:{src}"));
        let to = msg.request_uri().unwrap_or("sip:unknown").to_string();

        // An unauthenticated INVITE is challenged before any Call is created; the phone re-sends
        // with credentials. (REGISTER auth already limits who is reachable; challenging INVITE too
        // stops direct unauthenticated dialling.)
        let carrier = self.is_carrier(&msg, src).await;
        if !carrier && self.auth_required_from(resp) {
            let Some(user) = self.digest_ok(&msg, "INVITE", src.ip()).await else {
                tracing::info!(%src, "SIP INVITE challenged (digest auth required)");
                return self.send_challenge(resp, &msg).await;
            };
            // A device may only call as itself, or CDRs and caller ID could be forged.
            if !user_part(&from).is_some_and(|u| u.eq_ignore_ascii_case(&user)) {
                tracing::warn!(%src, authed = %user, %from, "INVITE refused: From is not the authenticated user");
                return self.reply(resp, &msg, 403, "Forbidden").await;
            }
        }
        // A carrier's calls may reach our numbers and nothing else, or a stranger could call out
        // through us at our expense.
        let inbound = if carrier { self.number_called(&msg).await } else { None };
        if carrier && inbound.is_none() {
            tracing::warn!(%src, %to, "a carrier sent a call for a number that is not set up. Add it in the \
                dashboard under Outside lines.");
            return self.reply(resp, &msg, 404, "Not Found").await;
        }
        self.reply(resp, &msg, 100, "Trying").await?;

        let number = user_part(&from).unwrap_or_default().to_string();
        let who = Who {
            internal: !carrier && self.is_ours(&number).await,
            name: msg.header("From").and_then(header_display_name),
            number,
        };
        let refused = msg.clone();
        let party = match Party::calling(self, msg, resp, who).await {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
                tracing::warn!(%from, "a browser called in a way we cannot encrypt");
                return resp.send(message::response(&refused, 488, "Not Acceptable Here").as_bytes()).await;
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot open a socket for a call's audio");
                return resp.send(message::response(&refused, 500, "Server Internal Error").as_bytes()).await;
            }
        };
        tracing::info!(%from, %to, %src, "incoming call");
        Call::incoming(self.clone(), party, from, to, inbound).await;
        Ok(())
    }

    /// An INVITE within a call: hold, resume, or a session refresh.
    async fn on_reinvite(&self, resp: &Responder, msg: &SipMessage, d: &Arc<Dialog>) -> std::io::Result<()> {
        let body = String::from_utf8_lossy(msg.body()).into_owned();
        let ours = d.sdp();
        d.reinvited(msg);
        let mut sdp = ours.clone();
        if !body.trim().is_empty() {
            // We agreed a codec with the other party too, so it cannot change from this side alone.
            let agreed = AudioMedia::parse(&ours).preferred_audio();
            if !agreed.is_some_and(|c| AudioMedia::parse(&body).offers(&c)) {
                let r = self.response(msg, d, 488, "Not Acceptable Here", None, resp);
                d.responded(&r);
                return resp.send(r.as_bytes()).await;
            }
            let (flowing, held) = requested_direction(&body);
            sdp = as_answer(&with_direction(&ours, flowing));
            if ours.contains("a=crypto") {
                if let Some(k) = sdes::CryptoAttr::from_sdp(&body) {
                    d.tell(Event::Rekey(d.id, k.key_salt));
                }
            }
            d.tell(Event::Hold(d.id, held));
        }
        let sdp = d.sending_sdp(&sdp);
        let ok = self.response(msg, d, 200, "OK", Some(&sdp), resp);
        d.responded(&ok);
        resp.send(ok.as_bytes()).await
    }

    /// Change the audio terms with a party already on a call. Returns their answer.
    pub(super) async fn reinvite(self: &Arc<Self>, d: &Arc<Dialog>, sdp: &str) -> Option<String> {
        let flow = d.flow();
        let (uri, mut headers) = d.invite_headers();
        headers.push(("Contact", self.contact("commos", &flow)));
        let inv = Invite {
            flow,
            uri,
            headers,
            cseq: d.next_cseq(),
            sdp: sdp.to_string(),
            creds: None,
            ring: NON_INVITE_TIMEOUT,
            no_reply: NON_INVITE_TIMEOUT,
        };
        let (resp, cseq) = self.invite(inv, |_| {}).await.ok()?;
        self.accept(d, &resp, cseq).await;
        Some(String::from_utf8_lossy(resp.body()).into_owned())
    }

    /// The caller gave up before we answered.
    pub(super) async fn on_cancel(&self, resp: &Responder, msg: &SipMessage) -> std::io::Result<()> {
        let Some(d) = self.dialog_of(msg) else {
            return self.reply(resp, msg, 481, "Call/Transaction Does Not Exist").await;
        };
        // Too late if it was answered already; the caller will send a BYE.
        d.tell(Event::Cancelled(d.id));
        self.reply(resp, msg, 200, "OK").await
    }

    /// A response to an INVITE, from our end of the dialog.
    pub(super) fn response(
        &self,
        msg: &SipMessage,
        d: &Dialog,
        status: u16,
        reason: &str,
        sdp: Option<&str>,
        resp: &Responder,
    ) -> String {
        let mut out = format!("SIP/2.0 {status} {reason}\r\n");
        for name in ["Via", "Record-Route"] {
            for v in msg.header_all(name) {
                out.push_str(&format!("{name}: {v}\r\n"));
            }
        }
        out.push_str(&format!("From: {}\r\n", msg.header("From").unwrap_or_default()));
        out.push_str(&format!("To: {}\r\n", d.local()));
        out.push_str(&format!("Call-ID: {}\r\n", d.call_id));
        out.push_str(&format!("CSeq: {}\r\n", msg.header("CSeq").unwrap_or_default()));
        out.push_str(&format!("Contact: {}\r\n", self.contact("commos", resp)));
        out.push_str("Allow: INVITE, ACK, BYE, CANCEL, OPTIONS, INFO, REFER, SUBSCRIBE, NOTIFY\r\nSupported: replaces\r\nServer: commosd\r\n");
        match sdp {
            Some(sdp) => {
                out.push_str(&format!("Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}", sdp.len()))
            }
            None => out.push_str("Content-Length: 0\r\n\r\n"),
        }
        out
    }

    /// Send a final response to an INVITE, repeating it until it is acknowledged.
    pub(super) fn respond_until_acked(self: &Arc<Self>, d: &Arc<Dialog>, resp: Responder, response: String) {
        d.responded(&response);
        let (server, d) = (self.clone(), d.clone());
        tokio::spawn(async move {
            let _ = resp.send(response.as_bytes()).await;
            let deadline = tokio::time::sleep(INVITE_LIFETIME);
            tokio::pin!(deadline);
            let mut interval = T1;
            loop {
                tokio::select! {
                    _ = d.confirmed.notified() => break,
                    _ = &mut deadline => break,
                    // Over a stream it cannot be lost, only never acknowledged.
                    _ = tokio::time::sleep(interval), if resp.is_datagram() => {
                        let _ = resp.send(response.as_bytes()).await;
                        interval = (interval * 2).min(T2);
                    }
                }
            }
            if d.is_gone() {
                server.forget(&d);
            }
        });
    }
}
