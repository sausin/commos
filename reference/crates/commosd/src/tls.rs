//! Encrypted connections (TLS 1.2 and 1.3), made and accepted.
//!
//! Whoever is at the other end is always checked against the certificate authorities this computer
//! trusts; there is deliberately no way to turn that off. To trust another (a carrier's or an
//! office's own), add it to the computer's (`update-ca-certificates`) or name it in `SSL_CERT_FILE`.
//!
//! In a build without the `tls` feature nothing can be encrypted, and [`Client::connect`] says so.

use std::io;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

/// A connection, encrypted or not.
pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

pub type Stream = Box<dyn Io>;

/// A certificate and its private key, both PEM.
#[derive(Clone)]
pub struct Pair {
    pub chain: String,
    pub key: String,
}

/// What a certificate should say.
#[cfg_attr(not(feature = "tls"), allow(dead_code))]
pub struct Wanted<'a> {
    pub subject: &'a str,
    /// The names and addresses it is good for.
    pub names: &'a [String],
    pub days: u32,
    /// To be served, rather than shown to a server.
    pub server: bool,
}

pub struct Issued {
    pub pair: Pair,
    pub serial: String,
    /// SHA-256 of the certificate.
    pub fingerprint: String,
    pub not_before: time::OffsetDateTime,
    pub not_after: time::OffsetDateTime,
}

/// The one that everything on this box makes its connections with.
pub fn client() -> Client {
    static CLIENT: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(Client::default).clone()
}

#[cfg(not(feature = "tls"))]
mod imp {
    use super::*;
    use std::sync::Arc;

    const NO: &str = "this commosd was built without TLS";

    pub fn authority() -> anyhow::Result<Pair> {
        anyhow::bail!(NO)
    }

    pub fn issue(_: &Pair, _: &Wanted) -> anyhow::Result<Issued> {
        anyhow::bail!(NO)
    }

    #[derive(Debug)]
    pub struct Served;

    impl Served {
        pub fn new(_: &[u8], _: &[u8]) -> anyhow::Result<Arc<Served>> {
            anyhow::bail!(NO)
        }

        pub fn replace(&self, _: &[u8], _: &[u8]) -> anyhow::Result<()> {
            anyhow::bail!(NO)
        }

        pub fn is_for(&self, _: &str) -> bool {
            false
        }
    }

    #[derive(Clone, Default)]
    pub struct Client;

    impl Client {
        pub async fn connect(&self, _: TcpStream, _: &str) -> io::Result<Stream> {
            Err(io::Error::new(io::ErrorKind::Unsupported, NO))
        }
    }
}

