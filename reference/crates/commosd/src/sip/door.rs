//! Who may talk to the SIP port: keeps password guessers, scanners and floods away from the rest.
//!
//! Anybody on the local network is let through. A stranger may only say so much per second, and one
//! who keeps giving wrong passwords is not listened to for an hour. Only answers to a challenge of
//! ours count as wrong passwords: over UDP anybody can pretend to be calling from any address, but
//! not hear what we say to it, so nobody can have somebody else blocked. Carriers are never kept out.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use commos_core::common::Timestamp;
use serde::Serialize;

/// This many wrong passwords…
const MAX_WRONG: u32 = 10;
/// …none longer after the one before than this…
const FORGET: Duration = Duration::from_secs(600);
/// …and nothing more is accepted for this long.
const BLOCK: Duration = Duration::from_secs(3600);

/// How much a stranger may say: messages per second, and how many at once.
const STRANGER: (f64, f64) = (40.0, 200.0);
/// The same for an address phones have logged in from. There may be a whole office behind it.
const KNOWN: (f64, f64) = (400.0, 2000.0);
/// How many addresses to keep track of. When a flood comes from more, the rest share one allowance.
const MAX_SOURCES: usize = 20_000;

/// What scanners looking for phone systems to abuse call themselves.
const SCANNERS: [&str; 9] = [
    "friendly-scanner", "sipvicious", "sipcli", "sip-scan", "sundayddr", "vaxsipuseragent", "pplsip", "iwar", "sipsak",
];

struct Source {
    wrong: u32,
    known: bool,
    allowance: f64,
    at: Instant,
}

/// An address that is not listened to.
#[derive(Clone, Debug, Serialize)]
pub struct Blocked {
    pub address: IpAddr,
    pub since: Timestamp,
    /// How much longer, in seconds.
    pub seconds_left: u64,
    /// How often it has tried to say something since.
    pub ignored: u64,
    #[serde(skip)]
    until: Option<Instant>,
}

type Exempt = Box<dyn Fn(IpAddr) -> bool + Send + Sync>;

#[derive(Default)]
pub struct Door {
    sources: Mutex<HashMap<IpAddr, Source>>,
    blocked: RwLock<HashMap<IpAddr, Mutex<Blocked>>>,
    /// Who is never kept out, however they behave.
    exempt: RwLock<Option<Exempt>>,
    /// How many messages have been ignored since we started.
    ignored: AtomicU64,
}

impl Door {
    pub fn never_block(&self, exempt: impl Fn(IpAddr) -> bool + Send + Sync + 'static) {
        *self.exempt.write().expect("door") = Some(Box::new(exempt));
    }

    fn is_exempt(&self, ip: IpAddr) -> bool {
        self.exempt.read().expect("door").as_ref().is_some_and(|e| e(ip))
    }

