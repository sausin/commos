//! Finding a carrier by its name alone (RFC 3263): DNS says which machines take its calls, in which
//! order, and on which port.
//!
//! The system's resolver cannot be asked for `SRV` records, so this is a small DNS client of our own.
//! What it finds is only a hint: without an answer, the name is looked up like any other.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;

const SRV: u16 = 33;
/// How long a name server gets.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long to believe what was found, whatever the records say.
const KEEP: std::ops::RangeInclusive<u64> = 300..=3600;

#[derive(Default)]
pub struct Srv {
    found: Mutex<HashMap<String, (Instant, Vec<SocketAddr>)>>,
    /// Ask these, not the system's.
    #[cfg(test)]
    pub ask: Mutex<Vec<SocketAddr>>,
}

#[derive(Clone, Debug, PartialEq)]
struct Record {
    priority: u16,
    weight: u16,
    port: u16,
    target: String,
    ttl: u32,
}

impl Srv {
    /// The machines behind `name` (`_sip._udp.example.com`), the one to use first. Empty if there are no
    /// such records.
    pub async fn find(&self, name: &str) -> Vec<SocketAddr> {
        if let Some((until, at)) = self.found.lock().expect("srv").get(name) {
            if *until > Instant::now() {
                return at.clone();
            }
        }
        let mut records = Vec::new();
        for server in self.servers().await {
            if let Some(r) = ask(server, name).await {
                records = r;
                break;
            }
        }
        in_order(&mut records, |n| by_chance() % n);
        let mut at = Vec::new();
        for r in &records {
            if let Ok(found) = tokio::net::lookup_host((r.target.as_str(), r.port)).await {
                at.extend(found.filter(SocketAddr::is_ipv4)); // as is our socket
            }
        }
        let ttl = records.iter().map(|r| u64::from(r.ttl)).min().unwrap_or(0).clamp(*KEEP.start(), *KEEP.end());
        let until = Instant::now() + Duration::from_secs(ttl);
        self.found.lock().expect("srv").insert(name.into(), (until, at.clone()));
        at
    }

    /// The first one does not answer: use the next.
    pub fn failed(&self, name: &str) {
        if let Some((_, at)) = self.found.lock().expect("srv").get_mut(name) {
            if !at.is_empty() {
                at.rotate_left(1);
            }
        }
    }

    async fn servers(&self) -> Vec<SocketAddr> {
        #[cfg(test)]
        return self.ask.lock().expect("srv").clone();
        #[cfg(not(test))]
        name_servers(&tokio::fs::read_to_string("/etc/resolv.conf").await.unwrap_or_default())
    }
}

fn by_chance() -> u32 {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).expect("the system has random numbers");
    u32::from_ne_bytes(b)
}

#[cfg_attr(test, allow(dead_code))]
fn name_servers(conf: &str) -> Vec<SocketAddr> {
    let of = |l: &str| l.trim().strip_prefix("nameserver")?.trim().parse::<IpAddr>().ok();
    conf.lines().filter_map(of).take(2).map(|ip| SocketAddr::new(ip, 53)).collect()
}

/// `None` if the server gave no usable answer; empty if it says there are no records.
async fn ask(server: SocketAddr, name: &str) -> Option<Vec<Record>> {
    let id = by_chance() as u16;
    let query = query(id, name)?;
    let any: IpAddr = if server.is_ipv4() { [0; 4].into() } else { [0u16; 8].into() };
    let socket = UdpSocket::bind((any, 0)).await.ok()?;
    // Only what comes from there is let in.
    socket.connect(server).await.ok()?;
    socket.send(&query).await.ok()?;
    let mut buf = [0u8; 4096];
    let answer = async {
        loop {
            let n = socket.recv(&mut buf).await.ok()?;
            // Somebody else's guess at an answer is passed over.
            if buf[..n].get(..2) == Some(&id.to_be_bytes()[..]) && buf[..n].get(12..query.len()) == Some(&query[12..]) {
                return read(&buf[..n], query.len());
            }
        }
    };
    tokio::time::timeout(PATIENCE, answer).await.ok()?
}

fn query(id: u16, name: &str) -> Option<Vec<u8>> {
    let mut q = id.to_be_bytes().to_vec();
    q.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]); // recursion wanted; one question
    for label in name.trim_end_matches('.').split('.') {
        let len = u8::try_from(label.len()).ok().filter(|l| (1..64).contains(l))?;
        q.push(len);
        q.extend(label.to_ascii_lowercase().as_bytes());
    }
    q.push(0);
    q.extend(SRV.to_be_bytes());
    q.extend([0, 1]);
    (q.len() <= 12 + 255 + 4).then_some(q)
}

fn read(m: &[u8], mut at: usize) -> Option<Vec<Record>> {
    let u16_at = |i: usize| Some(u16::from_be_bytes(m.get(i..i + 2)?.try_into().ok()?));
    // An answer, and either fine or "no such name".
    if m[2] & 0x80 == 0 || !matches!(m[3] & 0x0f, 0 | 3) {
        return None;
    }
    let mut out = Vec::new();
    for _ in 0..u16_at(6)? {
        at = name(m, at)?.1;
        let (kind, len) = (u16_at(at)?, u16_at(at + 8)? as usize);
        let ttl = u32::from_be_bytes(m.get(at + 4..at + 8)?.try_into().ok()?);
        at += 10;
        if kind == SRV {
            let target = name(m, at + 6)?.0;
            // A lone "." means the service is not offered.
            if !target.is_empty() {
                out.push(Record { priority: u16_at(at)?, weight: u16_at(at + 2)?, port: u16_at(at + 4)?, target, ttl });
            }
        }
        at += len;
    }
    Some(out)
}

