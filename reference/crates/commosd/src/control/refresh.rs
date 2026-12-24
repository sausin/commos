//! Getting what a phone shows onto the phone: having it fetch its settings again after they have changed.
//!
//! Makes differ in how they take being asked to. We can tell whether one did, as it fetches its settings from us
//! (`api/provision.rs`): so ask in the gentle way first, and restart the phone if that did nothing. A phone that
//! is on a call is left alone until it is over, and one that is not there is asked once it is.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use commos_core::common::Uuid;
use tokio::time::{sleep, timeout, Instant};

use super::registrations::RegistrationRegistry;
use crate::sip::reboot::{ask_registered, Ask, RebootResult};
use crate::sip::Exchange;
use crate::store::Store;

/// How far it has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Progress {
    /// It has been asked.
    Updating,
    /// It has fetched its settings.
    Updated,
    /// It will be asked when the call is over.
    OnACall,
    /// It will be asked when it is there.
    Offline,
    /// It was asked several times and did not fetch them.
    NoAnswer,
}

/// How patient we are.
#[derive(Clone, Copy)]
pub struct Patience {
    /// With one asked to fetch its settings, and with one asked to restart.
    pub refresh: Duration,
    pub restart: Duration,
    /// Between looks at one that is on a call or not there, and for how long at most.
    pub look: Duration,
    pub most: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        let s = Duration::from_secs;
        Patience { refresh: s(12), restart: s(180), look: s(3), most: s(24 * 3600) }
    }
}

struct Task {
    progress: Progress,
    /// Which request this is: a later one takes the place of an earlier.
    turn: Uuid,
    fetched: Arc<tokio::sync::Notify>,
}

#[derive(Clone)]
pub struct Refresher {
    store: Arc<dyn Store>,
    registrations: RegistrationRegistry,
    exchange: Option<Arc<Exchange>>,
    media_ip: IpAddr,
    patience: Patience,
    /// By organisation and number.
    tasks: Arc<Mutex<HashMap<(Uuid, String), Task>>>,
}

impl Refresher {
    pub fn new(store: Arc<dyn Store>, registrations: RegistrationRegistry, exchange: Option<Arc<Exchange>>, media_ip: IpAddr, patience: Patience) -> Refresher {
        Refresher { store, registrations, exchange, media_ip, patience, tasks: Default::default() }
    }

    pub async fn restart(&self, tenant: Uuid, number: &str) -> RebootResult {
        self.ask(tenant, number, Ask::Restart).await
    }

    async fn ask(&self, tenant: Uuid, number: &str, ask: Ask) -> RebootResult {
        ask_registered(&self.registrations, &self.store, self.exchange.as_ref(), self.media_ip, tenant, number, ask).await
    }

    /// A phone has fetched its settings.
    pub fn fetched(&self, tenant: Uuid, number: &str) {
        if let Some(t) = self.tasks.lock().expect("tasks").get(&(tenant, number.to_string())) {
            t.fetched.notify_one();
        }
    }

    /// How far the last request has got; `None` if there was none since we started.
    pub fn progress(&self, tenant: Uuid, number: &str) -> Option<Progress> {
        self.tasks.lock().expect("tasks").get(&(tenant, number.to_string())).map(|t| t.progress)
    }

    /// See to it that this extension's phone shows what it should. `restart` if it is to restart anyway, to undo
    /// what somebody has changed on it. Returns where things stand at once.
    pub fn refresh(&self, tenant: Uuid, number: &str, restart: bool) -> Progress {
        let progress = self.look(tenant, number).unwrap_or(Progress::Updating);
        let (turn, fetched) = (Uuid::now_v7(), Arc::new(tokio::sync::Notify::new()));
        let task = Task { progress, turn, fetched: fetched.clone() };
        self.tasks.lock().expect("tasks").insert((tenant, number.to_string()), task);
        let (me, number) = (self.clone(), number.to_string());
        tokio::spawn(async move { me.see_to_it(tenant, number, turn, fetched, restart).await });
        progress
    }

    /// Why it cannot be asked now, if so.
    fn look(&self, tenant: Uuid, number: &str) -> Option<Progress> {
        if self.exchange.as_ref().is_some_and(|x| x.lit(tenant).items.iter().any(|l| l.number == number)) {
            return Some(Progress::OnACall);
        }
        let there = self.registrations.list(tenant).iter().any(|r| r.user() == number);
        (!there).then_some(Progress::Offline)
    }

    /// Note how far it is. `false` if a later request has taken over.
    fn note(&self, key: &(Uuid, String), turn: Uuid, progress: Progress) -> bool {
        match self.tasks.lock().expect("tasks").get_mut(key).filter(|t| t.turn == turn) {
            Some(t) => {
                t.progress = progress;
                true
            }
            None => false,
        }
    }

