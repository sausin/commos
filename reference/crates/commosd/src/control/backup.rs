//! Backups (Volume 14 §9): everything needed to bring this phone system back, on this box or another,
//! in one `.tar.gz` that any computer can open, or encrypted if there is a password.
//!
//! In it are the database, copied while calls go on; voicemail, announcements and, if asked for, call
//! recordings; and the keys and small files under `data_dir`. Files stored by an S3 service or in
//! `recordings_dir` stay where they are and are not in it.
//!
//! One is made every night. **Restoring** first checks a backup and unpacks it beside the live data;
//! [`finish_restore`] puts it in place when the program starts again, which is the only time nothing
//! is using the database. What it replaces is kept in `{data_dir}/before-restore`.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use aes::cipher::{KeyIvInit, StreamCipher};
use commos_core::common::{Timestamp, Uuid};
use commos_core::entities::object::ObjectKind;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::files::create_private;
use crate::store::Store;

/// What is backed up besides the database and stored files. All under `data_dir`.
const SMALL: [&str; 6] = ["secrets", "moh", "provision", "display_name.txt", "node_id", "settings.yaml"];
/// Leave this much of the disk free.
const SPARE: u64 = 200 * 1024 * 1024;
const FORMAT: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("{0}")]
    Refused(String),
    #[error("no such backup")]
    Unknown,
    #[error(transparent)]
    Io(#[from] io::Error),
}

fn no(why: impl Into<String>) -> BackupError {
    BackupError::Refused(why.into())
}

/// A backup, as it is listed.
#[derive(Clone, Debug, Serialize)]
pub struct Backup {
    /// Its file name, which is also its id.
    pub name: String,
    pub size: u64,
    pub made_at: Timestamp,
    /// Made by itself, at night.
    pub automatic: bool,
    pub encrypted: bool,
}

/// Written first into every backup.
#[derive(Debug, Serialize, Deserialize)]
struct About {
    format: u32,
    made_at: Timestamp,
    made_by: String,
    recordings: bool,
}

pub struct Settings {
    pub data_dir: PathBuf,
    /// Where backups are kept.
    pub dir: PathBuf,
    /// The configuration in use, included to look things up in.
    pub config: Option<PathBuf>,
    pub password: Option<String>,
    /// How many of the nightly ones to keep.
    pub keep: usize,
    /// Put call recordings into the nightly ones too.
    pub recordings: bool,
}

struct Inner {
    cfg: Settings,
    store: Arc<dyn Store>,
    /// Tenant of the box's owner.
    owner: Uuid,
    /// One at a time.
    busy: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct Backups(Arc<Inner>);

impl Backups {
    pub fn new(cfg: Settings, store: Arc<dyn Store>, owner: Uuid) -> Backups {
        Backups(Arc::new(Inner { cfg, store, owner, busy: Default::default() }))
    }

    pub fn dir(&self) -> &Path {
        &self.0.cfg.dir
    }

    pub fn has_password(&self) -> bool {
        self.0.cfg.password.is_some()
    }

    /// How many nightly ones are kept.
    pub fn keep(&self) -> usize {
        self.0.cfg.keep
    }

    pub fn list(&self) -> Vec<Backup> {
        let Ok(files) = std::fs::read_dir(&self.0.cfg.dir) else { return Vec::new() };
        let mut all: Vec<Backup> = files
            .flatten()
            .filter_map(|f| {
                let name = f.file_name().into_string().ok().filter(|n| is_backup(n))?;
                let m = f.metadata().ok()?;
                Some(Backup {
                    size: m.len(),
                    made_at: Timestamp::from_offset(m.modified().ok()?.into()),
                    automatic: name.contains("-nightly"),
                    encrypted: name.ends_with(".enc"),
                    name,
                })
            })
            .collect();
        all.sort_by(|a, b| b.made_at.cmp(&a.made_at).then(b.name.cmp(&a.name)));
        all
    }

    /// The file of a backup.
    pub fn path(&self, name: &str) -> Result<PathBuf, BackupError> {
        let path = self.0.cfg.dir.join(name);
        (is_backup(name) && path.is_file()).then_some(path).ok_or(BackupError::Unknown)
    }

