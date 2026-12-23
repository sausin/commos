//! Streams call audio from the media plane to storage while the call is in progress.
//!
//! ```text
//! RTP relay ──copy──▶ per-call chunk (32 KB) ──queue──▶ one writer thread ──append──▶ spool file
//! ```
//!
//! **The relay never waits on storage.** It appends to an in-memory chunk and hands full chunks to
//! a queue; a single dedicated thread does every blocking write. That thread is separate from
//! tokio's blocking pool on purpose: a hung NAS mount can stall it, and must not take the rest of
//! the daemon's file I/O with it.
//!
//! **Memory is bounded across all calls** by [`QUEUE_BYTES`], not per call. If storage stalls for
//! long enough to fill the queue, audio is dropped but accounted for, and silence of the same
//! length is written once storage recovers, so a recording's timeline stays true.
//!
//! **A crash loses only the last chunk.** Audio lands in a `.partial/<node>/<run>/` spool under the
//! storage root as the call proceeds; whatever an earlier run left there is recovered at startup.
//! Recording stops, and calls carry on, when free space runs low (see [`SpoolRoot::min_free`]).
//! Dropping the last [`Recorder`] handle finishes the file, so every way a call can end is covered.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use commos_core::common::Uuid;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;

use crate::audio::AudioFormat;

/// Audio handed to the writer at a time: ~4 s of G.711, so storage sees one small sequential
/// append per call every few seconds rather than 50 a second.
const CHUNK_BYTES: usize = 32 * 1024;
/// Most audio that may wait for storage, over all calls (~40 s of 100 calls).
pub const QUEUE_BYTES: usize = 32 * 1024 * 1024;
/// Longest recording kept (12 h of G.711), so a call that is never hung up cannot fill the disk.
const MAX_RECORDING_BYTES: u64 = 12 * 3600 * 8000;
/// How long a free-space reading is trusted.
const FREE_SPACE_TTL: Duration = Duration::from_secs(5);
const PARTIAL_DIR: &str = ".partial";

/// Identifies one recording; `object_id` becomes the stored Object's id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordingKey {
    pub tenant: Uuid,
    pub call_id: Uuid,
    pub object_id: Uuid,
    pub format: AudioFormat,
}

impl RecordingKey {
    fn file_name(&self) -> String {
        format!("{}.{}.{}.{}", self.tenant, self.call_id, self.object_id, self.format.tag())
    }

    fn from_file_name(name: &str) -> Option<Self> {
        let mut parts = name.split('.');
        let mut id = || parts.next().and_then(|s| Uuid::parse(s).ok());
        let (tenant, call_id, object_id) = (id()?, id()?, id()?);
        let format = AudioFormat::from_tag(parts.next()?)?;
        parts.next().is_none().then_some(RecordingKey { tenant, call_id, object_id, format })
    }
}

/// A complete recording in the spool, ready to be moved to its final place and indexed.
#[derive(Clone, Debug)]
pub struct Finished {
    pub key: RecordingKey,
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
}

/// A directory recordings can be spooled in.
#[derive(Clone, Debug)]
pub struct SpoolRoot {
    pub path: PathBuf,
    /// Refuse to create `path` itself. Set for an operator-chosen mount: if the share is not
    /// mounted the directory is missing, and creating it would silently fill the local disk.
    pub must_exist: bool,
    /// Bytes to leave free on its filesystem; 0 for no limit. Below this no new recording starts
    /// here. Calls already being recorded may use half of it before they are cut short.
    pub min_free: u64,
}

/// Recent free-space readings by directory, so storage is not asked on every write.
#[derive(Default)]
struct FreeSpace(HashMap<PathBuf, (Instant, u64)>);

impl FreeSpace {
    /// Bytes available in `dir`. A filesystem that cannot say is taken to have room.
    fn get(&mut self, dir: &Path) -> u64 {
        if let Some((at, free)) = self.0.get(dir) {
            if at.elapsed() < FREE_SPACE_TTL {
                return *free;
            }
        }
        let free = match rustix::fs::statvfs(dir) {
            Ok(s) if s.f_blocks > 0 => s.f_bavail.saturating_mul(s.f_frsize),
            _ => u64::MAX,
        };
        self.0.insert(dir.into(), (Instant::now(), free));
        free
    }
}

enum Msg {
    Chunk { key: RecordingKey, gap: u64, data: Vec<u8> },
    End(RecordingKey),
}

/// Handle to the writer thread; makes a [`Recorder`] per call.
#[derive(Clone)]
pub struct RecordingWriter {
    tx: mpsc::Sender<Msg>,
    queued: Arc<AtomicUsize>,
    limit: usize,
}

