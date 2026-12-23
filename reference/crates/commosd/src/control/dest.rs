//! Where a call goes: the typed form of a `destination_ref`.
//!
//! Routes, DIDs, IVR options, ring-group fallbacks and transfers all name their target with a short
//! string (`200`, `sip:200@host`, `external:+1415…`, `queue:<uuid>`). Parsing it in one place is
//! what lets every one of them reach every kind of destination.

use commos_core::common::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dest {
    /// An extension, by number.
    Extension(String),
    /// A number to dial out through a trunk, as written.
    External(String),
    RingGroup(Uuid),
    Queue(Uuid),
    Ivr(Uuid),
    /// A call flow: opening hours and the like.
    Flow(Uuid),
    /// Parked, to be picked up from another phone: in a particular place, by whom.
    Park { place: Option<u8>, by: Option<String> },
    Conference(Uuid),
    /// A feature code, as dialled.
    Code(String),
    /// Leave a message for this extension; `None` for whoever was dialled.
    Voicemail(Option<String>),
    /// Listen to messages: this mailbox, or `None` to ask which.
    Mailbox(Option<String>),
    /// Tell the caller this extension declined and offer to take a message.
    Declined(String),
    /// Send the caller's own audio back, to test a phone.
    Echo,
    /// End the call.
    Hangup,
}

impl Dest {
    /// Say who sends the call here, if this is a parking place: they are rung if nobody takes it.
    pub fn put_there_by(self, who: String) -> Dest {
        match self {
            Dest::Park { place, by: None } => Dest::Park { place, by: Some(who) },
            other => other,
        }
    }

    /// Parse a `destination_ref`. Never fails: anything without a known scheme is taken as a number
    /// to look up, which then fails to resolve in the normal way if it is nonsense.
    pub fn parse(r: &str) -> Dest {
        let r = r.trim().trim_start_matches('<').trim_end_matches('>');
        let (scheme, rest) = r.split_once(':').unwrap_or((r, ""));
        let rest = rest.trim();
        let id = |f: fn(Uuid) -> Dest| Uuid::parse(rest).ok().map(f);
        let named = (!rest.is_empty()).then(|| user(rest).to_string());
        let known = match scheme.to_ascii_lowercase().as_str() {
            "ringgroup" => id(Dest::RingGroup),
            "queue" => id(Dest::Queue),
            "ivr" => id(Dest::Ivr),
            "callflow" => id(Dest::Flow),
            "voicemail" => Some(Dest::Voicemail(named)),
            "mailbox" => Some(Dest::Mailbox(named)),
            "external" | "tel" if !rest.is_empty() => Some(Dest::External(user(rest).to_string())),
            "echo" => Some(Dest::Echo),
            "hangup" => Some(Dest::Hangup),
            "conference" => id(Dest::Conference),
            "park" => Some(Dest::Park { place: rest.parse().ok(), by: None }),
            "sip" | "sips" | "ext" => Some(Dest::Extension(user(rest).to_string())),
            _ => None,
        };
        known.unwrap_or_else(|| Dest::Extension(user(r).to_string()))
    }
}

/// The part of a SIP URI (its scheme already removed) before `@host` and any parameters.
fn user(s: &str) -> &str {
    let s = s.split('@').next().unwrap_or(s);
    s.split([';', '>']).next().unwrap_or(s).trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_form_in_use() {
        let ext = |s: &str| Dest::Extension(s.into());
        for r in ["200", "sip:200@host", "<sip:200@host:5060>", "ext:200", " sip:200@h;user=phone "] {
            assert_eq!(Dest::parse(r), ext("200"), "{r}");
        }
        assert_eq!(Dest::parse("external:+14155550100"), Dest::External("+14155550100".into()));
        assert_eq!(Dest::parse("tel:+14155550100"), Dest::External("+14155550100".into()));
        let id = Uuid::now_v7();
        assert_eq!(Dest::parse(&format!("queue:{id}")), Dest::Queue(id));
        assert_eq!(Dest::parse(&format!("ringgroup:{id}")), Dest::RingGroup(id));
        assert_eq!(Dest::parse(&format!("ivr:{id}")), Dest::Ivr(id));
        assert_eq!(Dest::parse("voicemail"), Dest::Voicemail(None));
        assert_eq!(Dest::parse("voicemail:200"), Dest::Voicemail(Some("200".into())));
        assert_eq!(Dest::parse("hangup"), Dest::Hangup);
        // A name where an id belongs is not a queue; it resolves (and fails) as a number.
        assert_eq!(Dest::parse("queue:sales"), ext("queue:sales"));
    }
}