    pub fn delete(&self, name: &str) -> Result<(), BackupError> {
        Ok(std::fs::remove_file(self.path(name)?)?)
    }

    /// Where to put one that is being uploaded, and what to call it.
    pub fn incoming(&self, encrypted: bool) -> (PathBuf, String) {
        let name = name_now("uploaded", encrypted);
        (self.0.cfg.dir.join(format!(".{name}.part")), name)
    }

    pub async fn create(&self, automatic: bool, recordings: bool) -> Result<Backup, BackupError> {
        let _one = self.0.busy.try_lock().map_err(|_| no("a backup is being made already"))?;
        let cfg = &self.0.cfg;
        std::fs::create_dir_all(&cfg.dir)?;
        let without = if recordings { Default::default() } else { self.recordings().await? };
        let db = cfg.dir.join(format!(".{}.db", Uuid::now_v7()));
        let _tidy = Gone(db.clone());
        // Nobody else may read it while it is there.
        drop(create_private(&db)?);
        let copied = self.0.store.copy_to(&db).await.map_err(|e| no(format!("cannot copy the database: {e}")))?;
        if !copied {
            return Err(no("your data is not in the built-in database, so back it up with that database's own tools (for PostgreSQL, pg_dump)"));
        }
        let name = name_now(if automatic { "nightly" } else { "manual" }, cfg.password.is_some());
        let (inner, file) = (self.0.clone(), name.clone());
        tokio::task::spawn_blocking(move || write(&inner.cfg, &db, &file, recordings, &without))
            .await
            .map_err(|e| no(e.to_string()))??;
        tracing::info!(%name, "backup made");
        self.list().into_iter().find(|b| b.name == name).ok_or(BackupError::Unknown)
    }

