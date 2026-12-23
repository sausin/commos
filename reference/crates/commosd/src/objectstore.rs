//! Object Storage abstraction (Volume 3 §Object Storage; ADR-0008) — the pluggable blob
//! backend that recordings, voicemail, faxes, firmware, transcripts, exports, and diagnostic
//! bundles all sit on. The *metadata* (an [`Object`](commos_core::entities::object::Object))
//! lives in the durable [`Store`](crate::store::Store); the *bytes* live here.
//!
//! The reference ships a **local-filesystem** binding — zero external dependency, right for a
//! single box / Raspberry Pi. An S3 / MinIO / R2 / GCS binding slots in behind the same trait
//! without touching a caller (the same drop-in-binding discipline as the `Store`).
//!
//! Blobs are addressed by a `local://<tenant>/<id>` URI. Reads and deletes are **tenant
//! scoped** and the `<id>` must be a UUID, so a crafted URI can neither escape the object
//! root (no `..` traversal) nor reach another tenant's bytes.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::async_trait;

use commos_core::common::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum ObjectStoreError {
    #[error("object not found")]
    NotFound,
    #[error("invalid object uri: {0}")]
    InvalidUri(String),
    #[error("storage backend error: {0}")]
    Backend(String),
}

/// The blob backend. Async because a real backend (S3) is; the local binding satisfies it
/// with `tokio::fs`.
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Store `bytes` for `(tenant, id)`; returns the addressable URI to persist on the
    /// Object metadata.
    async fn put(&self, tenant: Uuid, id: Uuid, bytes: &[u8]) -> Result<String, ObjectStoreError>;
    /// Store the file at `path` without loading it into memory. A local backend may move the
    /// file, so afterwards `path` may or may not exist. Safe to repeat after a failure.
    async fn put_file(&self, tenant: Uuid, id: Uuid, path: &Path) -> Result<String, ObjectStoreError>;
    /// Open the blob at `uri` for streaming, if this backend keeps it as a local file; `None`
    /// means use [`get`](Self::get).
    async fn open(&self, _tenant: Uuid, _uri: &str) -> Result<Option<tokio::fs::File>, ObjectStoreError> {
        Ok(None)
    }
    /// Fetch the bytes at `uri`, which must belong to `tenant`.
    async fn get(&self, tenant: Uuid, uri: &str) -> Result<Vec<u8>, ObjectStoreError>;
    /// Delete the bytes at `uri`. Returns whether a blob was removed.
    async fn delete(&self, tenant: Uuid, uri: &str) -> Result<bool, ObjectStoreError>;
}

/// Local-filesystem [`ObjectStore`]: one file per blob under `<root>/<tenant>/<id>`.
pub struct LocalObjectStore {
    root: PathBuf,
    scheme: &'static str,
    /// Fail rather than create `root` (an operator's mount that may be absent).
    root_must_exist: bool,
}

/// URI scheme of blobs under the operator's `recordings_dir`.
const RECORDINGS_SCHEME: &str = "recordings://";

impl LocalObjectStore {
    /// Objects are stored under `<data_dir>/objects`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        LocalObjectStore { root: root.into(), scheme: "local://", root_must_exist: false }
    }

    /// The operator's `recordings_dir`, addressed as `recordings://<tenant>/<id>`. The directory
    /// is never created: if it is missing the share is not mounted, and writing there would fill
    /// the local disk instead.
    pub fn recordings(root: impl Into<PathBuf>) -> Self {
        LocalObjectStore { root: root.into(), scheme: RECORDINGS_SCHEME, root_must_exist: true }
    }

    /// Create the tenant's directory and return it.
    async fn tenant_dir(&self, tenant: Uuid) -> std::io::Result<PathBuf> {
        if self.root_must_exist {
            tokio::fs::metadata(&self.root).await?;
        }
        let dir = self.root.join(tenant.to_string());
        tokio::fs::create_dir_all(&dir).await?;
        Ok(dir)
    }

    /// Build the `<scheme><tenant>/<id>` URI for a blob.
    fn uri_for(&self, tenant: Uuid, id: Uuid) -> String {
        format!("{}{tenant}/{id}", self.scheme)
    }

    /// Resolve a `local://<tenant>/<id>` URI to its on-disk path, enforcing tenant scope and
    /// rejecting anything that isn't exactly `tenant`/`uuid` (no traversal, no cross-tenant).
    fn path_for(&self, tenant: Uuid, uri: &str) -> Result<PathBuf, ObjectStoreError> {
        let rest = uri
            .strip_prefix(self.scheme)
            .ok_or_else(|| ObjectStoreError::InvalidUri(uri.to_string()))?;
        let (t, id) = rest
            .split_once('/')
            .ok_or_else(|| ObjectStoreError::InvalidUri(uri.to_string()))?;
        let t = Uuid::parse(t).map_err(|_| ObjectStoreError::InvalidUri(uri.to_string()))?;
        let id = Uuid::parse(id).map_err(|_| ObjectStoreError::InvalidUri(uri.to_string()))?;
        if t != tenant {
            // Belongs to another tenant — treat as absent rather than leak its existence.
            return Err(ObjectStoreError::NotFound);
        }
        Ok(self.root.join(t.to_string()).join(id.to_string()))
    }
}

