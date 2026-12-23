//! SIP digest authentication for the B2BUA: nonce issue/replay-guard and challenge.

use super::*;
use hmac::{Hmac, Mac};

/// How long a challenge nonce stays valid (seconds).
const NONCE_TTL: i64 = 300;

/// The nonces we challenge with. Each says itself when it runs out and carries our signature, so that
/// nothing has to be kept for those never answered, which a flood of requests could make a great many.
pub(super) struct Nonces {
    key: [u8; 32],
    /// Those answered correctly: when they run out, and the highest nonce-count seen. A captured,
    /// validly-signed request cannot be replayed, because its count is no longer higher than that.
    used: Mutex<HashMap<String, (i64, u32)>>,
}

impl Default for Nonces {
    fn default() -> Self {
        let mut key = [0; 32];
        getrandom::getrandom(&mut key).expect("the OS has randomness");
        Nonces { key, used: Mutex::default() }
    }
}

impl Nonces {
    fn sign(&self, body: &str) -> String {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&self.key).expect("any length will do");
        mac.update(body.as_bytes());
        mac.finalize().into_bytes()[..16].iter().map(|b| format!("{b:02x}")).collect()
    }

    fn issue_until(&self, exp: i64) -> String {
        let mut unique = [0; 8];
        getrandom::getrandom(&mut unique).expect("the OS has randomness");
        let body = format!("{exp:010x}{:016x}", u64::from_be_bytes(unique));
        format!("{body}{}", self.sign(&body))
    }

    pub fn issue(&self) -> String {
        self.issue_until(now_unix() + NONCE_TTL)
    }

    /// Whether `nonce` is one we issued and unexpired, and `nc` (if the client sent a nonce-count) is
    /// higher than any accepted for it. Changes nothing: a wrong password must not use a nonce up.
    pub fn check(&self, nonce: &str, nc: Option<&str>) -> bool {
        let Some((body, signature)) = nonce.split_at_checked(26) else { return false };
        let exp = i64::from_str_radix(body.get(..10).unwrap_or_default(), 16).unwrap_or(0);
        if exp <= now_unix() || self.sign(body) != signature {
            return false;
        }
        match self.used.lock().expect("nonces").get(nonce) {
            None => true,
            Some((_, highest)) => nc.and_then(parse_nc).is_some_and(|n| n > *highest),
        }
    }

    /// Note a successful login with `nonce`. From a client that sends no `nc` it is good only once.
    pub fn commit(&self, nonce: &str, nc: Option<&str>) {
        let now = now_unix();
        let nc = nc.and_then(parse_nc).unwrap_or(u32::MAX);
        let mut used = self.used.lock().expect("nonces");
        used.retain(|_, (exp, _)| *exp > now);
        let (_, highest) = used.entry(nonce.to_string()).or_insert((now + NONCE_TTL, 0));
        *highest = (*highest).max(nc);
    }
}

impl SipServer {
    /// Verify the request's `Authorization` digest for `method` against the stored per-device
    /// secret. On success returns the authenticated **username** so the caller can bind it to the
    /// request's claimed identity (REGISTER AoR / INVITE From); `None` on any failure. Enforces
    /// nonce validity and replay protection.
    pub(super) async fn digest_ok(&self, msg: &SipMessage, method: &str, from: IpAddr) -> Option<String> {
        let creds = msg
            .header("Authorization")
            .and_then(crate::sip::digest::Credentials::parse)?;
        if !self.nonces.check(&creds.nonce, creds.nc.as_deref()) {
            return None;
        }
        let secret = match self
            .svc
            .store
            .get_sip_credential(self.cfg.tenant, &creds.username)
            .await
        {
            Ok(secret) => secret,
            Err(e) => {
                tracing::error!(error = %e, "cannot look up a phone's password");
                return None;
            }
        };
        if !secret.is_some_and(|s| crate::sip::digest::verify(&creds, method, &s)) {
            self.svc.door.wrong(from);
            return None;
        }
        self.svc.door.right(from);
        // Authentication succeeded — advance/consume the nonce so this exact request can't be
        // replayed within the nonce's lifetime.
        self.nonces.commit(&creds.nonce, creds.nc.as_deref());
        Some(creds.username)
    }

    /// Whether digest auth must be enforced for a request from `src`. Always enforced when
    /// `require_auth` is configured; additionally enforced (regardless of the flag) for any
    /// **untrusted (public) source address**, so an internet-exposed SIP port never accepts an
    /// unauthenticated REGISTER/INVITE even in a zero-config deployment. And always for a browser: any
    /// web page that somebody here has open could connect to us, without their knowing.
    pub(super) fn auth_required_from(&self, resp: &Responder) -> bool {
        self.cfg.require_auth || resp.is_web() || !crate::net::is_trusted_ip(&resp.peer().ip())
    }

    /// Send a `401 Unauthorized` with a fresh digest challenge, prompting the phone to
    /// re-send the request with an `Authorization` header.
    pub(super) async fn send_challenge(
        &self,
        resp: &Responder,
        msg: &SipMessage,
    ) -> std::io::Result<()> {
        let challenge = crate::sip::digest::Challenge::new(self.cfg.realm.clone(), self.nonces.issue());
        let reply = message::response_with(
            msg,
            401,
            "Unauthorized",
            &[("WWW-Authenticate", challenge.header_value())],
        );
        resp.send(reply.as_bytes()).await
    }
}

/// Current unix time in seconds (for nonce expiry).
fn now_unix() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Parse a digest `nc` (nonce-count) value — up to 8 hex digits per RFC 2617 — into a number
/// for the replay guard. Returns `None` for a missing/malformed value (treated as "no nc").
fn parse_nc(s: &str) -> Option<u32> {
    let t = s.trim();
    if t.is_empty() || t.len() > 8 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(t, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonces() {
        let n = Nonces::default();
        let a = n.issue();
        assert_ne!(a, n.issue());
        assert!(n.check(&a, None) && n.check(&a, Some("00000001")));
        // Each count works once, and only going up.
        n.commit(&a, Some("00000001"));
        assert!(!n.check(&a, Some("00000001")) && n.check(&a, Some("00000002")));
        assert!(!n.check(&a, None));
        // Without a count, a nonce works once.
        let b = n.issue();
        n.commit(&b, None);
        assert!(!n.check(&b, None) && !n.check(&b, Some("00000009")));
        // Run out, changed, or somebody else's.
        assert!(!n.check(&n.issue_until(now_unix() - 1), None));
        let mut forged = n.issue();
        forged.replace_range(3..4, if &forged[3..4] == "f" { "e" } else { "f" });
        assert!(!n.check(&forged, None));
        assert!(!n.check(&Nonces::default().issue(), None));
        for junk in ["", "abc", &"é".repeat(40), &"0".repeat(58)] {
            assert!(!n.check(junk, None));
        }
    }

    #[test]
    fn parse_nc_accepts_hex_and_rejects_junk() {
        assert_eq!(parse_nc("00000001"), Some(1));
        assert_eq!(parse_nc("0000000a"), Some(10));
        assert_eq!(parse_nc("ffffffff"), Some(u32::MAX));
        // Malformed / overlong / non-hex → None (treated as "no nc").
        assert_eq!(parse_nc(""), None);
        assert_eq!(parse_nc("zzzz"), None);
        assert_eq!(parse_nc("100000000"), None); // 9 hex digits
    }
}
