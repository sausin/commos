//! Certificates (Volume 9 §9): the one this box shows to phones and browsers, and any others asked for.
//!
//! The box's own comes from the files the operator named, which are read again when they change (as
//! Let's Encrypt's do every couple of months). Without any, it is issued by an authority of our own,
//! made the first time it is needed, and renewed before it runs out. Phones and browsers believe it
//! once they have been given that authority's certificate.
//!
//! Keys live in `{data_dir}/secrets/certificates` and are only ever named, never shown.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use commos_core::common::{EntityBase, Timestamp, Uuid};
use commos_core::entities::document::{Certificate, CertificatePurpose, CertificateState};
use commos_core::events::platform::{CertificateIssued, CertificateRenewed, CertificateRevoked};

use super::routing::Routing;
use crate::config::SecretRef;
use crate::files::write_private;
use crate::store::{all_documents, Doc, Store, StoreError, Tx};
use crate::tls::{self, Pair, Served, Wanted};

/// How long one is good for. Browsers refuse any longer than a little over a year.
pub const DAYS: u32 = 397;
/// Our own is renewed this long before it runs out.
const RENEW_BEFORE: time::Duration = time::Duration::days(30);

#[derive(Debug, thiserror::Error)]
pub enum CertificateError {
    #[error("{0}")]
    Wrong(String),
    #[error("no such certificate")]
    Unknown,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// The operator's own certificate and key.
pub struct Files {
    pub chain: String,
    pub key: SecretRef,
}

/// What to issue.
pub struct Request {
    pub subject: String,
    pub names: Vec<String>,
    pub purpose: CertificatePurpose,
    pub days: u32,
}

struct Inner {
    dir: PathBuf,
    /// Whose box it is.
    tenant: Uuid,
    /// Names this box always goes by.
    names: Vec<String>,
    files: Option<Files>,
    store: Arc<dyn Store>,
    routing: Routing,
    served: Mutex<Option<Arc<Served>>>,
    /// What is being served: when the operator's file was changed, or which of ours it is.
    showing: Mutex<Option<Showing>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Showing {
    File(Option<SystemTime>),
    Ours(Uuid, u64),
}

#[derive(Clone)]
pub struct Certificates(Arc<Inner>);

impl Certificates {
    pub fn new(
        data_dir: &str,
        tenant: Uuid,
        mut names: Vec<String>,
        files: Option<Files>,
        store: Arc<dyn Store>,
        routing: Routing,
    ) -> Certificates {
        names.extend(["localhost".into(), "127.0.0.1".into()]);
        names.sort();
        names.dedup();
        let dir = PathBuf::from(data_dir.trim_end_matches('/')).join("secrets/certificates");
        let (served, showing) = Default::default();
        Certificates(Arc::new(Inner { dir, tenant, names, files, store, routing, served, showing }))
    }

    /// The certificate to show, which stays right by itself as long as [`tend`](Self::tend) is called.
    #[cfg_attr(not(feature = "tls"), allow(dead_code))]
    pub async fn served(&self) -> anyhow::Result<Arc<Served>> {
        if let Some(s) = self.0.served.lock().expect("certificate").clone() {
            return Ok(s);
        }
        self.tend().await?;
        let served = self.0.served.lock().expect("certificate").clone();
        served.ok_or_else(|| anyhow::anyhow!("there is no certificate"))
    }

    /// Whether the operator's own certificate is shown, rather than one of ours.
    pub fn is_operators(&self) -> bool {
        self.0.files.is_some()
    }

    /// Whether the operator's certificate is for `name`, so that phones who know its issuer accept it.
    pub fn is_operators_for(&self, name: &str) -> bool {
        self.is_operators() && self.0.served.lock().expect("certificate").as_ref().is_some_and(|s| s.is_for(name))
    }

    /// Whether any is shown at all.
    pub fn is_serving(&self) -> bool {
        self.0.served.lock().expect("certificate").is_some()
    }