#[async_trait]
impl ObjectStore for LocalObjectStore {
    async fn put(&self, tenant: Uuid, id: Uuid, bytes: &[u8]) -> Result<String, ObjectStoreError> {
        let dir =
            self.tenant_dir(tenant).await.map_err(|e| ObjectStoreError::Backend(e.to_string()))?;
        let path = dir.join(id.to_string());
        tokio::fs::write(&path, bytes)
            .await
            .map_err(|e| ObjectStoreError::Backend(e.to_string()))?;
        Ok(self.uri_for(tenant, id))
    }

    async fn put_file(&self, tenant: Uuid, id: Uuid, path: &Path) -> Result<String, ObjectStoreError> {
        let store = async {
            let dest = self.tenant_dir(tenant).await?.join(id.to_string());
            if tokio::fs::rename(path, &dest).await.is_ok() {
                return Ok(());
            }
            if !tokio::fs::try_exists(path).await? && tokio::fs::try_exists(&dest).await? {
                return Ok(()); // an earlier attempt already moved it
            }
            // Different filesystem: copy beside the destination, then swap it in whole.
            let tmp = dest.with_extension("tmp");
            tokio::fs::copy(path, &tmp).await?;
            tokio::fs::File::options().write(true).open(&tmp).await?.sync_all().await?;
            tokio::fs::rename(&tmp, &dest).await
        };
        store.await.map_err(|e: std::io::Error| ObjectStoreError::Backend(e.to_string()))?;
        Ok(self.uri_for(tenant, id))
    }

    async fn open(&self, tenant: Uuid, uri: &str) -> Result<Option<tokio::fs::File>, ObjectStoreError> {
        match tokio::fs::File::open(self.path_for(tenant, uri)?).await {
            Ok(f) => Ok(Some(f)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ObjectStoreError::NotFound),
            Err(e) => Err(ObjectStoreError::Backend(e.to_string())),
        }
    }

    async fn get(&self, tenant: Uuid, uri: &str) -> Result<Vec<u8>, ObjectStoreError> {
        let path = self.path_for(tenant, uri)?;
        match tokio::fs::read(&path).await {
            Ok(b) => Ok(b),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(ObjectStoreError::NotFound),
            Err(e) => Err(ObjectStoreError::Backend(e.to_string())),
        }
    }

    async fn delete(&self, tenant: Uuid, uri: &str) -> Result<bool, ObjectStoreError> {
        let path = self.path_for(tenant, uri)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Without the tenant's directory the share is not mounted, and "already gone" would
                // make the caller forget a file that is still there.
                if self.root_must_exist && !tokio::fs::try_exists(path.with_file_name("")).await.unwrap_or(false) {
                    return Err(ObjectStoreError::Backend("recordings directory is not available".into()));
                }
                Ok(false)
            }
            Err(e) => Err(ObjectStoreError::Backend(e.to_string())),
        }
    }
}

/// The default store plus the operator's `recordings_dir`: new blobs go to the default, and
/// existing ones are found by their URI scheme.
pub struct WithRecordingsDir {
    pub default: Arc<dyn ObjectStore>,
    pub recordings: Arc<dyn ObjectStore>,
}