    /// The ids of stored files that are call recordings.
    async fn recordings(&self) -> Result<std::collections::HashSet<Uuid>, BackupError> {
        let failed = |e: crate::store::StoreError| no(e.to_string());
        let mut tenants = vec![self.0.owner];
        tenants.extend(self.0.store.organisations().await.map_err(failed)?.iter().map(|o| o.base.id));
        tenants.dedup();
        let mut out = std::collections::HashSet::new();
        for t in tenants {
            let mut cursor = None;
            loop {
                let page = self.0.store.list_objects(t, 500, cursor).await.map_err(failed)?;
                out.extend(page.items.iter().filter(|o| o.kind == ObjectKind::Recording).map(|o| o.base.id));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Make tonight's if it is due, and delete the oldest beyond those to keep.
    pub async fn tend(&self, now: &jiff::Zoned) {
        const NIGHT: std::ops::Range<i8> = 2..6;
        let keep = self.0.cfg.keep;
        if keep == 0 || !NIGHT.contains(&now.hour()) {
            return;
        }
        let nightly = || self.list().into_iter().filter(|b| b.automatic);
        let half_a_day_ago = Timestamp::from_offset(time::OffsetDateTime::now_utc() - time::Duration::hours(12));
        if nightly().next().is_some_and(|b| b.made_at > half_a_day_ago) {
            return;
        }
        match self.create(true, self.0.cfg.recordings).await {
            Ok(_) => {
                for old in nightly().skip(keep) {
                    if let Err(e) = self.delete(&old.name) {
                        tracing::warn!(error = %e, name = %old.name, "cannot delete an old backup");
                    }
                }
            }
            Err(e) => tracing::error!(error = %e, "TONIGHT'S BACKUP FAILED"),
        }
    }

    /// Check a backup and unpack it, ready to be put in place at the next start.
    pub async fn prepare(&self, name: &str, password: Option<String>) -> Result<(), BackupError> {
        let _one = self.0.busy.try_lock().map_err(|_| no("a backup is being made or restored already"))?;
        let path = self.path(name)?;
        let password = password.filter(|p| !p.is_empty()).or_else(|| self.0.cfg.password.clone());
        prepare(self.0.cfg.data_dir.clone(), path, password).await
    }
}

/// Check the backup at `path` and unpack it in `data_dir`, ready to be put in place at the next start.
pub async fn prepare(data_dir: PathBuf, path: PathBuf, password: Option<String>) -> Result<(), BackupError> {
    let (dir, name) = (data_dir.clone(), path.display().to_string());
    tokio::task::spawn_blocking(move || unpack_beside(&dir, &path, password.as_deref()))
        .await
        .map_err(|e| no(e.to_string()))??;
    let part = data_dir.join("restore.part");
    // Opening it brings an older one up to date, and proves that it is whole.
    let checked = match crate::store::SqliteStore::connect(&part.join("commos.db").to_string_lossy()).await {
        Ok(s) => s.check().await,
        Err(e) => Err(e),
    };
    checked.map_err(|e| no(format!("the database in it is damaged: {e}")))?;
    std::fs::rename(part, data_dir.join("restore"))?;
    tracing::warn!(%name, "backup checked and unpacked; it takes effect at the next start");
    Ok(())
}

/// Deletes a file when dropped.
struct Gone(PathBuf);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn is_backup(name: &str) -> bool {
    let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    plain && name.starts_with("commos-") && (name.ends_with(".tar.gz") || name.ends_with(".tar.gz.enc"))
}

fn name_now(why: &str, encrypted: bool) -> String {
    let at = Timestamp::now().to_string();
    let at = at.split('.').next().unwrap_or(&at).replace(':', "");
    format!("commos-{at}Z-{why}.tar.gz{}", if encrypted { ".enc" } else { "" })
}

/// Every file under `dir`, relative to it.
fn files_under(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut todo = vec![PathBuf::new()];
    while let Some(d) = todo.pop() {
        for f in std::fs::read_dir(dir.join(&d))? {
            let f = f?;
            let (rel, kind) = (d.join(f.file_name()), f.file_type()?);
            if kind.is_dir() {
                todo.push(rel);
            } else if kind.is_file() {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

fn write(
    cfg: &Settings,
    db: &Path,
    name: &str,
    recordings: bool,
    without: &std::collections::HashSet<Uuid>,
) -> Result<(), BackupError> {
    let mut all: Vec<(PathBuf, PathBuf)> = vec![(db.to_path_buf(), "commos.db".into())];
    for small in SMALL {
        let path = cfg.data_dir.join(small);
        if path.is_file() {
            all.push((path, small.into()));
        } else if path.is_dir() {
            all.extend(files_under(&path)?.into_iter().map(|f| (path.join(&f), Path::new(small).join(f))));
        }
    }
    all.extend(cfg.config.iter().filter(|c| c.is_file()).map(|c| (c.clone(), "pbx.yaml".into())));
    let objects = cfg.data_dir.join("objects");
    if objects.is_dir() {
        // A call still being recorded is in a directory that begins with a dot.
        let wanted = |f: &PathBuf| {
            let id = f.file_name().and_then(|n| n.to_str()).and_then(|n| Uuid::parse(n).ok());
            !f.starts_with(".partial") && id.is_some_and(|id| !without.contains(&id))
        };
        all.extend(files_under(&objects)?.into_iter().filter(wanted).map(|f| (objects.join(&f), Path::new("objects").join(f))));
    }

    let size: u64 = all.iter().filter_map(|(f, _)| f.metadata().ok()).map(|m| m.len()).sum();
    if let Ok(disk) = rustix::fs::statvfs(&cfg.dir) {
        let free = disk.f_bavail.saturating_mul(disk.f_frsize);
        if disk.f_blocks > 0 && free < size.saturating_add(SPARE) {
            return Err(no(format!("not enough room: it could take {} MB and {} MB are free", size >> 20, free >> 20)));
        }
    }

    let part = cfg.dir.join(format!(".{name}.part"));
    let tidy = Gone(part.clone());
    let file = BufWriter::with_capacity(1 << 16, create_private(&part)?);
    let out = Sealed::new(file, cfg.password.as_deref())?;
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(out, flate2::Compression::fast()));
    let about = About { format: FORMAT, made_at: Timestamp::now(), made_by: env!("COMMOS_VERSION").into(), recordings };
    let about = serde_json::to_vec_pretty(&about).map_err(io::Error::other)?;
    let mut head = tar::Header::new_gnu();
    head.set_size(about.len() as u64);
    head.set_mode(0o600);
    tar.append_data(&mut head, "about.json", &about[..])?;
    for (from, to) in all {
        let mut f = match File::open(&from) {
            Ok(f) => f,
            // Deleted since we looked.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(no(format!("{}: {e}", from.display()))),
        };
        tar.append_file(to, &mut f)?;
    }
    let file = tar.into_inner()?.finish()?.finish()?;
    file.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    std::fs::rename(&part, cfg.dir.join(name))?;
    drop(tidy);
    Ok(())
}

fn unpack_beside(data_dir: &Path, path: &Path, password: Option<&str>) -> Result<(), BackupError> {
    let (part, ready) = (data_dir.join("restore.part"), data_dir.join("restore"));
    for old in [&part, &ready] {
        if old.exists() {
            std::fs::remove_dir_all(old)?;
        }
    }
    std::fs::create_dir_all(&part)?;
    let unpacked = unpack(path, password, &part);
    if unpacked.is_err() {
        let _ = std::fs::remove_dir_all(&part);
    }
    unpacked
}

fn unpack(path: &Path, password: Option<&str>, to: &Path) -> Result<(), BackupError> {
    let file = Unsealed::open(File::open(path)?, password)?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(BufReader::with_capacity(1 << 16, file)));
    let damaged = |e: io::Error| no(format!("this is not a CommOS backup, or it is damaged: {e}"));
    let mut about = None;
    for entry in tar.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        let rel = entry.path().map_err(damaged)?.into_owned();
        let first = rel.components().next().and_then(|c| c.as_os_str().to_str()).unwrap_or_default().to_string();
        let known = ["about.json", "commos.db", "pbx.yaml", "objects"].contains(&&*first) || SMALL.contains(&&*first);
        let inside = rel.components().all(|c| matches!(c, Component::Normal(_)));
        if !known || !inside || !entry.header().entry_type().is_file() {
            return Err(no(format!("there is something in it that does not belong: {}", rel.display())));
        }
        if first == "about.json" {
            let a: About = serde_json::from_reader(&mut entry).map_err(|e| damaged(e.into()))?;
            if a.format > FORMAT {
                return Err(no("it was made by a newer version of CommOS; update this one first"));
            }
            about = Some(a);
            continue;
        }
        if about.is_none() {
            return Err(no("this is not a CommOS backup"));
        }
        io::copy(&mut entry, &mut create_private(&to.join(&rel))?).map_err(damaged)?;
    }
    if !to.join("commos.db").is_file() {
        return Err(no("this is not a CommOS backup, or part of it is missing"));
    }
    Ok(())
}

/// Before anything is opened: put a backup that was unpacked in its place, if there is one. Can be
/// interrupted and done again. `database` is the file the live database is in.
pub fn finish_restore(data_dir: &Path, database: &Path) -> io::Result<bool> {
    let new = data_dir.join("restore");
    if !new.is_dir() {
        return Ok(false);
    }
    let old = data_dir.join("before-restore");
    let started = new.join("started");
    if !started.exists() {
        // The first time through: make room for what is about to be replaced.
        if old.exists() {
            std::fs::remove_dir_all(&old)?;
        }
        std::fs::create_dir_all(&old)?;
        File::create(&started)?;
    }
    if new.join("commos.db").is_file() {
        for tail in ["-wal", "-shm", ""] {
            let from = PathBuf::from(format!("{}{tail}", database.display()));
            if from.exists() {
                std::fs::rename(&from, old.join(format!("commos.db{tail}")))?;
            }
        }
        for tail in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(new.join(format!("commos.db{tail}")));
        }
        std::fs::rename(new.join("commos.db"), database)?;
    }
    for small in SMALL {
        let (from, to) = (new.join(small), data_dir.join(small));
        if from.exists() {
            if to.exists() {
                std::fs::rename(&to, old.join(small))?;
            }
            std::fs::rename(&from, &to)?;
        }
    }
    super::settings::keep_own(data_dir, &old)?;
    // This box has a configuration of its own, with its own addresses in it.
    if new.join("pbx.yaml").is_file() {
        std::fs::rename(new.join("pbx.yaml"), data_dir.join("pbx.from-backup.yaml"))?;
    }
    // Stored files are added to those already here, which are named by unique ids.
    if new.join("objects").is_dir() {
        for f in files_under(&new.join("objects"))? {
            let to = data_dir.join("objects").join(&f);
            std::fs::create_dir_all(to.parent().unwrap_or(data_dir))?;
            std::fs::rename(new.join("objects").join(&f), to)?;
        }
    }
    std::fs::remove_dir_all(&new)?;
    Ok(true)
}

// --- encryption ----------------------------------------------------------------------------------
//
// MAGIC, 16 bytes of salt, then the archive under AES-256-CTR, then an HMAC-SHA256 of all of it. Both
// keys come from the password by PBKDF2.

const MAGIC: &[u8; 8] = b"COMMOSB1";
const HEAD: usize = 24;
const TAG: usize = 32;
const ROUNDS: u32 = 300_000;

type Ctr = ctr::Ctr128BE<aes::Aes256>;
type Tag = Hmac<Sha256>;

fn mac(key: &[u8]) -> Tag {
    Tag::new_from_slice(key).expect("any length will do")
}

/// The keys to encrypt and to sign with (RFC 8018 §5.2).
fn keys(password: &str, salt: &[u8]) -> (Ctr, Tag) {
    let one = |n: u32| {
        let keyed = mac(password.as_bytes());
        let round = |data: &[&[u8]]| -> [u8; 32] {
            let mut m = keyed.clone();
            data.iter().for_each(|d| m.update(d));
            m.finalize().into_bytes().into()
        };
        let mut u = round(&[salt, &n.to_be_bytes()]);
        let mut out = u;
        for _ in 1..ROUNDS {
            u = round(&[&u]);
            out.iter_mut().zip(u).for_each(|(o, u)| *o ^= u);
        }
        out
    };
    // The key is used once, so the counter can start at nought.
    (Ctr::new(&one(1).into(), &[0; 16].into()), mac(&one(2)))
}

/// Encrypts what is written to it, if there is a password.
struct Sealed<W: Write> {
    out: W,
    keys: Option<(Ctr, Tag)>,
    buf: Vec<u8>,
}

impl<W: Write> Sealed<W> {
    fn new(mut out: W, password: Option<&str>) -> io::Result<Self> {
        let keys = match password {
            None => None,
            Some(p) => {
                let mut head = [0; HEAD];
                head[..8].copy_from_slice(MAGIC);
                getrandom::getrandom(&mut head[8..]).map_err(io::Error::other)?;
                let (cipher, mut tag) = keys(p, &head[8..]);
                tag.update(&head);
                out.write_all(&head)?;
                Some((cipher, tag))
            }
        };
        Ok(Sealed { out, keys, buf: Vec::new() })
    }

    fn finish(mut self) -> io::Result<W> {
        if let Some((_, tag)) = self.keys.take() {
            self.out.write_all(&tag.finalize().into_bytes())?;
        }
        Ok(self.out)
    }
}

impl<W: Write> Write for Sealed<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let Some((cipher, tag)) = &mut self.keys else { return self.out.write(data) };
        self.buf.clear();
        self.buf.extend_from_slice(data);
        cipher.apply_keystream(&mut self.buf);
        tag.update(&self.buf);
        self.out.write_all(&self.buf)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// Reads a backup, encrypted or not.
struct Unsealed {
    file: File,
    cipher: Option<Ctr>,
    left: u64,
}

impl Unsealed {
    fn open(mut file: File, password: Option<&str>) -> Result<Unsealed, BackupError> {
        let size = file.metadata()?.len();
        let mut head = [0; HEAD];
        let encrypted = size >= (HEAD + TAG) as u64 && file.read_exact(&mut head).is_ok() && &head[..8] == MAGIC;
        if !encrypted {
            file.rewind()?;
            return Ok(Unsealed { file, cipher: None, left: size });
        }
        let password = password.ok_or_else(|| no("this backup is encrypted; give its password"))?;
        let (cipher, mut tag) = keys(password, &head[8..]);
        tag.update(&head);
        let left = size - (HEAD + TAG) as u64;
        // All of it is checked before any of it is believed.
        let mut buf = vec![0; 1 << 16];
        let mut body = (&mut file).take(left);
        loop {
            match body.read(&mut buf)? {
                0 => break,
                n => tag.update(&buf[..n]),
            }
        }
        let mut theirs = [0; TAG];
        file.read_exact(&mut theirs)?;
        tag.verify_slice(&theirs).map_err(|_| no("wrong password, or the backup is damaged"))?;
        file.seek(io::SeekFrom::Start(HEAD as u64))?;
        Ok(Unsealed { file, cipher: Some(cipher), left })
    }
}

impl Read for Unsealed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.file.read(&mut buf[..want])?;
        self.left -= n as u64;
        if let Some(c) = &mut self.cipher {
            c.apply_keystream(&mut buf[..n]);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{SqliteStore, Tx};
    use commos_core::entities::extension::Extension;

    fn dir() -> PathBuf {
        let d = std::env::temp_dir().join(format!("commos-backup-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn open(data: &Path, password: Option<&str>) -> (Backups, Arc<dyn Store>, Uuid) {
        let store: Arc<dyn Store> = Arc::new(SqliteStore::connect(data.join("commos.db").to_str().unwrap()).await.unwrap());
        let cfg = Settings {
            data_dir: data.into(),
            dir: data.join("backups"),
            config: None,
            password: password.map(Into::into),
            keep: 2,
            recordings: false,
        };
        let owner = Uuid::parse("01920000-0000-7000-8000-000000000001").unwrap();
        (Backups::new(cfg, store.clone(), owner), store, owner)
    }

    async fn numbers(store: &dyn Store, t: Uuid) -> Vec<String> {
        store.list_extensions(t, 10, None).await.unwrap().items.into_iter().map(|e| e.number).collect()
    }

    fn extension(t: Uuid, n: &str) -> Tx {
        Tx { extensions: vec![Extension::new(t, n, Uuid::now_v7())], ..Default::default() }
    }

    #[tokio::test]
    async fn there_and_back_again() {
        for password in [None, Some("correct horse")] {
            let data = dir();
            let (b, store, t) = open(&data, password).await;
            store.commit(extension(t, "200")).await.unwrap();
            let voicemail = Uuid::now_v7().to_string();
            let kept = data.join("objects").join(t.to_string());
            std::fs::create_dir_all(&kept).unwrap();
            std::fs::create_dir_all(data.join("secrets")).unwrap();
            std::fs::write(kept.join(&voicemail), b"hello").unwrap();
            std::fs::write(data.join("secrets/pin.key"), b"then").unwrap();

            let made = b.create(false, false).await.unwrap();
            assert_eq!((made.encrypted, made.automatic), (password.is_some(), false));
            let bytes = std::fs::read(b.path(&made.name).unwrap()).unwrap();
            assert_eq!(bytes.starts_with(&[0x1f, 0x8b]), password.is_none());

            // Things move on.
            store.commit(extension(t, "201")).await.unwrap();
            std::fs::write(data.join("secrets/pin.key"), b"now").unwrap();
            std::fs::remove_file(kept.join(&voicemail)).unwrap();
            std::fs::write(kept.join("later"), b"later").unwrap();

            if password.is_some() {
                let e = b.prepare(&made.name, Some("wrong".into())).await.unwrap_err();
                assert!(e.to_string().contains("wrong password"), "{e}");
            }
            assert!(!finish_restore(&data, &data.join("commos.db")).unwrap(), "nothing to restore yet");
            b.prepare(&made.name, None).await.unwrap();
            drop((b, store));
            assert!(finish_restore(&data, &data.join("commos.db")).unwrap());
            assert!(!finish_restore(&data, &data.join("commos.db")).unwrap(), "only once");

            let (_, store, t) = open(&data, password).await;
            assert_eq!(numbers(&*store, t).await, ["200"]);
            assert_eq!(std::fs::read(data.join("secrets/pin.key")).unwrap(), b"then");
            assert_eq!(std::fs::read(kept.join(&voicemail)).unwrap(), b"hello");
            assert_eq!(std::fs::read(kept.join("later")).unwrap(), b"later", "what came since is not lost");
            assert_eq!(std::fs::read(data.join("before-restore/secrets/pin.key")).unwrap(), b"now");
            assert!(data.join("before-restore/commos.db").is_file());
            std::fs::remove_dir_all(data).unwrap();
        }
    }

    #[tokio::test]
    async fn what_is_not_a_backup_is_refused_and_changes_nothing() {
        let data = dir();
        let (b, _store, _) = open(&data, None).await;
        std::fs::create_dir_all(b.dir()).unwrap();
        let put = |name: &str, entries: &[(&str, &[u8])]| {
            let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast()));
            for (path, data) in entries {
                let mut head = tar::Header::new_gnu();
                // As somebody with bad intentions would, past what the library allows.
                head.as_gnu_mut().unwrap().name[..path.len()].copy_from_slice(path.as_bytes());
                head.set_size(data.len() as u64);
                head.set_mode(0o600);
                head.set_cksum();
                tar.append(&head, *data).unwrap();
            }
            std::fs::write(b.dir().join(name), tar.into_inner().unwrap().finish().unwrap()).unwrap();
        };
        let about = br#"{"format":1,"made_at":"2026-12-01T00:00:00.000Z","made_by":"x","recordings":false}"#;
        std::fs::write(b.dir().join("commos-junk.tar.gz"), b"junk").unwrap();
        put("commos-other.tar.gz", &[("photo.jpg", b"x")]);
        put("commos-escape.tar.gz", &[("about.json", about), ("secrets/../../evil", b"x")]);
        put("commos-empty.tar.gz", &[("about.json", about)]);
        put("commos-damaged.tar.gz", &[("about.json", about), ("commos.db", b"not a database, but long enough to be looked at")]);
        put("commos-new.tar.gz", &[("about.json", br#"{"format":9,"made_at":"2026-12-01T00:00:00.000Z","made_by":"x","recordings":false}"#)]);
        for name in ["junk", "other", "escape", "empty", "damaged", "new"] {
            assert!(b.prepare(&format!("commos-{name}.tar.gz"), None).await.is_err(), "{name}");
            assert!(!finish_restore(&data, &data.join("commos.db")).unwrap(), "{name}");
        }
        assert!(!data.join("evil").exists());
        for name in ["../commos.db", "commos.db", "commos-../x.tar.gz", "commos-nothing.tar.gz"] {
            assert!(matches!(b.path(name), Err(BackupError::Unknown)), "{name}");
        }
        std::fs::remove_dir_all(data).unwrap();
    }

    #[tokio::test]
    async fn one_a_night_and_only_the_latest_are_kept() {
        let data = dir();
        let (b, _store, _) = open(&data, None).await;
        let at = |s: &str| s.parse::<jiff::Zoned>().unwrap();
        b.tend(&at("2026-12-01T14:00:00+00:00[UTC]")).await;
        assert!(b.list().is_empty(), "not by day");
        for day in 1..=4 {
            b.tend(&at("2026-12-01T03:00:00+00:00[UTC]")).await;
            b.tend(&at("2026-12-01T03:15:00+00:00[UTC]")).await;
            // Make it look as old as it would be by tomorrow.
            let latest = b.list().into_iter().find(|b| !b.name.contains("old")).unwrap();
            let old = b.dir().join(format!("commos-old{day}-nightly.tar.gz"));
            std::fs::rename(b.path(&latest.name).unwrap(), &old).unwrap();
            let then = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400 * (9 - day));
            File::options().write(true).open(old).unwrap().set_modified(then).unwrap();
        }
        let names: Vec<String> = b.list().into_iter().map(|b| b.name).collect();
        assert_eq!(names, ["commos-old4-nightly.tar.gz", "commos-old3-nightly.tar.gz"]);
        std::fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn pbkdf2_as_published() {
        // RFC 7914 §11 gives PBKDF2-HMAC-SHA256 with one round; ours differs only in how many.
        let mut m = mac(b"passwd");
        m.update(b"salt\0\0\0\x01");
        let first: [u8; 32] = m.finalize().into_bytes().into();
        assert_eq!(first[..4], [0x55, 0xac, 0x04, 0x6e]);
    }
}