    fn show(&self, pair: &Pair, what: Showing) -> anyhow::Result<()> {
        let mut served = self.0.served.lock().expect("certificate");
        match &*served {
            Some(s) => s.replace(pair.chain.as_bytes(), pair.key.as_bytes())?,
            None => *served = Some(Served::new(pair.chain.as_bytes(), pair.key.as_bytes())?),
        }
        *self.0.showing.lock().expect("certificate") = Some(what);
        Ok(())
    }

    /// Show the right certificate: the operator's as it is now, or one of ours that will still be good
    /// next month and is for every name we go by.
    pub async fn tend(&self) -> anyhow::Result<()> {
        let showing = *self.0.showing.lock().expect("certificate");
        if let Some(f) = &self.0.files {
            let changed = Showing::File(std::fs::metadata(&f.chain).and_then(|m| m.modified()).ok());
            if showing != Some(changed) {
                let chain = std::fs::read_to_string(&f.chain).map_err(|e| anyhow::anyhow!("{}: {e}", f.chain))?;
                self.show(&Pair { chain, key: f.key.resolve()? }, changed)?;
                tracing::info!(file = %f.chain, "showing the operator's certificate");
            }
            return Ok(());
        }
        let mut names = self.0.names.clone();
        names.extend(self.0.store.organisations().await?.iter().filter_map(crate::sip::server::domain_of));
        let soon = Timestamp::from_offset(time::OffsetDateTime::now_utc() + RENEW_BEFORE);
        let all: Vec<Certificate> = all_documents(&*self.0.store, self.0.tenant).await?;
        let ours = all
            .into_iter()
            .filter(|c| c.purpose == CertificatePurpose::Server && c.state == CertificateState::Active)
            .filter(|c| names.iter().all(|n| c.names.contains(n)))
            .filter(|c| self.key_path(c.base.id).exists())
            .max_by_key(|c| c.not_after);
        let ours = match ours {
            Some(c) if c.not_after > soon => c,
            Some(c) => self.renew(self.0.tenant, c.base.id).await?,
            None => {
                let subject = self.0.names.iter().find(|n| n.parse::<std::net::IpAddr>().is_err() && *n != "localhost");
                let subject = subject.unwrap_or(&names[0]).clone();
                self.issue(self.0.tenant, Request { subject, names, purpose: CertificatePurpose::Server, days: DAYS }).await?
            }
        };
        let now = Showing::Ours(ours.base.id, ours.base.version);
        if showing != Some(now) {
            let key = std::fs::read_to_string(self.key_path(ours.base.id))?;
            self.show(&Pair { chain: ours.chain, key }, now)?;
        }
        Ok(())
    }

    fn key_path(&self, id: Uuid) -> PathBuf {
        self.0.dir.join(format!("{id}.key"))
    }

    /// The authority that signs ours, made if there is none.
    fn authority(&self) -> anyhow::Result<Pair> {
        let (chain, key) = (self.0.dir.join("authority.crt"), self.0.dir.join("authority.key"));
        if let (Ok(chain), Ok(key)) = (std::fs::read_to_string(&chain), std::fs::read_to_string(&key)) {
            return Ok(Pair { chain, key });
        }
        let new = tls::authority()?;
        write_private(&key, new.key.as_bytes())?;
        write_private(&chain, new.chain.as_bytes())?;
        Ok(new)
    }

    /// The certificate to give to phones and browsers so that they believe ours.
    pub fn authority_certificate(&self) -> Option<String> {
        std::fs::read_to_string(self.0.dir.join("authority.crt")).ok()
    }

    fn sign(&self, c: &mut Certificate, days: u32) -> Result<(), CertificateError> {
        let wrong = |e: anyhow::Error| CertificateError::Wrong(e.to_string());
        let wanted =
            Wanted { subject: &c.subject, names: &c.names, days, server: c.purpose == CertificatePurpose::Server };
        let made = self.authority().and_then(|a| tls::issue(&a, &wanted)).map_err(wrong)?;
        let path = self.key_path(c.base.id);
        write_private(&path, made.pair.key.as_bytes()).map_err(|e| wrong(e.into()))?;
        let path = std::path::absolute(&path).unwrap_or(path);
        c.key_ref = format!("file://{}", path.display());
        c.chain = made.pair.chain;
        c.serial = made.serial;
        c.fingerprint = made.fingerprint;
        c.not_before = Timestamp::from_offset(made.not_before);
        c.not_after = Timestamp::from_offset(made.not_after);
        Ok(())
    }