impl WithRecordingsDir {
    fn holding(&self, uri: &str) -> &dyn ObjectStore {
        if uri.starts_with(RECORDINGS_SCHEME) { &*self.recordings } else { &*self.default }
    }
}

#[async_trait]
impl ObjectStore for WithRecordingsDir {
    async fn put(&self, tenant: Uuid, id: Uuid, bytes: &[u8]) -> Result<String, ObjectStoreError> {
        self.default.put(tenant, id, bytes).await
    }
    async fn put_file(&self, tenant: Uuid, id: Uuid, path: &Path) -> Result<String, ObjectStoreError> {
        self.default.put_file(tenant, id, path).await
    }
    async fn open(&self, tenant: Uuid, uri: &str) -> Result<Option<tokio::fs::File>, ObjectStoreError> {
        self.holding(uri).open(tenant, uri).await
    }
    async fn get(&self, tenant: Uuid, uri: &str) -> Result<Vec<u8>, ObjectStoreError> {
        self.holding(uri).get(tenant, uri).await
    }
    async fn delete(&self, tenant: Uuid, uri: &str) -> Result<bool, ObjectStoreError> {
        self.holding(uri).delete(tenant, uri).await
    }
}

/// S3-compatible [`ObjectStore`] (AWS S3, MinIO, Cloudflare R2, Backblaze B2, Wasabi, Ceph).
/// Built on the `object_store` crate and gated behind the `s3` cargo feature so the default
/// binary stays pure-Rust. Blobs are keyed `<tenant>/<id>` within the configured bucket and
/// addressed by an `s3://<bucket>/<tenant>/<id>` URI; reads/deletes are tenant-scoped exactly
/// as the local binding is.
#[cfg(feature = "s3")]
pub struct S3ObjectStore {
    inner: object_store::aws::AmazonS3,
    bucket: String,
}

#[cfg(feature = "s3")]
impl S3ObjectStore {
    /// Build the client. `endpoint` is set for S3-compatible services (e.g. MinIO/R2) and
    /// omitted for AWS itself; `path_style` (true for most S3-compatible servers) selects
    /// path-style addressing. Credentials come from the caller (resolved from the environment,
    /// never from `pbx.yaml`).
    pub fn new(
        bucket: impl Into<String>,
        region: impl Into<String>,
        endpoint: Option<String>,
        access_key: String,
        secret_key: String,
        path_style: bool,
    ) -> Result<Self, ObjectStoreError> {
        use object_store::aws::AmazonS3Builder;
        let bucket = bucket.into();
        let mut b = AmazonS3Builder::new()
            .with_bucket_name(&bucket)
            .with_region(region.into())
            .with_access_key_id(access_key)
            .with_secret_access_key(secret_key)
            // path_style=true ⇒ NOT virtual-hosted (the safe default for S3-compatible servers).
            .with_virtual_hosted_style_request(!path_style);
        if let Some(ep) = endpoint {
            let allow_http = ep.starts_with("http://");
            if allow_http {
                // Plaintext object transport sends tenant recordings/voicemail and the S3
                // credentials over an unencrypted link. Allowed (some on-box MinIO setups use it)
                // but never silently — surface it so a typo'd/tampered endpoint is noticed.
                tracing::warn!(
                    endpoint = %ep,
                    "S3 object storage endpoint is http:// — blobs and credentials will traverse \
                     the network UNENCRYPTED; use https:// unless this is a trusted local link"
                );
            }
            b = b.with_endpoint(ep).with_allow_http(allow_http);
        }
        let inner = b.build().map_err(|e| ObjectStoreError::Backend(e.to_string()))?;
        Ok(S3ObjectStore { inner, bucket })
    }

    fn uri_for(&self, tenant: Uuid, id: Uuid) -> String {
        format!("s3://{}/{}/{}", self.bucket, tenant, id)
    }

