//! Serverless matchmaking.
//!
//! Players in the same room find each other through free public MQTT brokers, used only
//! as a bulletin board. Every few seconds each player posts an encrypted note: "I'm in
//! this room, my virtual address is 10.77.0.N, reach me at <public ip:port> or
//! <lan ip:port>". Everyone else in the room reads it and hole-punches a direct UDP path.
//! The topic name and the note are derived from the room code, so the brokers only ever
//! see random-looking bytes. Game traffic never goes through the brokers.
//!
//! Public STUN servers tell each player its own public address. Neither STUN nor MQTT
//! needs anything set up by us, and nobody has to open a port.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::log;

/// Public MQTT brokers. We use all that answer, so two players never miss each other
/// because they happened to pick different ones.
pub const BROKERS: &[&str] = &["broker.hivemq.com:1883", "broker.emqx.io:1883", "test.mosquitto.org:1883"];

/// Public STUN servers used to learn our own public address.
pub const STUN_SERVERS: &[&str] = &["stun.l.google.com:19302", "stun1.l.google.com:19302", "stun.cloudflare.com:3478"];

const ANNOUNCE_MAGIC: &[u8; 4] = b"M1A1";

pub fn sha(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

static RNG_CTR: AtomicU64 = AtomicU64::new(0);

/// Non-cryptographic-quality but unique randomness (ids, nonces, vip picks).
pub fn random_u64() -> u64 {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let c = RNG_CTR.fetch_add(1, Ordering::Relaxed);
    let local = &c as *const u64 as usize;
    let h = sha(&[&t.to_le_bytes(), &c.to_le_bytes(), &std::process::id().to_le_bytes(), &local.to_le_bytes()]);
    u64::from_le_bytes(h[..8].try_into().unwrap())
}

pub fn room_secret(room: &str) -> u32 {
    let h = sha(&[b"m1online-secret:", room.as_bytes()]);
    u32::from_be_bytes([h[0], h[1], h[2], h[3]])
}

// ------------------------------------------------------------------ announcements

pub struct Announce {
    pub id: u64,
    pub vip: u8,
    pub public: SocketAddrV4,
    pub lan: SocketAddrV4,
    pub name: String,
}

pub fn enc_announce(a: &Announce) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(ANNOUNCE_MAGIC);
    v.extend_from_slice(&a.id.to_be_bytes());
    v.push(a.vip);
    for s in [a.public, a.lan] {
        v.extend_from_slice(&s.ip().octets());
        v.extend_from_slice(&s.port().to_be_bytes());
    }
    let n = &a.name.as_bytes()[..a.name.len().min(32)];
    v.push(n.len() as u8);
    v.extend_from_slice(n);
    v
}

pub fn dec_announce(p: &[u8]) -> Option<Announce> {
    if p.len() < 4 + 8 + 1 + 12 + 1 || &p[..4] != ANNOUNCE_MAGIC {
        return None;
    }
    let id = u64::from_be_bytes(p[4..12].try_into().ok()?);
    let vip = p[12];
    let addr = |o: usize| SocketAddrV4::new(Ipv4Addr::new(p[o], p[o + 1], p[o + 2], p[o + 3]), u16::from_be_bytes([p[o + 4], p[o + 5]]));
    let public = addr(13);
    let lan = addr(19);
    let nl = p[25] as usize;
    let name = String::from_utf8_lossy(p.get(26..26 + nl)?).to_string();
    Some(Announce { id, vip, public, lan, name })
}

// ------------------------------------------------------------------ MQTT bulletin board

pub struct Signal {
    topic: String,
    cipher: ChaCha20Poly1305,
    outbox: Mutex<Option<Vec<u8>>>,
    inbox: Mutex<Vec<Vec<u8>>>,
    lobby: Mutex<Option<Vec<u8>>>,
    brokers_up: AtomicU64,
}

/// Shared, unencrypted topic the server browser reads. Only what the player chose to
/// make public goes here: name, open room code (never a private one), player count.
pub const LOBBY_TOPIC: &str = "m1online/v1/lobby";

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars().take(32) {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => {}
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The presence note for the server browser.
pub fn lobby_json(id: u64, name: &str, room: Option<&str>, players: usize, version: &str) -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!(
        "{{\"v\":1,\"id\":\"{id:016x}\",\"name\":{},\"room\":{},\"players\":{players},\"ver\":{},\"t\":{t}}}",
        json_str(name),
        room.map(json_str).unwrap_or_else(|| "null".into()),
        json_str(version)
    )
}