impl RecordingWriter {
    /// Start the writer thread, and a second one that recovers what an earlier run left behind.
    /// Both report to `done`. `roots` are tried in order when a recording starts.
    pub fn start(
        roots: Vec<SpoolRoot>,
        node: String,
        done: UnboundedSender<Finished>,
    ) -> std::io::Result<Self> {
        let run = Uuid::now_v7().to_string();
        let (writer, rx) = Self::channel(QUEUE_BYTES);
        {
            let (roots, node, run, done) = (roots.clone(), node.clone(), run.clone(), done.clone());
            std::thread::Builder::new()
                .name("rec-recover".into())
                .spawn(move || recover(&roots, &node, &run, &done))?;
        }
        let queued = writer.queued.clone();
        std::thread::Builder::new()
            .name("rec-writer".into())
            .spawn(move || write_loop(rx, &queued, &roots, &node, &run, &done))?;
        Ok(writer)
    }

    fn channel(limit: usize) -> (Self, mpsc::Receiver<Msg>) {
        let (tx, rx) = mpsc::channel();
        (RecordingWriter { tx, queued: Arc::new(AtomicUsize::new(0)), limit }, rx)
    }

    /// Begin recording a call. Nothing is written until audio arrives, so a call that is never
    /// answered leaves no file.
    pub fn recorder(&self, tenant: Uuid, call_id: Uuid) -> Recorder {
        Recorder(Arc::new(Inner {
            writer: self.clone(),
            tenant,
            call_id,
            object_id: Uuid::now_v7(),
            state: Mutex::new(State::default()),
        }))
    }
}

/// One call's recording. Clones share the recording, which is finished when the last is dropped.
#[derive(Clone)]
pub struct Recorder(Arc<Inner>);

struct Inner {
    writer: RecordingWriter,
    tenant: Uuid,
    call_id: Uuid,
    object_id: Uuid,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    chunk: Vec<u8>,
    /// Bytes dropped since the last chunk the queue accepted.
    gap: u64,
    total: u64,
    format: AudioFormat,
}

impl Recorder {
    /// Set what the audio is encoded as, once negotiated; call before the first
    /// [`write`](Self::write).
    pub fn set_format(&self, format: AudioFormat) {
        self.0.state.lock().expect("recorder mutex not poisoned").format = format;
    }

    pub fn format(&self) -> AudioFormat {
        self.0.state.lock().expect("recorder mutex not poisoned").format
    }

    /// Append audio. Never blocks on storage.
    pub fn write(&self, audio: &[u8]) {
        let mut st = self.0.state.lock().expect("recorder mutex not poisoned");
        if st.total >= MAX_RECORDING_BYTES {
            return;
        }
        st.total += audio.len() as u64;
        if st.total >= MAX_RECORDING_BYTES {
            tracing::warn!(call_id = %self.0.call_id, "recording reached its maximum length; stopping");
        }
        if st.chunk.capacity() == 0 {
            st.chunk.reserve_exact(CHUNK_BYTES + 2048);
        }
        st.chunk.extend_from_slice(audio);
        if st.chunk.len() >= CHUNK_BYTES {
            self.0.submit(&mut st);
        }
    }
}

impl Inner {
    fn key(&self, format: AudioFormat) -> RecordingKey {
        RecordingKey { tenant: self.tenant, call_id: self.call_id, object_id: self.object_id, format }
    }