    /// Whether to read a message from `ip`.
    pub fn may_speak(&self, ip: IpAddr) -> bool {
        if crate::net::is_trusted_ip(&ip) {
            return true;
        }
        let ok = !self.is_blocked(ip) && (self.within_allowance(ip) || self.is_exempt(ip));
        if !ok {
            self.ignored.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    /// Whether to accept a connection from `ip`.
    pub fn may_enter(&self, ip: IpAddr) -> bool {
        self.may_speak(ip)
    }

    fn is_blocked(&self, ip: IpAddr) -> bool {
        let over = {
            let blocked = self.blocked.read().expect("door");
            let Some(b) = blocked.get(&ip) else { return false };
            let mut b = b.lock().expect("door");
            b.ignored += 1;
            b.until.is_none_or(|t| t <= Instant::now())
        };
        if over {
            self.blocked.write().expect("door").remove(&ip);
        }
        !over
    }

    fn within_allowance(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut sources = self.sources.lock().expect("door");
        // Nobody has this address: it stands for everybody there is no room for.
        let ip = if sources.len() >= MAX_SOURCES && !sources.contains_key(&ip) {
            IpAddr::from([0, 0, 0, 0])
        } else {
            ip
        };
        let s = sources
            .entry(ip)
            .or_insert(Source { wrong: 0, known: false, allowance: STRANGER.1, at: now });
        let (rate, most) = if s.known { KNOWN } else { STRANGER };
        s.allowance = (s.allowance + now.duration_since(s.at).as_secs_f64() * rate).min(most);
        s.at = now;
        let ok = s.allowance >= 1.0;
        if ok {
            s.allowance -= 1.0;
        }
        ok
    }

    /// Whether it is a program looking for phone systems to abuse. It gets no answer at all, so that it
    /// moves on.
    pub fn is_scanner(&self, ip: IpAddr, user_agent: Option<&str>) -> bool {
        let Some(ua) = user_agent.filter(|_| !crate::net::is_trusted_ip(&ip)) else { return false };
        let ua = ua.to_ascii_lowercase();
        let yes = SCANNERS.iter().any(|s| ua.contains(s));
        if yes {
            self.ignored.fetch_add(1, Ordering::Relaxed);
        }
        yes
    }

    /// Somebody at `ip` gave a wrong password in answer to a challenge of ours.
    pub fn wrong(&self, ip: IpAddr) {
        if crate::net::is_trusted_ip(&ip) || self.is_exempt(ip) {
            return;
        }
        let now = Instant::now();
        {
            let mut sources = self.sources.lock().expect("door");
            let Some(s) = sources.get_mut(&ip) else { return };
            s.wrong += 1;
            if s.wrong < MAX_WRONG {
                return;
            }
            sources.remove(&ip);
        }
        tracing::warn!(address = %ip, "too many wrong SIP passwords; not listening to it for an hour");
        let b = Blocked {
            address: ip,
            since: Timestamp::now(),
            seconds_left: 0,
            ignored: 0,
            until: Some(now + BLOCK),
        };
        self.blocked.write().expect("door").insert(ip, Mutex::new(b));
    }

    /// Somebody at `ip` gave the right password.
    pub fn right(&self, ip: IpAddr) {
        if let Some(s) = self.sources.lock().expect("door").get_mut(&ip) {
            s.wrong = 0;
            s.known = true;
        }
    }

    /// Forget who has not been heard from in a while.
    pub fn sweep(&self) {
        let now = Instant::now();
        self.sources.lock().expect("door").retain(|_, s| now.duration_since(s.at) < FORGET);
        self.blocked
            .write()
            .expect("door")
            .retain(|_, b| b.get_mut().expect("door").until.is_some_and(|t| t > now));
    }

    /// Everybody who is blocked, the latest first.
    pub fn blocked(&self) -> Vec<Blocked> {
        let now = Instant::now();
        let all = self.blocked.read().expect("door");
        let mut all: Vec<Blocked> = all
            .values()
            .map(|b| {
                let b = b.lock().expect("door").clone();
                Blocked { seconds_left: b.until.map_or(0, |t| t.saturating_duration_since(now).as_secs()), ..b }
            })
            .filter(|b| b.seconds_left > 0)
            .collect();
        all.sort_by_key(|b| std::cmp::Reverse(b.seconds_left));
        all
    }

    pub fn unblock(&self, ip: IpAddr) -> bool {
        self.blocked.write().expect("door").remove(&ip).is_some()
    }

    pub fn ignored(&self) -> u64 {
        self.ignored.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_guesser_is_shut_out_and_can_be_let_back_in() {
        let d = Door::default();
        let guesser = ip("198.51.100.7");
        for _ in 0..MAX_WRONG {
            assert!(d.may_speak(guesser));
            d.wrong(guesser);
        }
        assert!(!d.may_speak(guesser));
        assert!(d.may_speak(ip("198.51.100.8")));
        let all = d.blocked();
        assert_eq!((all.len(), all[0].address, all[0].ignored), (1, guesser, 1));
        assert!(d.unblock(guesser));
        assert!(d.may_speak(guesser));
    }

    #[test]
    fn the_right_password_wipes_the_slate() {
        let d = Door::default();
        let office = ip("198.51.100.7");
        for _ in 0..3 {
            for _ in 0..MAX_WRONG - 1 {
                assert!(d.may_speak(office));
                d.wrong(office);
            }
            d.right(office);
        }
        assert!(d.blocked().is_empty());
    }

    #[test]
    fn our_own_network_and_carriers_are_never_shut_out() {
        let d = Door::default();
        d.never_block(|a| a == ip("198.51.100.9"));
        for who in ["192.168.1.5", "198.51.100.9"] {
            for _ in 0..1000 {
                assert!(d.may_speak(ip(who)), "{who}");
                d.wrong(ip(who));
            }
        }
        assert!(d.blocked().is_empty());
    }

    #[test]
    fn a_flood_is_cut_down_to_size() {
        let d = Door::default();
        let heard = |a: &str| (0..5000).filter(|_| d.may_speak(ip(a))).count();
        let stranger = heard("198.51.100.7");
        assert!((200..400).contains(&stranger), "{stranger}");
        assert!(d.may_speak(ip("198.51.100.8")));
        d.right(ip("198.51.100.8"));
        assert_eq!(d.ignored(), 5000 - stranger as u64);
    }

    #[test]
    fn more_sources_than_there_is_room_for() {
        let d = Door::default();
        let heard = (0..2 * MAX_SOURCES as u32).filter(|n| d.may_speak(IpAddr::from((0x0800_0000 + n).to_be_bytes()))).count();
        assert!((MAX_SOURCES..MAX_SOURCES + 1000).contains(&heard), "{heard}");
    }

    #[test]
    fn scanners_by_name() {
        let d = Door::default();
        assert!(d.is_scanner(ip("8.8.8.8"), Some("friendly-scanner")));
        assert!(!d.is_scanner(ip("8.8.8.8"), Some("Yealink SIP-T46S")));
        assert!(!d.is_scanner(ip("10.0.0.8"), Some("sipsak 0.9")));
    }
}
