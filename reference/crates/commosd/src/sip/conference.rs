//! Conference rooms: who is in them, and the task that mixes each one's audio.
//!
//! ```text
//! member's RTP ─▶ their jitter buffer ─┐             ┌─▶ member (without themselves)
//! member's RTP ─▶ their jitter buffer ─┼─▶ mixer ─▶ frame ─▶ member (the same for all who listen)
//! ```
//!
//! The mixer adds a frame together 50 times a second and hands it to the members, each of whose own
//! task sends it to their phone. A room exists while somebody is in it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use commos_core::common::{Timestamp, Uuid};
use serde::Serialize;
use tokio::sync::broadcast;

use super::g711::{self, G711};
use super::leg::{LegMedia, MAX_RTP};
use super::mix::{next_of_loop, Frame, Jitter, FRAME};
use crate::recorder::Recorder;

/// The rooms in use.
#[derive(Clone, Default)]
pub struct Rooms(Arc<Mutex<HashMap<Uuid, Arc<Room>>>>);

struct Room {
    opened: Instant,
    members: Mutex<Vec<Arc<Member>>>,
    /// `None` when the conference is ended for everybody.
    frames: broadcast::Sender<Option<Arc<Frame>>>,
    closed: AtomicBool,
    /// Tones about to be played to everybody (μ-law).
    chimes: Mutex<Vec<u8>>,
    setup: Setup,
}

/// What a room is like.
#[derive(Default)]
pub struct Setup {
    /// Played to whoever is alone (μ-law).
    pub music: Arc<[u8]>,
    pub recorder: Option<Recorder>,
    /// Sound a tone when somebody comes or goes.
    pub announce: bool,
}

struct Member {
    key: u64,
    guest: Guest,
    since: Timestamp,
    muted: AtomicBool,
    talking: AtomicBool,
    audio: Mutex<Jitter>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Guest {
    /// Their call, by which they can be hung up on.
    pub call_id: Uuid,
    pub number: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip)]
    pub internal: bool,
}

/// Somebody in a room, as others see them.
#[derive(Debug, Serialize)]
pub struct Present {
    #[serde(flatten)]
    pub guest: Guest,
    pub since: Timestamp,
    pub muted: bool,
    pub talking: bool,
}

/// A place in a room, given up when dropped.
pub struct Seat {
    rooms: Rooms,
    id: Uuid,
    room: Arc<Room>,
    member: Arc<Member>,
    frames: broadcast::Receiver<Option<Arc<Frame>>>,
}

impl Rooms {
    /// Enter a room, opening it if nobody is there. Also says whether it was.
    pub fn enter(&self, id: Uuid, guest: Guest, muted: bool, setup: impl FnOnce() -> Setup) -> (Seat, bool) {
        static KEYS: AtomicU64 = AtomicU64::new(1);
        let member = Arc::new(Member {
            key: KEYS.fetch_add(1, Ordering::Relaxed),
            guest,
            since: Timestamp::now(),
            muted: AtomicBool::new(muted),
            talking: AtomicBool::new(false),
            audio: Mutex::default(),
        });
        let mut rooms = self.0.lock().expect("rooms");
        let opens = !rooms.contains_key(&id);
        let room = rooms.entry(id).or_insert_with(|| {
            Arc::new(Room {
                opened: Instant::now(),
                members: Mutex::default(),
                frames: broadcast::channel(8).0,
                closed: AtomicBool::new(false),
                chimes: Mutex::default(),
                setup: setup(),
            })
        });
        let frames = room.frames.subscribe();
        room.members.lock().expect("members").push(member.clone());
        if opens {
            tokio::spawn(mix(room.clone()));
        } else {
            room.chime(660.0, 880.0);
        }
        (Seat { rooms: self.clone(), id, room: room.clone(), member, frames }, opens)
    }

    pub fn present(&self, id: Uuid) -> Vec<Present> {
        let rooms = self.0.lock().expect("rooms");
        let Some(room) = rooms.get(&id) else { return Vec::new() };
        let members = room.members.lock().expect("members");
        let show = |m: &Arc<Member>| Present {
            guest: m.guest.clone(),
            since: m.since,
            muted: m.muted.load(Ordering::Relaxed),
            talking: m.talking.load(Ordering::Relaxed),
        };
        members.iter().map(show).collect()
    }

    /// Mute somebody, or let them speak. False if they are not there.
    pub fn mute(&self, id: Uuid, call: Uuid, muted: bool) -> bool {
        let rooms = self.0.lock().expect("rooms");
        let Some(room) = rooms.get(&id) else { return false };
        let members = room.members.lock().expect("members");
        let found = members.iter().find(|m| m.guest.call_id == call);
        found.map(|m| m.muted.store(muted, Ordering::Relaxed)).is_some()
    }

    /// End the conference for everybody in it.
    pub fn close(&self, id: Uuid) {
        if let Some(room) = self.0.lock().expect("rooms").get(&id) {
            room.closed.store(true, Ordering::Relaxed);
        }
    }
}