#[cfg(feature = "tls")]
mod imp {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
        KeyUsagePurpose, SerialNumber,
    };
    use sha2::{Digest, Sha256};
    use std::sync::{Arc, OnceLock, RwLock};
    use tokio_rustls::rustls::crypto::{ring, CryptoProvider};
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
    use tokio_rustls::rustls::client::verify_server_name;
    use tokio_rustls::rustls::server::{ClientHello, ParsedCertificate, ResolvesServerCert};
    use tokio_rustls::rustls::sign::CertifiedKey;
    use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
    use tokio_rustls::TlsConnector;

    fn provider() -> Arc<CryptoProvider> {
        static P: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
        P.get_or_init(|| Arc::new(ring::default_provider())).clone()
    }

    /// Makes encrypted connections.
    #[derive(Clone, Default)]
    pub struct Client {
        /// Read when first needed: it takes a while, and most boxes never need it.
        config: Arc<OnceLock<Arc<ClientConfig>>>,
    }

    impl Client {
        fn config(&self) -> io::Result<Arc<ClientConfig>> {
            if let Some(c) = self.config.get() {
                return Ok(c.clone());
            }
            let mut roots = RootCertStore::empty();
            let found = rustls_native_certs::load_native_certs();
            roots.add_parsable_certificates(found.certs);
            if roots.is_empty() {
                return Err(io::Error::other(
                    "this computer has no list of trusted certificate authorities; install ca-certificates",
                ));
            }
            Ok(self.config.get_or_init(|| client_config(roots)).clone())
        }

        /// One that trusts only the certificates in `pem`.
        #[cfg(test)]
        pub fn trusting(pem: &str) -> Client {
            let mut roots = RootCertStore::empty();
            for c in rustls_pemfile::certs(&mut pem.as_bytes()) {
                roots.add(c.unwrap()).unwrap();
            }
            let c = Client::default();
            let _ = c.config.set(client_config(roots));
            c
        }

        /// Encrypt a connection to `host`, making sure that is who it is.
        pub async fn connect(&self, tcp: TcpStream, host: &str) -> io::Result<Stream> {
            let name = ServerName::try_from(host.trim_matches(['[', ']']).to_string())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
            Ok(Box::new(TlsConnector::from(self.config()?).connect(name, tcp).await?))
        }
    }

    fn client_config(roots: RootCertStore) -> Arc<ClientConfig> {
        let c = ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .expect("ring speaks these versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(c)
    }

    /// This box's certificate, which can be replaced while it is being served.
    #[derive(Debug)]
    pub struct Served(RwLock<Arc<CertifiedKey>>);

    impl Served {
        /// From a certificate chain and its private key, both PEM.
        pub fn new(chain: &[u8], key: &[u8]) -> anyhow::Result<Arc<Served>> {
            Ok(Arc::new(Served(RwLock::new(certified(chain, key)?))))
        }

        pub fn replace(&self, chain: &[u8], key: &[u8]) -> anyhow::Result<()> {
            let new = certified(chain, key)?;
            *self.0.write().expect("certificate") = new;
            Ok(())
        }

        /// Whether somebody who connects to `name` finds it in the certificate.
        pub fn is_for(&self, name: &str) -> bool {
            let now = self.0.read().expect("certificate").clone();
            let cert = now.cert.first().and_then(|c| ParsedCertificate::try_from(c).ok());
            let name = ServerName::try_from(name).ok();
            cert.zip(name).is_some_and(|(c, n)| verify_server_name(&c, &n).is_ok())
        }

        pub fn server_config(self: &Arc<Self>) -> Arc<ServerConfig> {
            let c = ServerConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .expect("ring speaks these versions")
                .with_no_client_auth()
                .with_cert_resolver(self.clone());
            Arc::new(c)
        }
    }

    impl ResolvesServerCert for Served {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(self.0.read().expect("certificate").clone())
        }
    }

    /// A certificate authority of our own, to sign with. Its name follows from its key.
    pub fn authority() -> anyhow::Result<Pair> {
        let key = KeyPair::generate()?;
        Ok(Pair { chain: authority_params(&key)?.self_signed(&key)?.pem(), key: key.serialize_pem() })
    }

    fn authority_params(key: &KeyPair) -> anyhow::Result<CertificateParams> {
        let mut p = CertificateParams::default();
        let id = hex(&Sha256::digest(key.public_key_raw())[..4]);
        p.distinguished_name = named(&format!("CommOS authority {id}"));
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        p.not_before = time::macros::datetime!(2026-01-01 0:00 UTC);
        p.not_after = time::macros::datetime!(2056-01-01 0:00 UTC);
        Ok(p)
    }

    fn named(name: &str) -> DistinguishedName {
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, name);
        dn
    }

    pub fn issue(authority: &Pair, w: &Wanted) -> anyhow::Result<Issued> {
        let signer = KeyPair::from_pem(&authority.key)?;
        let signer = Issuer::new(authority_params(&signer)?, signer);
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::new(w.names.to_vec())?;
        p.distinguished_name = named(w.subject);
        p.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        p.extended_key_usages = vec![match w.server {
            true => ExtendedKeyUsagePurpose::ServerAuth,
            false => ExtendedKeyUsagePurpose::ClientAuth,
        }];
        p.use_authority_key_identifier_extension = true;
        let mut serial = [0u8; 16];
        getrandom::getrandom(&mut serial).map_err(|e| anyhow::anyhow!("{e}"))?;
        serial[0] = serial[0] & 0x7f | 0x40; // positive, and always as long
        p.serial_number = Some(SerialNumber::from_slice(&serial));
        let now = time::OffsetDateTime::now_utc().replace_nanosecond(0)?;
        // Whoever checks it may have a clock that is a little behind.
        p.not_before = now - time::Duration::hours(1);
        p.not_after = now + time::Duration::days(w.days.into());
        let cert = p.signed_by(&key, &signer)?;
        Ok(Issued {
            serial: hex(&serial),
            fingerprint: hex(&Sha256::digest(cert.der())),
            not_before: p.not_before,
            not_after: p.not_after,
            pair: Pair { chain: format!("{}{}", cert.pem(), authority.chain), key: key.serialize_pem() },
        })
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn certified(chain: &[u8], key: &[u8]) -> anyhow::Result<Arc<CertifiedKey>> {
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut &*chain).collect::<Result<_, _>>()?;
        if certs.is_empty() {
            anyhow::bail!("no certificate found in it");
        }
        let key: PrivateKeyDer<'static> =
            rustls_pemfile::private_key(&mut &*key)?.ok_or_else(|| anyhow::anyhow!("no private key found in it"))?;
        // Fails if they do not belong together.
        Ok(Arc::new(CertifiedKey::from_der(certs, key, &provider())?))
    }
}

pub use imp::*;

#[cfg(all(test, feature = "tls"))]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn a_certificate_of_ours_is_believed_by_who_trusts_us_and_nobody_else() {
        let ours = authority().unwrap();
        let names = ["pbx.example".to_string(), "127.0.0.1".into()];
        let made = issue(&ours, &Wanted { subject: "pbx", names: &names, days: 30, server: true }).unwrap();
        let served = Served::new(made.pair.chain.as_bytes(), made.pair.key.as_bytes()).unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(served.server_config());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                if let Ok(mut s) = acceptor.accept(tcp).await {
                    let _ = s.write_all(b"hello").await;
                    let _ = s.shutdown().await;
                }
            }
        });
        let call = |trusts: String, name: &'static str| async move {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let mut said = String::new();
            Client::trusting(&trusts).connect(tcp, name).await?.read_to_string(&mut said).await?;
            io::Result::Ok(said)
        };
        for name in ["pbx.example", "127.0.0.1"] {
            assert_eq!(call(ours.chain.clone(), name).await.unwrap(), "hello");
        }
        assert!(call(ours.chain.clone(), "other.example").await.is_err(), "it is not for that name");
        assert!(call(authority().unwrap().chain, "pbx.example").await.is_err(), "signed by somebody else");

        // A new one takes over without the listener noticing.
        let names = ["new.example".to_string()];
        let new = issue(&ours, &Wanted { subject: "new", names: &names, days: 30, server: true }).unwrap();
        assert!(served.replace(new.pair.chain.as_bytes(), made.pair.key.as_bytes()).is_err(), "the wrong key");
        served.replace(new.pair.chain.as_bytes(), new.pair.key.as_bytes()).unwrap();
        assert_eq!(call(ours.chain.clone(), "new.example").await.unwrap(), "hello");
    }
}