/// The name at `at`, and where what follows it starts.
fn name(m: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut after = None;
    // Pointers can go round in circles.
    for _ in 0..128 {
        let len = *m.get(at)? as usize;
        match len {
            0 => return Some((out, after.unwrap_or(at + 1))),
            1..=63 => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(std::str::from_utf8(m.get(at + 1..at + 1 + len)?).ok()?);
                at += 1 + len;
            }
            0xc0.. => {
                after.get_or_insert(at + 2);
                at = (len & 0x3f) << 8 | *m.get(at + 1)? as usize;
            }
            _ => return None,
        }
    }
    None
}

/// By priority, and among equals by chance in proportion to their weight (RFC 2782). `below(n)` is a
/// random number below `n`.
fn in_order(records: &mut [Record], below: impl Fn(u32) -> u32) {
    records.sort_by_key(|r| (r.priority, r.weight));
    let mut i = 0;
    while i < records.len() {
        let same = records[i..].iter().take_while(|r| r.priority == records[i].priority).count();
        let total: u32 = records[i..i + same].iter().map(|r| u32::from(r.weight)).sum();
        let mut left = below(total + 1);
        let pick = records[i..i + same].iter().position(|r| {
            let here = left <= u32::from(r.weight);
            left = left.saturating_sub(u32::from(r.weight));
            here
        });
        records[i..=i + pick.unwrap_or(0)].rotate_right(1);
        i += 1;
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A name server that knows these `(priority, port, target)` for whatever it is asked.
    pub async fn name_server(records: Vec<(u16, u16, &'static str)>) -> SocketAddr {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            while let Ok((n, from)) = socket.recv_from(&mut buf).await {
                socket.send_to(&answer(&buf[..n], &records), from).await.unwrap();
            }
        });
        addr
    }

    fn answer(q: &[u8], records: &[(u16, u16, &str)]) -> Vec<u8> {
        let mut a = q.to_vec();
        a[2] = 0x81;
        a[7] = records.len() as u8;
        for (priority, port, target) in records {
            let mut data = [priority.to_be_bytes(), [0, 5], port.to_be_bytes()].concat();
            for l in target.split('.') {
                data.push(l.len() as u8);
                data.extend(l.as_bytes());
            }
            data.push(0);
            a.extend([0xc0, 12, 0, 33, 0, 1, 0, 0, 0, 60, 0, data.len() as u8]); // the name asked for
            a.extend(data);
        }
        a
    }

    #[tokio::test]
    async fn the_best_comes_first_until_it_fails() {
        let srv = Srv::default();
        *srv.ask.lock().unwrap() = vec![name_server(vec![(20, 5070, "127.0.0.2"), (10, 5080, "127.0.0.1")]).await];
        let name = "_sip._udp.example.com";
        let [one, two] = ["127.0.0.1:5080", "127.0.0.2:5070"].map(|a| a.parse::<SocketAddr>().unwrap());
        assert_eq!(srv.find(name).await, [one, two]);
        srv.failed(name);
        assert_eq!(srv.find(name).await, [two, one]);
        assert!(Srv::default().find(name).await.is_empty(), "nobody to ask");
    }

    #[test]
    fn nonsense_is_no_answer() {
        let q = query(7, "_sip._udp.example.com").unwrap();
        let good = answer(&q, &[(1, 5060, "a.example.com")]);
        assert_eq!(read(&good, q.len()).unwrap()[0].target, "a.example.com");
        for cut in q.len()..good.len() {
            assert_eq!(read(&good[..cut], q.len()), None);
        }
        let mut circle = good.clone();
        let at = q.len();
        circle[at + 1] = at as u8;
        assert_eq!(read(&circle, at), None);
        assert_eq!(read(&answer(&q, &[]), q.len()), Some(vec![]));
        assert!(query(1, "a..b").is_none() && query(1, &"x".repeat(64)).is_none());
    }

    #[test]
    fn weight_decides_among_equals() {
        let r = |priority, weight| Record { priority, weight, port: 1, target: String::new(), ttl: 0 };
        let first = |n: u32| {
            let mut all = [r(2, 9), r(1, 30), r(1, 10)];
            in_order(&mut all, |total| n.min(total - 1));
            assert_eq!(all[2].priority, 2);
            all[0].weight
        };
        assert_eq!([first(0), first(10), first(11), first(40)], [10, 10, 30, 30]);
    }

    #[test]
    fn reads_where_to_ask() {
        let conf = "# made by hand\nsearch lan\nnameserver 192.168.1.1\nnameserver ::1\nnameserver 9.9.9.9\n";
        assert_eq!(name_servers(conf), ["192.168.1.1:53".parse().unwrap(), "[::1]:53".parse().unwrap()]);
    }
}