    async fn save(&self, c: &Certificate) -> Result<(), StoreError> {
        self.0.routing.commit(Tx { documents: vec![Doc::of(c)?], ..Default::default() }).await
    }

    pub async fn issue(&self, tenant: Uuid, r: Request) -> Result<Certificate, CertificateError> {
        let subject = r.subject.trim().to_string();
        if subject.is_empty() || subject.len() > 64 {
            return Err(CertificateError::Wrong("subject must be 1 to 64 characters long".into()));
        }
        if !(1..=825).contains(&r.days) {
            return Err(CertificateError::Wrong("days must be 1 to 825".into()));
        }
        let mut names: Vec<String> = r.names.iter().map(|n| n.trim().to_ascii_lowercase()).filter(|n| !n.is_empty()).collect();
        if names.is_empty() {
            names.push(subject.clone());
        }
        let odd = |n: &&String| n.len() > 253 || !n.chars().all(|c| c.is_ascii_alphanumeric() || "-.:*_".contains(c));
        if let Some(n) = names.iter().find(odd) {
            return Err(CertificateError::Wrong(format!("{n} is not a host name or address")));
        }
        names.sort();
        names.dedup();
        let now = Timestamp::now();
        let mut c = Certificate {
            base: EntityBase::new(tenant),
            subject,
            names,
            purpose: r.purpose,
            state: CertificateState::Active,
            serial: String::new(),
            fingerprint: String::new(),
            not_before: now,
            not_after: now,
            key_ref: String::new(),
            chain: String::new(),
        };
        self.sign(&mut c, r.days)?;
        self.save(&c).await?;
        let event = CertificateIssued { certificate_id: c.base.id, subject: c.subject.clone() };
        self.0.routing.note(tenant, event).await?;
        tracing::info!(subject = %c.subject, until = %c.not_after, "issued a certificate");
        Ok(c)
    }

    async fn load(&self, tenant: Uuid, id: Uuid) -> Result<Certificate, CertificateError> {
        use commos_core::entities::document::Document;
        let found = self.0.store.get_document(Certificate::TABLE, tenant, id).await?.ok_or(CertificateError::Unknown)?;
        serde_json::from_value(found).map_err(|e| StoreError::Backend(e.to_string()).into())
    }

    /// A new key and a new lease of life for a certificate.
    pub async fn renew(&self, tenant: Uuid, id: Uuid) -> Result<Certificate, CertificateError> {
        let mut c = self.load(tenant, id).await?;
        if c.state == CertificateState::Revoked {
            return Err(CertificateError::Wrong("it has been revoked; issue a new one".into()));
        }
        let days = (c.not_after.into_offset() - c.not_before.into_offset()).whole_days().clamp(1, 825) as u32;
        self.sign(&mut c, days)?;
        c.base.touch();
        self.save(&c).await?;
        self.0.routing.note(tenant, CertificateRenewed { certificate_id: id }).await?;
        tracing::info!(subject = %c.subject, until = %c.not_after, "renewed a certificate");
        Ok(c)
    }

    /// Stop using a certificate, for good. Its key is destroyed. If it was this box's, another takes
    /// its place at once.
    pub async fn revoke(&self, tenant: Uuid, id: Uuid, reason: String) -> Result<Certificate, CertificateError> {
        let mut c = self.load(tenant, id).await?;
        if c.state == CertificateState::Active {
            c.state = CertificateState::Revoked;
            c.base.touch();
            self.save(&c).await?;
            let _ = std::fs::remove_file(self.key_path(id));
            self.0.routing.note(tenant, CertificateRevoked { certificate_id: id, reason }).await?;
            if self.is_serving() {
                self.tend().await.map_err(|e| CertificateError::Wrong(e.to_string()))?;
            }
        }
        Ok(c)
    }
}