    fn submit(&self, st: &mut State) {
        let data = std::mem::take(&mut st.chunk);
        let len = data.len();
        let w = &self.writer;
        if w.queued.fetch_add(len, Ordering::Relaxed) + len > w.limit {
            w.queued.fetch_sub(len, Ordering::Relaxed);
            if st.gap == 0 {
                tracing::error!(call_id = %self.call_id, "recording storage is not keeping up; dropping audio");
            }
            st.gap += len as u64;
            return;
        }
        let gap = std::mem::take(&mut st.gap);
        let _ = w.tx.send(Msg::Chunk { key: self.key(st.format), gap, data });
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let mut st = std::mem::take(self.state.get_mut().unwrap_or_else(|e| e.into_inner()));
        if st.total > 0 {
            self.submit(&mut st);
            let _ = self.writer.tx.send(Msg::End(self.key(st.format)));
        }
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn run_dir(root: &Path, node: &str, run: &str) -> PathBuf {
    root.join(PARTIAL_DIR).join(node).join(run)
}

fn low_space() -> std::io::Error {
    std::io::Error::other("too little free space (recordings_min_free_mb)")
}

struct SpoolFile {
    file: File,
    path: PathBuf,
    sha: Sha256,
    bytes: u64,
    root: SpoolRoot,
}

impl SpoolFile {
    /// Create the spool file under the first root that accepts it.
    fn create(
        roots: &[SpoolRoot],
        node: &str,
        run: &str,
        key: &RecordingKey,
        space: &mut FreeSpace,
    ) -> Option<Self> {
        for root in roots {
            let dir = run_dir(&root.path, node, run);
            let path = dir.join(key.file_name());
            let opened = if root.must_exist && !root.path.is_dir() {
                Err(std::io::Error::new(std::io::ErrorKind::NotFound, "directory missing (not mounted?)"))
            } else {
                std::fs::create_dir_all(&dir).and_then(|()| {
                    if space.get(&root.path) < root.min_free {
                        return Err(low_space());
                    }
                    File::create(&path)
                })
            };
            match opened {
                Ok(file) => {
                    return Some(SpoolFile { file, path, sha: Sha256::new(), bytes: 0, root: root.clone() })
                }
                Err(e) => tracing::error!(error = %e, dir = %root.path.display(), call_id = %key.call_id,
                    "cannot record to this directory"),
            }
        }
        None
    }

    /// Append `gap` bytes of silence, then `data`, unless space has nearly run out.
    fn append_chunk(&mut self, gap: u64, silence: u8, data: &[u8], space: &mut FreeSpace) -> std::io::Result<()> {
        if space.get(&self.root.path) < self.root.min_free / 2 {
            return Err(low_space());
        }
        self.append_silence(gap, silence)?;
        self.append(data)
    }

    fn append(&mut self, data: &[u8]) -> std::io::Result<()> {
        self.file.write_all(data)?;
        self.sha.update(data);
        self.bytes += data.len() as u64;
        Ok(())
    }

    fn append_silence(&mut self, mut len: u64, silence: u8) -> std::io::Result<()> {
        let block = [silence; 4096];
        while len > 0 {
            let n = len.min(block.len() as u64);
            self.append(&block[..n as usize])?;
            len -= n;
        }
        Ok(())
    }

    fn finish(self, key: RecordingKey) -> std::io::Result<Finished> {
        // A failed write may have left bytes past the last good append.
        self.file.set_len(self.bytes)?;
        self.file.sync_all()?;
        Ok(Finished { key, path: self.path, bytes: self.bytes, sha256: hex(&self.sha.finalize()) })
    }
}

/// What the writer holds per recording. `broken` stops further writes after an error, so what
/// was stored up to then is kept as one contiguous recording.
struct Active {
    spool: Option<SpoolFile>,
    broken: bool,
}

fn write_loop(
    rx: mpsc::Receiver<Msg>,
    queued: &AtomicUsize,
    roots: &[SpoolRoot],
    node: &str,
    run: &str,
    done: &UnboundedSender<Finished>,
) {
    let mut active: HashMap<Uuid, Active> = HashMap::new();
    let mut space = FreeSpace::default();
    for msg in rx {
        match msg {
            Msg::Chunk { key, gap, data } => {
                let a = active.entry(key.object_id).or_insert_with(|| {
                    let spool = SpoolFile::create(roots, node, run, &key, &mut space);
                    Active { broken: spool.is_none(), spool }
                });
                if let (false, Some(f)) = (a.broken, a.spool.as_mut()) {
                    if let Err(e) = f.append_chunk(gap, key.format.silence(), &data, &mut space) {
                        tracing::error!(error = %e, call_id = %key.call_id, path = %f.path.display(),
                            "recording write failed; keeping what was stored so far");
                        a.broken = true;
                    }
                }
                queued.fetch_sub(data.len(), Ordering::Relaxed);
            }
            Msg::End(key) => {
                let Some(f) = active.remove(&key.object_id).and_then(|a| a.spool) else { continue };
                match f.finish(key) {
                    Ok(fin) => {
                        let _ = done.send(fin);
                    }
                    Err(e) => tracing::error!(error = %e, call_id = %key.call_id,
                        "could not finish recording; it will be recovered at the next start"),
                }
            }
        }
    }
}

/// Report every recording this node's earlier runs left in the spool.
fn recover(roots: &[SpoolRoot], node: &str, run: &str, done: &UnboundedSender<Finished>) {
    for root in roots {
        let Ok(runs) = std::fs::read_dir(root.path.join(PARTIAL_DIR).join(node)) else { continue };
        for dir in runs.flatten().filter(|d| d.file_name() != run).map(|d| d.path()) {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let Some(key) = entry.file_name().to_str().and_then(RecordingKey::from_file_name) else {
                    continue;
                };
                match hash_file(&entry.path()) {
                    Ok((0, _)) => {
                        let _ = std::fs::remove_file(entry.path());
                    }
                    Ok((bytes, sha256)) => {
                        tracing::info!(call_id = %key.call_id, bytes, "recovering interrupted recording");
                        let _ = done.send(Finished { key, path: entry.path(), bytes, sha256 });
                    }
                    Err(e) => tracing::warn!(error = %e, path = %entry.path().display(),
                        "cannot read interrupted recording"),
                }
            }
            // Only succeeds once emptied, i.e. on the start after everything in it was recovered.
            let _ = std::fs::remove_dir(&dir);
        }
    }
}

fn hash_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let (mut sha, mut bytes) = (Sha256::new(), 0u64);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok((bytes, hex(&sha.finalize())));
        }
        sha.update(&buf[..n]);
        bytes += n as u64;
    }
}