impl Signal {
    pub fn new(room: &str) -> Signal {
        let t = sha(&[b"m1online-topic:", room.as_bytes()]);
        let k = sha(&[b"m1online-key:", room.as_bytes()]);
        let hex: String = t[..16].iter().map(|b| format!("{b:02x}")).collect();
        Signal {
            topic: format!("m1online/v1/{hex}"),
            cipher: ChaCha20Poly1305::new(Key::from_slice(&k)),
            outbox: Mutex::new(None),
            inbox: Mutex::new(Vec::new()),
            lobby: Mutex::new(None),
            brokers_up: AtomicU64::new(0),
        }
    }

    pub fn start(&'static self) {
        for b in BROKERS {
            std::thread::spawn(move || broker_thread(self, b));
        }
    }

    /// Set the note we keep posting.
    pub fn set_announce(&self, plain: Vec<u8>) {
        *self.outbox.lock().unwrap() = Some(plain);
    }

    /// Set the presence note shown in the server browser (None = not listed).
    pub fn set_lobby(&self, note: Option<Vec<u8>>) {
        *self.lobby.lock().unwrap() = note;
    }

    /// Notes from others (decrypted), since the last call.
    pub fn take_inbox(&self) -> Vec<Vec<u8>> {
        std::mem::take(&mut *self.inbox.lock().unwrap())
    }

    pub fn brokers_connected(&self) -> u64 {
        self.brokers_up.load(Ordering::Relaxed)
    }

    pub fn seal(&self, plain: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&random_u64().to_le_bytes());
        nonce[8..].copy_from_slice(&(random_u64() as u32).to_le_bytes());
        let mut out = nonce.to_vec();
        out.extend(self.cipher.encrypt(Nonce::from_slice(&nonce), plain).unwrap_or_default());
        out
    }

    pub fn open(&self, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < 12 + 16 {
            return None;
        }
        self.cipher.decrypt(Nonce::from_slice(&sealed[..12]), &sealed[12..]).ok()
    }
}

fn mqtt_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s);
}

fn mqtt_packet(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut v = vec![kind];
    let mut n = body.len();
    loop {
        let mut b = (n % 128) as u8;
        n /= 128;
        if n > 0 {
            b |= 0x80;
        }
        v.push(b);
        if n == 0 {
            break;
        }
    }
    v.extend_from_slice(body);
    v
}

pub fn mqtt_connect(client_id: &str) -> Vec<u8> {
    let mut b = Vec::new();
    mqtt_str(&mut b, b"MQTT");
    b.push(4); // MQTT 3.1.1
    b.push(0x02); // clean session
    b.extend_from_slice(&60u16.to_be_bytes()); // keep-alive seconds
    mqtt_str(&mut b, client_id.as_bytes());
    mqtt_packet(0x10, &b)
}

pub fn mqtt_subscribe(topic: &str) -> Vec<u8> {
    let mut b = vec![0, 1]; // packet id
    mqtt_str(&mut b, topic.as_bytes());
    b.push(0); // QoS 0
    mqtt_packet(0x82, &b)
}

pub fn mqtt_publish(topic: &str, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    mqtt_str(&mut b, topic.as_bytes());
    b.extend_from_slice(payload);
    mqtt_packet(0x30, &b)
}

/// Split complete MQTT packets off the front of `buf`: (first byte, body).
pub fn mqtt_take(buf: &mut Vec<u8>) -> Option<(u8, Vec<u8>)> {
    let mut len = 0usize;
    let mut mul = 1usize;
    let mut i = 1;
    loop {
        let b = *buf.get(i)?;
        len += (b & 0x7f) as usize * mul;
        mul *= 128;
        i += 1;
        if b & 0x80 == 0 {
            break;
        }
        if i > 4 {
            buf.clear();
            return None;
        }
    }
    if buf.len() < i + len {
        return None;
    }
    let kind = buf[0];
    let body = buf[i..i + len].to_vec();
    buf.drain(..i + len);
    Some((kind, body))
}