    /// Parse `s3://<bucket>/<tenant>/<id>` → the object key `<tenant>/<id>`, enforcing tenant
    /// scope and rejecting anything malformed or cross-tenant.
    fn key_from_uri(&self, tenant: Uuid, uri: &str) -> Result<String, ObjectStoreError> {
        let rest = uri
            .strip_prefix("s3://")
            .ok_or_else(|| ObjectStoreError::InvalidUri(uri.to_string()))?;
        let key = rest
            .split_once('/')
            .map(|(_bucket, k)| k)
            .ok_or_else(|| ObjectStoreError::InvalidUri(uri.to_string()))?;
        let (t, id) = key
            .split_once('/')
            .ok_or_else(|| ObjectStoreError::InvalidUri(uri.to_string()))?;
        let t = Uuid::parse(t).map_err(|_| ObjectStoreError::InvalidUri(uri.to_string()))?;
        let id = Uuid::parse(id).map_err(|_| ObjectStoreError::InvalidUri(uri.to_string()))?;
        if t != tenant {
            return Err(ObjectStoreError::NotFound);
        }
        Ok(format!("{t}/{id}"))
    }
}

#[cfg(feature = "s3")]
#[async_trait]
impl ObjectStore for S3ObjectStore {
    async fn put(&self, tenant: Uuid, id: Uuid, bytes: &[u8]) -> Result<String, ObjectStoreError> {
        use object_store::ObjectStore as _;
        let path = object_store::path::Path::from(format!("{tenant}/{id}"));
        self.inner
            .put(&path, object_store::PutPayload::from(bytes.to_vec()))
            .await
            .map_err(|e| ObjectStoreError::Backend(e.to_string()))?;
        Ok(self.uri_for(tenant, id))
    }