/// This node's stable id, kept in `{data_dir}/node_id`. Several nodes may share one recordings
/// directory; it stops one from "recovering" a call another is still recording.
pub fn node_id(data_dir: &str) -> std::io::Result<String> {
    let path = format!("{}/node_id", data_dir.trim_end_matches('/'));
    if let Some(id) = std::fs::read_to_string(&path).ok().and_then(|s| Uuid::parse(s.trim()).ok()) {
        return Ok(id.to_string());
    }
    let id = Uuid::now_v7().to_string();
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(&path, &id)?;
    Ok(id)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    pub fn tmp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("commos-{tag}-{}", Uuid::now_v7()))
    }

    pub fn root(path: &Path, must_exist: bool) -> SpoolRoot {
        SpoolRoot { path: path.into(), must_exist, min_free: 0 }
    }

    async fn next(rx: &mut UnboundedReceiver<Finished>) -> Finished {
        tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("timed out").unwrap()
    }

    #[tokio::test]
    async fn streams_during_the_call_and_finishes_when_the_last_handle_drops() {
        let dir = tmp("rec");
        let (tx, mut rx) = unbounded_channel();
        let w = RecordingWriter::start(vec![root(&dir, false)], "n".into(), tx).unwrap();
        let (t, call) = (Uuid::now_v7(), Uuid::now_v7());
        let rec = w.recorder(t, call);
        let other = rec.clone();
        let audio: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        audio.chunks(160).for_each(|p| rec.write(p));

        // Most of it reaches the disk while the call is still up.
        let spooled = || {
            let run = std::fs::read_dir(dir.join(".partial/n")).ok()?.flatten().next()?;
            let f = std::fs::read_dir(run.path()).ok()?.flatten().next()?;
            Some(f.metadata().ok()?.len())
        };
        for _ in 0..500 {
            if spooled().is_some_and(|n| n >= 65_536) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(spooled().unwrap() >= 65_536);

        drop(rec);
        assert!(rx.try_recv().is_err(), "another handle is still recording");
        drop(other);
        let f = next(&mut rx).await;
        assert_eq!((f.key.tenant, f.key.call_id, f.bytes), (t, call, 100_000));
        assert_eq!(std::fs::read(&f.path).unwrap(), audio);
        assert_eq!(f.sha256, hex(&Sha256::digest(&audio)));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn a_call_without_audio_leaves_nothing() {
        let (w, rx) = RecordingWriter::channel(QUEUE_BYTES);
        drop(w.recorder(Uuid::now_v7(), Uuid::now_v7()));
        assert!(rx.try_recv().is_err());
    }

    /// Storage stalls until the queue is full: memory stays capped, and the lost audio becomes
    /// silence of the same length so the timeline is preserved.
    #[tokio::test]
    async fn stalled_storage_bounds_memory_and_keeps_the_timeline() {
        let dir = tmp("stall");
        let (w, rx) = RecordingWriter::channel(2 * CHUNK_BYTES);
        let rec = w.recorder(Uuid::now_v7(), Uuid::now_v7());
        rec.set_format(AudioFormat::Alaw);
        (0..5).for_each(|_| rec.write(&[7; CHUNK_BYTES])); // two fit, three are dropped
        assert_eq!(w.queued.load(Ordering::Relaxed), 2 * CHUNK_BYTES);

        let (tx, mut done) = unbounded_channel();
        let (queued, roots) = (w.queued.clone(), vec![root(&dir, false)]);
        std::thread::spawn(move || write_loop(rx, &queued, &roots, "n", "r", &tx));
        while w.queued.load(Ordering::Relaxed) > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        rec.write(&[9; 160]);
        drop(rec);
        let f = next(&mut done).await;
        let got = std::fs::read(&f.path).unwrap();
        assert_eq!(got.len(), 5 * CHUNK_BYTES + 160);
        assert!(got[..2 * CHUNK_BYTES].iter().all(|&b| b == 7));
        assert!(got[2 * CHUNK_BYTES..5 * CHUNK_BYTES].iter().all(|&b| b == AudioFormat::Alaw.silence()));
        assert!(got[5 * CHUNK_BYTES..].iter().all(|&b| b == 9));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn an_unmounted_share_falls_back_without_being_created() {
        let (nas, local) = (tmp("nas"), tmp("local"));
        let (tx, mut rx) = unbounded_channel();
        let roots = vec![root(&nas, true), root(&local, false)];
        let w = RecordingWriter::start(roots, "n".into(), tx).unwrap();
        w.recorder(Uuid::now_v7(), Uuid::now_v7()).write(b"audio");
        let f = next(&mut rx).await;
        assert!(f.path.starts_with(&local));
        assert!(!nas.exists());
        std::fs::remove_dir_all(local).ok();
    }

    /// A root without enough free space is passed over; with no root left the call goes unrecorded.
    #[tokio::test]
    async fn no_recording_starts_when_space_is_low() {
        let (full, local) = (tmp("full"), tmp("spare"));
        let full_root = SpoolRoot { min_free: u64::MAX - 1, ..root(&full, false) };
        let (tx, mut rx) = unbounded_channel();
        let w = RecordingWriter::start(vec![full_root.clone(), root(&local, false)], "n".into(), tx).unwrap();
        w.recorder(Uuid::now_v7(), Uuid::now_v7()).write(b"audio");
        assert!(next(&mut rx).await.path.starts_with(&local));

        let (tx, mut rx) = unbounded_channel();
        let w = RecordingWriter::start(vec![full_root], "n".into(), tx).unwrap();
        w.recorder(Uuid::now_v7(), Uuid::now_v7()).write(b"audio");
        drop(w);
        assert!(rx.recv().await.is_none(), "nothing recorded");
        for d in [full, local] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Space running out mid-call keeps what was recorded until then.
    #[test]
    fn a_running_recording_may_use_half_the_reserve() {
        let dir = tmp("reserve");
        let r = SpoolRoot { min_free: 1000, ..root(&dir, false) };
        let key = RecordingKey {
            tenant: Uuid::now_v7(),
            call_id: Uuid::now_v7(),
            object_id: Uuid::now_v7(),
            format: AudioFormat::Ulaw,
        };
        let free = |n| FreeSpace(HashMap::from([(dir.clone(), (Instant::now(), n))]));
        assert!(SpoolFile::create(std::slice::from_ref(&r), "n", "r", &key, &mut free(999)).is_none());
        let mut f = SpoolFile::create(&[r], "n", "r", &key, &mut free(1000)).unwrap();
        f.append_chunk(0, 0xFF, b"kept", &mut free(500)).unwrap();
        assert!(f.append_chunk(0, 0xFF, b"lost", &mut free(499)).is_err());
        let fin = f.finish(key).unwrap();
        assert_eq!((fin.bytes, std::fs::read(fin.path).unwrap()), (4, b"kept".to_vec()));
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn recovers_earlier_runs_of_this_node_only() {
        let dir = tmp("recover");
        let key = || RecordingKey {
            tenant: Uuid::now_v7(),
            call_id: Uuid::now_v7(),
            object_id: Uuid::now_v7(),
            format: AudioFormat::G722,
        };
        let (mine, theirs, live) = (key(), key(), key());
        for (node, run, k) in [("me", "old", mine), ("peer", "old", theirs), ("me", "now", live)] {
            let d = run_dir(&dir, node, run);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(k.file_name()), b"partial").unwrap();
        }
        let (tx, mut rx) = unbounded_channel();
        recover(&[root(&dir, false)], "me", "now", &tx);
        let f = rx.try_recv().unwrap();
        assert_eq!((f.key, f.bytes), (mine, 7));
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn node_id_is_stable() {
        let dir = tmp("node");
        let d = dir.to_str().unwrap();
        assert_eq!(node_id(d).unwrap(), node_id(d).unwrap());
        std::fs::remove_dir_all(dir).ok();
    }
}