/// (topic, payload) of a PUBLISH body.
pub fn mqtt_publish_body(kind: u8, body: &[u8]) -> Option<(String, &[u8])> {
    if body.len() < 2 {
        return None;
    }
    let tl = u16::from_be_bytes([body[0], body[1]]) as usize;
    let topic = String::from_utf8_lossy(body.get(2..2 + tl)?).to_string();
    let mut o = 2 + tl;
    if (kind >> 1) & 3 != 0 {
        o += 2; // packet id for QoS > 0
    }
    Some((topic, body.get(o..)?))
}

fn broker_thread(sig: &'static Signal, host: &'static str) {
    let mut backoff = 3u64;
    loop {
        match broker_session(sig, host) {
            Ok(()) => {}
            Err(e) => {
                if backoff <= 3 {
                    log(&format!("matchmaking board {host}: {e}"));
                }
            }
        }
        std::thread::sleep(Duration::from_secs(backoff));
        backoff = (backoff * 2).min(60);
    }
}

fn broker_session(sig: &'static Signal, host: &str) -> std::io::Result<()> {
    let addr = host
        .to_socket_addrs()?
        .find(|a| matches!(a, SocketAddr::V4(_)))
        .ok_or_else(|| std::io::Error::other("no IPv4 address"))?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    s.set_read_timeout(Some(Duration::from_millis(250)))?;
    s.set_nodelay(true)?;
    s.write_all(&mqtt_connect(&format!("m1o-{:016x}", random_u64())))?;
    s.write_all(&mqtt_subscribe(&sig.topic))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut last_pub = Instant::now() - Duration::from_secs(60);
    let mut last_lobby = Instant::now() - Duration::from_secs(60);
    let mut last_rx = Instant::now();
    let mut connected = false;
    let result = loop {
        if last_pub.elapsed() >= Duration::from_secs(3) {
            last_pub = Instant::now();
            let note = sig.outbox.lock().unwrap().clone();
            match note {
                Some(plain) => s.write_all(&mqtt_publish(&sig.topic, &sig.seal(&plain)))?,
                None => s.write_all(&[0xc0, 0])?, // PINGREQ
            }
        }
        if last_lobby.elapsed() >= Duration::from_secs(10) {
            last_lobby = Instant::now();
            let note = sig.lobby.lock().unwrap().clone();
            if let Some(note) = note {
                s.write_all(&mqtt_publish(LOBBY_TOPIC, &note))?;
            }
        }
        match s.read(&mut chunk) {
            Ok(0) => break Err(std::io::Error::other("closed by broker")),
            Ok(n) => {
                last_rx = Instant::now();
                buf.extend_from_slice(&chunk[..n]);
                while let Some((kind, body)) = mqtt_take(&mut buf) {
                    match kind >> 4 {
                        2 => {
                            // CONNACK
                            if body.get(1) != Some(&0) {
                                break;
                            }
                            if !connected {
                                connected = true;
                                sig.brokers_up.fetch_add(1, Ordering::Relaxed);
                                log(&format!("matchmaking board {host} connected"));
                            }
                        }
                        3 => {
                            if let Some((topic, payload)) = mqtt_publish_body(kind, &body) {
                                if topic == sig.topic {
                                    if let Some(plain) = sig.open(payload) {
                                        sig.inbox.lock().unwrap().push(plain);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) => break Err(e),
        }
        if last_rx.elapsed() > Duration::from_secs(90) {
            break Err(std::io::Error::other("broker went quiet"));
        }
    };
    if connected {
        sig.brokers_up.fetch_sub(1, Ordering::Relaxed);
    }
    result
}

// ------------------------------------------------------------------ STUN

pub const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xa4, 0x42];

pub fn stun_request() -> Vec<u8> {
    let mut v = vec![0x00, 0x01, 0x00, 0x00];
    v.extend_from_slice(&STUN_COOKIE);
    v.extend_from_slice(&random_u64().to_le_bytes());
    v.extend_from_slice(&(random_u64() as u32).to_le_bytes());
    v
}

pub fn is_stun_response(p: &[u8]) -> bool {
    p.len() >= 20 && p[0] == 0x01 && p[1] == 0x01 && p[4..8] == STUN_COOKIE
}

/// Our public address from a STUN Binding Success response.
pub fn stun_mapped(p: &[u8]) -> Option<SocketAddrV4> {
    if !is_stun_response(p) {
        return None;
    }
    let mut o = 20;
    let mut plain = None;
    while o + 4 <= p.len() {
        let t = u16::from_be_bytes([p[o], p[o + 1]]);
        let l = u16::from_be_bytes([p[o + 2], p[o + 3]]) as usize;
        let v = p.get(o + 4..o + 4 + l)?;
        if l >= 8 && v[1] == 0x01 {
            let port = u16::from_be_bytes([v[2], v[3]]);
            let ip = [v[4], v[5], v[6], v[7]];
            if t == 0x0020 {
                let port = port ^ 0x2112;
                let ip = [ip[0] ^ 0x21, ip[1] ^ 0x12, ip[2] ^ 0xa4, ip[3] ^ 0x42];
                return Some(SocketAddrV4::new(Ipv4Addr::from(ip), port));
            }
            if t == 0x0001 {
                plain = Some(SocketAddrV4::new(Ipv4Addr::from(ip), port));
            }
        }
        o += 4 + ((l + 3) & !3);
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lobby_note_is_escaped_json() {
        let j = lobby_json(1, "Sam \"the\" \\king\n", Some("PUBLIC"), 2, "0.3.0");
        assert!(j.contains(r#""name":"Sam \"the\" \\king""#), "{j}");
        assert!(j.contains(r#""room":"PUBLIC""#) && j.contains(r#""players":2"#));
        assert!(lobby_json(1, "x", None, 0, "0.3.0").contains(r#""room":null"#));
    }

    #[test]
    fn announce_round_trip() {
        let a = Announce {
            id: 0x0102030405060708,
            vip: 7,
            public: "1.2.3.4:5000".parse().unwrap(),
            lan: "192.168.1.9:6000".parse().unwrap(),
            name: "Samuel".into(),
        };
        let b = dec_announce(&enc_announce(&a)).unwrap();
        assert_eq!((b.id, b.vip, b.public, b.lan, b.name.as_str()), (a.id, 7, a.public, a.lan, "Samuel"));
    }

    #[test]
    fn sealed_notes_only_open_with_the_same_room() {
        let a = Signal::new("ROOM1");
        let b = Signal::new("ROOM1");
        let c = Signal::new("ROOM2");
        let sealed = a.seal(b"hello");
        assert_eq!(b.open(&sealed).as_deref(), Some(&b"hello"[..]));
        assert!(c.open(&sealed).is_none());
        assert_ne!(a.topic, c.topic);
    }

    #[test]
    fn mqtt_framing_round_trip() {
        let payload = vec![7u8; 300]; // needs a 2-byte remaining length
        let mut buf = mqtt_publish("t/x", &payload);
        buf.extend_from_slice(&[0xd0, 0]); // PINGRESP after it
        let (kind, body) = mqtt_take(&mut buf).unwrap();
        let (topic, p) = mqtt_publish_body(kind, &body).unwrap();
        assert_eq!((topic.as_str(), p.len()), ("t/x", 300));
        assert_eq!(mqtt_take(&mut buf), Some((0xd0, vec![])));
        assert!(mqtt_take(&mut buf).is_none());
    }

    #[test]
    fn stun_xor_mapped_address() {
        // Binding success with XOR-MAPPED-ADDRESS for 203.0.113.5:40000
        let mut p = vec![0x01, 0x01, 0x00, 0x0c];
        p.extend_from_slice(&STUN_COOKIE);
        p.extend_from_slice(&[0; 12]);
        let port = 40000u16 ^ 0x2112;
        let ip = [203 ^ 0x21, 0 ^ 0x12, 113 ^ 0xa4, 5 ^ 0x42];
        p.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        p.extend_from_slice(&port.to_be_bytes());
        p.extend_from_slice(&ip);
        assert_eq!(stun_mapped(&p), Some("203.0.113.5:40000".parse().unwrap()));
    }
}