    async fn put_file(&self, tenant: Uuid, id: Uuid, path: &Path) -> Result<String, ObjectStoreError> {
        use object_store::ObjectStore as _;
        use tokio::io::AsyncReadExt;
        /// S3's minimum part size; anything smaller is a plain PUT.
        const PART: u64 = 5 * 1024 * 1024;
        let be = |e: object_store::Error| ObjectStoreError::Backend(e.to_string());
        let io = |e: std::io::Error| ObjectStoreError::Backend(e.to_string());

        let mut file = tokio::fs::File::open(path).await.map_err(io)?;
        if file.metadata().await.map_err(io)?.len() <= PART {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).await.map_err(io)?;
            return self.put(tenant, id, &bytes).await;
        }
        let key = object_store::path::Path::from(format!("{tenant}/{id}"));
        let upload = self.inner.put_multipart(&key).await.map_err(be)?;
        let mut upload = object_store::WriteMultipart::new(upload);
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            // One part in flight at a time keeps memory to a couple of parts.
            let read = match upload.wait_for_capacity(1).await {
                Ok(()) => file.read(&mut buf).await.map_err(io),
                Err(e) => Err(be(e)),
            };
            match read {
                Ok(0) => break,
                Ok(n) => upload.write(&buf[..n]),
                Err(e) => {
                    let _ = upload.abort().await;
                    return Err(e);
                }
            }
        }
        upload.finish().await.map_err(be)?;
        Ok(self.uri_for(tenant, id))
    }

    async fn get(&self, tenant: Uuid, uri: &str) -> Result<Vec<u8>, ObjectStoreError> {
        use object_store::ObjectStore as _;
        let path = object_store::path::Path::from(self.key_from_uri(tenant, uri)?);
        match self.inner.get(&path).await {
            Ok(r) => Ok(r
                .bytes()
                .await
                .map_err(|e| ObjectStoreError::Backend(e.to_string()))?
                .to_vec()),
            Err(object_store::Error::NotFound { .. }) => Err(ObjectStoreError::NotFound),
            Err(e) => Err(ObjectStoreError::Backend(e.to_string())),
        }
    }

    async fn delete(&self, tenant: Uuid, uri: &str) -> Result<bool, ObjectStoreError> {
        use object_store::ObjectStore as _;
        let path = object_store::path::Path::from(self.key_from_uri(tenant, uri)?);
        match self.inner.delete(&path).await {
            Ok(()) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => Err(ObjectStoreError::Backend(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root() -> PathBuf {
        // A unique-enough dir under the system temp; UUIDv7 keeps runs from colliding.
        std::env::temp_dir().join(format!("commos-obj-{}", Uuid::now_v7()))
    }

    #[tokio::test]
    async fn put_get_delete_roundtrip() {
        let store = LocalObjectStore::new(tmp_root());
        let t = Uuid::now_v7();
        let id = Uuid::now_v7();
        let uri = store.put(t, id, b"hello").await.unwrap();
        assert_eq!(uri, format!("local://{t}/{id}"));
        assert_eq!(store.get(t, &uri).await.unwrap(), b"hello");
        assert!(store.delete(t, &uri).await.unwrap());
        assert!(matches!(store.get(t, &uri).await, Err(ObjectStoreError::NotFound)));
        // Deleting a missing blob is a clean `false`, not an error.
        assert!(!store.delete(t, &uri).await.unwrap());
    }

    #[tokio::test]
    async fn recordings_dir_is_routed_by_scheme_and_never_created() {
        let (main, nas, src) = (tmp_root(), tmp_root(), tmp_root());
        let recordings: Arc<dyn ObjectStore> = Arc::new(LocalObjectStore::recordings(&nas));
        let store = WithRecordingsDir {
            default: Arc::new(LocalObjectStore::new(&main)),
            recordings: recordings.clone(),
        };
        let (t, id) = (Uuid::now_v7(), Uuid::now_v7());
        std::fs::write(&src, b"audio").unwrap();

        // Not mounted: refused, the source survives, and the directory is not created.
        assert!(recordings.put_file(t, id, &src).await.is_err());
        assert!(src.exists() && !nas.exists());

        std::fs::create_dir(&nas).unwrap();
        let uri = recordings.put_file(t, id, &src).await.unwrap();
        assert_eq!(uri, format!("recordings://{t}/{id}"));
        assert_eq!(recordings.put_file(t, id, &src).await.unwrap(), uri, "repeatable once moved");
        assert_eq!(store.get(t, &uri).await.unwrap(), b"audio");
        assert!(store.open(t, &uri).await.unwrap().is_some());
        assert!(matches!(store.get(Uuid::now_v7(), &uri).await, Err(ObjectStoreError::NotFound)));

        let other = store.put(t, Uuid::now_v7(), b"x").await.unwrap();
        assert!(other.starts_with("local://"), "everything else stays in the default store");
        assert!(store.delete(t, &uri).await.unwrap());
        for d in [main, nas] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[cfg(feature = "s3")]
    #[test]
    fn s3_uri_is_tenant_scoped() {
        // build() only configures the client (no network), so this is hermetic.
        let s = S3ObjectStore::new(
            "bkt",
            "us-east-1",
            Some("http://127.0.0.1:1".into()),
            "k".into(),
            "s".into(),
            true,
        )
        .unwrap();
        let t = Uuid::now_v7();
        let id = Uuid::now_v7();
        let uri = s.uri_for(t, id);
        assert_eq!(uri, format!("s3://bkt/{t}/{id}"));
        assert_eq!(s.key_from_uri(t, &uri).unwrap(), format!("{t}/{id}"));
        // A different tenant cannot resolve the key.
        assert!(matches!(s.key_from_uri(Uuid::now_v7(), &uri), Err(ObjectStoreError::NotFound)));
        // A non-s3 / malformed URI is rejected.
        assert!(matches!(
            s.key_from_uri(t, "local://x/y"),
            Err(ObjectStoreError::InvalidUri(_))
        ));
    }

    #[tokio::test]
    async fn cross_tenant_and_traversal_are_rejected() {
        let store = LocalObjectStore::new(tmp_root());
        let a = Uuid::now_v7();
        let b = Uuid::now_v7();
        let id = Uuid::now_v7();
        let uri = store.put(a, id, b"secret").await.unwrap();
        // Tenant B cannot read tenant A's blob.
        assert!(matches!(store.get(b, &uri).await, Err(ObjectStoreError::NotFound)));
        // A non-local / malformed URI is rejected.
        assert!(matches!(
            store.get(a, "file:///etc/passwd").await,
            Err(ObjectStoreError::InvalidUri(_))
        ));
        assert!(matches!(
            store.get(a, "local://not-a-uuid/x").await,
            Err(ObjectStoreError::InvalidUri(_))
        ));
    }
}
