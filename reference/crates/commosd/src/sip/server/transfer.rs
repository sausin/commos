//! Transfer from a phone (RFC 3515, RFC 3891): somebody on a call hands the other party to somebody
//! else.
//!
//! - *Blind*: "connect them to 205". The other party goes to that destination as if they had dialled
//!   it, and the one transferring is done.
//! - *Attended*: they have called 205 themselves first, and now join the two together. That means
//!   moving a party from one call's task to another's, in the place of the one transferring.

use super::call::{Call, Event, Handover, Next};
use super::party::Party;
use super::*;
use crate::control::dest::Dest;
use crate::control::routing::Outcome;
use commos_core::events::call_transferred::TransferType;

impl SipServer {
    pub(super) async fn on_refer(self: &Arc<Self>, resp: &Responder, msg: &SipMessage) -> std::io::Result<()> {
        let Some(d) = self.dialog_of(msg).filter(|d| d.sent(msg) && !d.is_gone()) else {
            return self.reply(resp, msg, 481, "Call/Transaction Does Not Exist").await;
        };
        // Somebody outside could otherwise have us call anywhere, at our expense.
        if !d.internal.load(std::sync::atomic::Ordering::Relaxed) {
            return self.reply(resp, msg, 603, "Decline").await;
        }
        let Some(target) = msg.header("Refer-To").and_then(extract_uri) else {
            return self.reply(resp, msg, 400, "Bad Request").await;
        };
        let to = match replaces(&target) {
            Some(call_id) => {
                let other = self.dialogs.lock().expect("dialogs").get(&call_id).cloned();
                // Only one of their own calls.
                match other.filter(|o| o.internal.load(std::sync::atomic::Ordering::Relaxed)) {
                    Some(o) => Handover::Into(o),
                    None => return self.reply(resp, msg, 603, "Decline").await,
                }
            }
            None => match user_part(&target).map(percent_decode).filter(|n| !n.is_empty()) {
                Some(n) => Handover::To(n),
                None => return self.reply(resp, msg, 400, "Bad Request").await,
            },
        };
        self.reply(resp, msg, 202, "Accepted").await?;
        d.tell(Event::Refer { by: d.id, to });
        Ok(())
    }
}

impl Call {
    /// `leaving` is handing the caller over to `to`.
    pub(super) async fn hand_over(&mut self, leaving: &mut Party, to: Handover) -> Next {
        let by = leaving.who.number.clone();
        // Their phone shows the transfer as done, and only then is hung up on.
        let (server, dialog) = (self.server.clone(), leaving.dialog.clone());
        tokio::spawn(async move {
            let headers =
                [("Event", "refer".to_string()), ("Subscription-State", "terminated;reason=noresource".into())];
            let body = Some(("message/sipfrag;version=2.0", "SIP/2.0 200 OK\r\n"));
            server.request_in(&dialog, "NOTIFY", &headers, body).await;
            server.bye(&dialog);
        });
        leaving.seen_off = true;
        self.payer = by.clone();
        match to {
            Handover::To(number) => {
                tracing::info!(call_id = %self.id, %by, to = %number, "transferred");
                self.note_transfer(number.clone(), TransferType::Blind, &by).await;
                if let Some(place) = crate::control::parking::place(&number) {
                    return Next::Go(Dest::Park { place, by: Some(by) });
                }
                let dest = self.server.dialled(&number, &by).await;
                if !self.server.may_dial(&by, &number, &dest).await {
                    return self.unobtainable(403, "Forbidden", Outcome::Rejected("POLICY")).await;
                }
                Next::Go(dest)
            }
            Handover::Into(other) => {
                tracing::info!(call_id = %self.id, %by, "transferred into another call");
                self.note_transfer(other.peer_number(), TransferType::Attended, &by).await;
                Next::Leave(Box::new(move |party| {
                    other.tell(Event::Join { replacing: other.id, party: Box::new(party) });
                }))
            }
        }
    }

    async fn note_transfer(&self, to: String, kind: TransferType, by: &str) {
        let tenant = self.server.cfg.tenant;
        let r = self.server.svc.routing.transferred(tenant, self.id, to, kind, Some(by.to_string())).await;
        if let Err(e) = r {
            tracing::debug!(error = %e, call_id = %self.id, "recording a transfer");
        }
    }
}

/// The Call-ID in a `Refer-To` address that names a call to join (`sip:205@pbx?Replaces=…`).
fn replaces(uri: &str) -> Option<String> {
    let (_, headers) = uri.split_once('?')?;
    let value = headers.split('&').find_map(|h| {
        let (name, value) = h.split_once('=')?;
        name.eq_ignore_ascii_case("Replaces").then(|| percent_decode(value))
    })?;
    value.split(';').next().map(|id| id.trim().to_string())
}

pub(super) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(c) => {
                out.push(c);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_who_to_hand_over_to() {
        assert_eq!(replaces("sip:205@pbx?Replaces=abc%40host%3Bto-tag%3D1%3Bfrom-tag%3D2").as_deref(), Some("abc@host"));
        assert_eq!(replaces("sip:205@pbx?Foo=1&replaces=xyz").as_deref(), Some("xyz"));
        assert_eq!(replaces("sip:205@pbx"), None);
        assert_eq!(percent_decode("%2A97%"), "*97%");
    }
}