    async fn see_to_it(&self, tenant: Uuid, number: String, turn: Uuid, fetched: Arc<tokio::sync::Notify>, restart: bool) {
        let key = (tenant, number.clone());
        let until = Instant::now() + self.patience.most;
        // The way that is known to work with Grandstream's is a restart.
        let user_agent = |r: &Refresher| r.registrations.list(tenant).into_iter().find(|r| r.user() == number).and_then(|r| r.user_agent);
        let mut asks = [Ask::Refresh, Ask::Restart, Ask::Restart].into_iter().peekable();
        while Instant::now() < until {
            if let Some(why) = self.look(tenant, &number) {
                if !self.note(&key, turn, why) {
                    return;
                }
                // One that starts afresh fetches its settings without being asked.
                if timeout(self.patience.look, fetched.notified()).await.is_ok() {
                    self.note(&key, turn, Progress::Updated);
                    return;
                }
                continue;
            }
            let only_restarts = restart || user_agent(self).is_some_and(|ua| ua.to_ascii_lowercase().contains("grandstream"));
            if only_restarts {
                while asks.next_if_eq(&Ask::Refresh).is_some() {}
            }
            let Some(ask) = asks.next() else { break };
            if !self.note(&key, turn, Progress::Updating) {
                return;
            }
            let said = self.ask(tenant, &number, ask).await;
            tracing::debug!(%number, ?ask, ?said, "phone asked to fetch its settings");
            let patience = if ask == Ask::Refresh { self.patience.refresh } else { self.patience.restart };
            let asked = Instant::now();
            if matches!(said, RebootResult::Sent { .. }) && timeout(patience, fetched.notified()).await.is_ok() {
                tracing::info!(%number, ?ask, "phone has fetched its settings");
                self.note(&key, turn, Progress::Updated);
                return;
            }
            // Do not hurry one that could not be reached.
            sleep(self.patience.look.saturating_sub(asked.elapsed())).await;
        }
        if self.note(&key, turn, Progress::NoAnswer) {
            tracing::warn!(%number, "the phone did not fetch its settings, so it may show something old; restart it by hand");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UdpSocket;

    fn refresher() -> (Refresher, Uuid) {
        let ms = Duration::from_millis;
        let patience = Patience { refresh: ms(300), restart: ms(3000), look: ms(50), most: ms(20_000) };
        let store = Arc::new(crate::store::MemStore::new());
        (Refresher::new(store, RegistrationRegistry::new(), None, "127.0.0.1".parse().unwrap(), patience), Uuid::now_v7())
    }

    async fn phone(r: &Refresher, tenant: Uuid, user_agent: &str) -> UdpSocket {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let contact = format!("sip:101@{}", socket.local_addr().unwrap());
        r.registrations.register(tenant, "sip:101@127.0.0.1".into(), contact, Some(user_agent.into()), 3600, None);
        socket
    }

    /// The next thing the phone is asked, other than what it has been asked before.
    async fn asked(phone: &UdpSocket, before: &str) -> String {
        let mut buf = [0; 2000];
        loop {
            let (n, from) = timeout(Duration::from_secs(20), phone.recv_from(&mut buf)).await.unwrap().unwrap();
            let msg = String::from_utf8_lossy(&buf[..n]).into_owned();
            let line = |p: &str| msg.lines().find(|l| l.starts_with(p)).unwrap().to_string();
            let answer = format!("SIP/2.0 200 OK\r\n{}\r\nContent-Length: 0\r\n\r\n", line("Via:"));
            phone.send_to(answer.as_bytes(), from).await.unwrap();
            let event = line("Event:");
            if event != before {
                return event;
            }
        }
    }

    async fn reaches(r: &Refresher, tenant: Uuid, progress: Progress) {
        for _ in 0..2000 {
            if r.progress(tenant, "101") == Some(progress) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("still {:?}, not {progress:?}", r.progress(tenant, "101"));
    }

    #[tokio::test]
    async fn a_phone_that_can_is_not_restarted() {
        let (r, t) = refresher();
        let p = phone(&r, t, "snomD345/10.1").await;
        assert_eq!(r.refresh(t, "101", false), Progress::Updating);
        assert_eq!(asked(&p, "").await, "Event: check-sync;reboot=false");
        r.fetched(t, "101");
        reaches(&r, t, Progress::Updated).await;
    }

    #[tokio::test]
    async fn one_that_does_nothing_is_restarted_and_a_grandstream_at_once() {
        let (r, t) = refresher();
        let p = phone(&r, t, "Yealink SIP-T46S").await;
        r.refresh(t, "101", false);
        let first = asked(&p, "").await;
        assert_eq!(asked(&p, &first).await, "Event: check-sync;reboot=true");
        r.fetched(t, "101");
        reaches(&r, t, Progress::Updated).await;

        let p = phone(&r, t, "Grandstream GXP2170 1.0.11.79").await;
        r.refresh(t, "101", false);
        assert_eq!(asked(&p, "").await, "Event: check-sync;reboot=true");
    }

    #[tokio::test]
    async fn one_that_is_not_there_is_asked_when_it_comes() {
        let (r, t) = refresher();
        assert_eq!(r.refresh(t, "101", false), Progress::Offline);
        let p = phone(&r, t, "snomD345/10.1").await;
        assert_eq!(asked(&p, "").await, "Event: check-sync;reboot=false");
    }
}