impl Room {
    fn chime(&self, first: f64, then: f64) {
        if self.setup.announce {
            let tones = [first, then].map(|f| g711::tone(f, 100, 3000, G711::Ulaw)).concat();
            self.chimes.lock().expect("chimes").extend(tones);
        }
    }
}

impl Seat {
    /// Take part until the conference is ended (or the future dropped).
    pub async fn sit(&mut self, leg: &mut LegMedia, codec: G711, pt: u8) {
        let mut buf = [0u8; MAX_RTP];
        let mut own = [0u8; FRAME];
        let mut first = true;
        loop {
            tokio::select! {
                r = leg.recv(&mut buf) => match r {
                    Ok(Some(n)) if !self.member.muted.load(Ordering::Relaxed) => {
                        if let Some((seq, audio)) = audio_in(&buf[..n], pt) {
                            self.member.audio.lock().expect("audio").push(codec, seq, audio);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => return,
                },
                f = self.frames.recv() => match f {
                    Ok(Some(f)) => {
                        leg.send_audio(pt, f.heard_by(self.member.key, codec, &mut own), first).await;
                        first = false;
                    }
                    Ok(None) | Err(broadcast::error::RecvError::Closed) => return,
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                },
            }
        }
    }

    /// Leave. If that empties the room, how long it was in use.
    pub fn leave(self) -> Option<Duration> {
        self.stand_up()
    }

    fn stand_up(&self) -> Option<Duration> {
        let mut rooms = self.rooms.0.lock().expect("rooms");
        let mut members = self.room.members.lock().expect("members");
        let i = members.iter().position(|m| m.key == self.member.key)?;
        members.remove(i);
        if members.is_empty() {
            rooms.remove(&self.id);
            return Some(self.room.opened.elapsed());
        }
        self.room.chime(880.0, 660.0);
        None
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        self.stand_up();
    }
}

/// The sequence number and audio of an RTP packet, if it is of type `pt`.
fn audio_in(packet: &[u8], pt: u8) -> Option<(u16, &[u8])> {
    let head = packet.get(..12)?;
    if head[1] & 0x7f != pt {
        return None;
    }
    let mut at = 12 + 4 * (head[0] & 0x0f) as usize;
    if head[0] & 0x10 != 0 {
        let ext = packet.get(at..at + 4)?;
        at += 4 + 4 * u16::from_be_bytes([ext[2], ext[3]]) as usize;
    }
    Some((u16::from_be_bytes([head[2], head[3]]), packet.get(at..)?))
}

/// Mix a room until it is empty.
async fn mix(room: Arc<Room>) {
    let mut ticker = tokio::time::interval(Duration::from_millis(20));
    let mut pos = 0;
    loop {
        ticker.tick().await;
        let mut frame = Frame::default();
        {
            let members = room.members.lock().expect("members");
            if members.is_empty() {
                return;
            }
            for m in members.iter() {
                let said = m.audio.lock().expect("audio").pop().filter(|_| !m.muted.load(Ordering::Relaxed));
                m.talking.store(said.is_some(), Ordering::Relaxed);
                if let Some(audio) = said {
                    frame.speaks(m.key, audio);
                }
            }
            let mut chimes = room.chimes.lock().expect("chimes");
            let n = chimes.len().min(FRAME);
            if n > 0 {
                let mut chime: Vec<u8> = chimes.drain(..n).collect();
                chime.resize(FRAME, G711::Ulaw.silence());
                frame.sounds(&next_of_loop(&chime, &mut 0));
            }
            if members.len() == 1 {
                frame.sounds(&next_of_loop(&room.setup.music, &mut pos));
            } else if let Some(rec) = &room.setup.recorder {
                rec.write(frame.all(G711::Ulaw));
            }
        }
        let over = room.closed.load(Ordering::Relaxed);
        let _ = room.frames.send((!over).then(|| Arc::new(frame)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtp_with_extras() {
        let mut p = vec![0x91, 0x80, 0, 7, 0, 0, 0, 0, 0, 0, 0, 0, 9, 9, 9, 9, 0, 0, 0, 1, 8, 8, 8, 8];
        p.extend([1, 2, 3]);
        assert_eq!(audio_in(&p, 0), Some((7, &[1u8, 2, 3][..])));
        assert_eq!(audio_in(&p, 101), None);
        assert_eq!(audio_in(&p[..14], 0), None);
    }

    #[tokio::test]
    async fn rooms_come_and_go() {
        let (rooms, id) = (Rooms::default(), Uuid::now_v7());
        let guest = |n: &str| Guest { call_id: Uuid::now_v7(), number: n.into(), name: None, internal: true };
        let (a, opened) = rooms.enter(id, guest("200"), false, Setup::default);
        let (b, again) = rooms.enter(id, guest("201"), false, Setup::default);
        assert!(opened && !again);
        let there = rooms.present(id);
        assert!(rooms.mute(id, there[1].guest.call_id, true) && rooms.present(id)[1].muted);
        assert!(a.leave().is_none());
        assert!(b.leave().is_some());
        assert!(rooms.present(id).is_empty() && rooms.0.lock().unwrap().is_empty());
    }
}
