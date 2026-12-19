//! m1online: online play for Majesty (Majesty HD / Gold), over the game's own DirectPlay
//! TCP/IP multiplayer.
//!
//! Loaded into MajestyHD.exe as version.dll (see proxy.rs). DirectPlay's TCP/IP service
//! provider (the system's dpwsockx.dll) does the game's networking; we patch its Winsock
//! imports so that its LAN traffic is carried over the internet:
//!   * every player gets a virtual address 10.77.0.N, and DirectPlay is told that this is
//!     the machine's address;
//!   * LAN broadcasts (the session list) go to everyone in the room;
//!   * UDP to 10.77.0.N goes straight to that player over a hole-punched path;
//!   * TCP to 10.77.0.N is carried over that same path (stream.rs);
//!   * whatever reaches the game from the tunnel arrives on loopback, and the hook
//!     rewrites the addresses it reports so the game sees 10.77.0.N.

#![allow(clippy::missing_safety_doc)]

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub mod proto;
#[cfg(target_arch = "x86")]
mod proxy;
pub mod signal;
pub mod stream;
pub mod update;
use proto::*;

// ---------------------------------------------------------------- FFI

type Socket = usize;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockAddrIn {
    pub family: u16,
    pub port: u16, // network byte order
    pub addr: [u8; 4],
    pub zero: [u8; 8],
}

const AF_INET: u16 = 2;
const LOOPBACK: [u8; 4] = [127, 0, 0, 1];
const DPLAY_ENUM_PORT: u16 = 47624;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(h: *mut c_void, name: *const u8) -> *mut c_void;
    fn LoadLibraryA(name: *const u8) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, new: u32, old: *mut u32) -> i32;
    fn GetModuleHandleExA(flags: u32, name: *const u8, out: *mut *mut c_void) -> i32;
    fn DisableThreadLibraryCalls(h: *mut c_void) -> i32;
}

#[link(name = "ws2_32")]
extern "system" {
    fn getsockname(s: Socket, name: *mut SockAddrIn, namelen: *mut i32) -> i32;
    fn gethostname(name: *mut u8, len: i32) -> i32;
}

type SendToFn = unsafe extern "system" fn(Socket, *const u8, i32, i32, *const SockAddrIn, i32) -> i32;
type RecvFromFn = unsafe extern "system" fn(Socket, *mut u8, i32, i32, *mut SockAddrIn, *mut i32) -> i32;
type BindFn = unsafe extern "system" fn(Socket, *const SockAddrIn, i32) -> i32;
type ConnectFn = unsafe extern "system" fn(Socket, *const SockAddrIn, i32) -> i32;
type AcceptFn = unsafe extern "system" fn(Socket, *mut SockAddrIn, *mut i32) -> Socket;
type NameFn = unsafe extern "system" fn(Socket, *mut SockAddrIn, *mut i32) -> i32;
type GetHostByNameFn = unsafe extern "system" fn(*const u8) -> *mut HostEnt;
type LoadLibraryAFn = unsafe extern "system" fn(*const u8) -> *mut c_void;
type LoadLibraryWFn = unsafe extern "system" fn(*const u16) -> *mut c_void;

#[repr(C)]
pub struct HostEnt {
    name: *mut u8,
    aliases: *mut *mut u8,
    addrtype: i16,
    length: i16,
    addr_list: *mut *mut u8,
}

static ORIG_SENDTO: AtomicUsize = AtomicUsize::new(0);
static ORIG_RECVFROM: AtomicUsize = AtomicUsize::new(0);
static ORIG_BIND: AtomicUsize = AtomicUsize::new(0);
static ORIG_CONNECT: AtomicUsize = AtomicUsize::new(0);
static ORIG_ACCEPT: AtomicUsize = AtomicUsize::new(0);
static ORIG_GETPEERNAME: AtomicUsize = AtomicUsize::new(0);
static ORIG_GETSOCKNAME: AtomicUsize = AtomicUsize::new(0);
static ORIG_GETHOSTBYNAME: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOADLIBRARYA: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOADLIBRARYW: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------- logging + config

static LOG: Mutex<Option<File>> = Mutex::new(None);
static START: OnceLock<Instant> = OnceLock::new();

pub fn game_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn log(msg: &str) {
    let t = START.get_or_init(Instant::now).elapsed().as_secs_f32();
    if let Ok(mut g) = LOG.lock() {
        if g.is_none() {
            *g = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(std::env::var("M1ONLINE_LOG").map(PathBuf::from).unwrap_or_else(|_| game_dir().join("m1online.log")))
                .ok();
        }
        if let Some(f) = g.as_mut() {
            let _ = writeln!(f, "[{t:9.3}] {msg}");
            let _ = f.flush();
        }
    }
}

#[macro_export]
macro_rules! logf { ($($a:tt)*) => { $crate::log(&format!($($a)*)) } }
mod menu;
mod display;

pub struct Config {
    pub enabled: bool,
    pub relay: String,
    pub room: String,
    pub name: String,
    pub verbose: bool,
    pub p2p: bool,
    /// Also send broadcasts to the real LAN (normal LAN play keeps working).
    pub lan: bool,
    /// Show this room (code + player names) in the server browser.
    pub listed: Option<bool>,
    /// Check GitHub for a newer version when the game starts.
    pub update: bool,
    /// Fullscreen becomes windowed fullscreen, and Alt+Enter toggles a window.
    pub borderless: bool,
}

/// Room used when none is set: everyone with the mod and no room code meets here.
pub const DEFAULT_ROOM: &str = "PUBLIC";

pub fn load_config() -> Config {
    let mut c = Config {
        enabled: true,
        relay: String::new(),
        room: String::new(),
        name: std::env::var("USERNAME").unwrap_or_else(|_| "Player".into()),
        verbose: false,
        p2p: true,
        lan: true,
        listed: None,
        update: true,
        borderless: true,
    };
    let truthy = |v: &str| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
    if let Ok(text) = std::fs::read_to_string(game_dir().join("m1online.ini")) {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') || line.starts_with(';') || line.starts_with('[') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                let v = v.trim().to_string();
                match k.trim().to_ascii_lowercase().as_str() {
                    "enabled" => c.enabled = v != "0" && !v.eq_ignore_ascii_case("false"),
                    "relay" => c.relay = v,
                    "room" => c.room = v.to_ascii_uppercase(),
                    "name" => c.name = v,
                    "verbose" => c.verbose = truthy(&v),
                    "p2p" => c.p2p = v != "0" && !v.eq_ignore_ascii_case("false"),
                    "lan" => c.lan = v != "0" && !v.eq_ignore_ascii_case("false"),
                    "listed" if !v.is_empty() => c.listed = Some(truthy(&v)),
                    "update" => c.update = v != "0" && !v.eq_ignore_ascii_case("false"),
                    "borderless" => c.borderless = v != "0" && !v.eq_ignore_ascii_case("false"),
                    _ => {}
                }
            }
        }
    }
    // Environment overrides (handy for testing two clients on one PC).
    if let Ok(v) = std::env::var("M1ONLINE_RELAY") { c.relay = v; }
    if let Ok(v) = std::env::var("M1ONLINE_ROOM") { c.room = v.to_ascii_uppercase(); }
    if let Ok(v) = std::env::var("M1ONLINE_NAME") { c.name = v; }
    if let Ok(v) = std::env::var("M1ONLINE_VERBOSE") { c.verbose = v == "1"; }
    if std::env::var("M1ONLINE_P2P").map(|v| v == "0").unwrap_or(false) { c.p2p = false; }
    if std::env::var("M1ONLINE_LAN").map(|v| v == "0").unwrap_or(false) { c.lan = false; }
    if let Ok(v) = std::env::var("M1ONLINE_LISTED") { c.listed = Some(v == "1"); }
    if std::env::var("M1ONLINE_UPDATE").map(|v| v == "0").unwrap_or(false) { c.update = false; }
    if c.room.is_empty() {
        c.room = DEFAULT_ROOM.into();
    }
    c
}

static VERBOSE: AtomicU8 = AtomicU8::new(0);
static P2P: AtomicU8 = AtomicU8::new(1);
static LAN: AtomicU8 = AtomicU8::new(1);
pub(crate) fn verbose() -> bool { VERBOSE.load(Ordering::Relaxed) != 0 }

// ---------------------------------------------------------------- tunnel state

struct Peer {
    id: u64,
    name: String,
    public: SocketAddrV4,
    lan: SocketAddrV4,
    direct: Option<SocketAddrV4>,
    direct_seen: Instant,
    last_note: Instant,
    warned: bool,
}

/// How players find each other.
enum Mode {
    /// Optional self-hosted relay: assigns addresses and forwards traffic when a direct
    /// path fails.
    Relay(SocketAddrV4),
    /// Default, no server of our own: public MQTT brokers as a meeting point, public
    /// STUN for our public address, and direct P2P only.
    Serverless(&'static signal::Signal),
}

struct Net {
    sock: UdpSocket,
    mode: Mode,
    room: String,
    name: String,
    listed: bool,
    lan_ip: Ipv4Addr,
    peer_id: u64,
    my_vip: AtomicU8,
    token: AtomicU32,
    secret: AtomicU32,
    public: Mutex<Option<SocketAddrV4>>,
    peers: Mutex<HashMap<u8, Peer>>,
    /// (remote vip, remote port) -> loopback socket used to hand packets to the game
    injectors: Mutex<HashMap<(u8, u16), UdpSocket>>,
    /// loopback port of an injector -> (remote vip, remote port)
    inj_by_port: Mutex<HashMap<u16, (u8, u16)>>,
}

static NET: OnceLock<Option<&'static Net>> = OnceLock::new();

fn resolve_v4(host: &str) -> Option<SocketAddrV4> {
    host.to_socket_addrs()
        .ok()
        .and_then(|mut it| it.find_map(|a| match a { SocketAddr::V4(v) => Some(v), _ => None }))
}

/// Stream layer -> tunnel.
fn stream_send(vip: u8, pkt: &[u8]) {
    if let Some(Some(n)) = NET.get() {
        n.send_game(vip, 0, 0, pkt);
    }
}

fn net() -> Option<&'static Net> {
    *NET.get_or_init(|| {
        let cfg = load_config();
        VERBOSE.store(cfg.verbose as u8, Ordering::Relaxed);
        P2P.store(cfg.p2p as u8, Ordering::Relaxed);
        LAN.store(cfg.lan as u8, Ordering::Relaxed);
        if !cfg.enabled {
            log("disabled in m1online.ini; game runs as plain LAN");
            return None;
        }
        let peer_id = signal::random_u64();
        let mode = if cfg.relay.is_empty() {
            let sig: &'static signal::Signal = Box::leak(Box::new(signal::Signal::new(&cfg.room)));
            Mode::Serverless(sig)
        } else {
            match resolve_v4(&cfg.relay) {
                Some(a) => Mode::Relay(a),
                None => {
                    logf!("cannot resolve relay '{}'", cfg.relay);
                    return None;
                }
            }
        };
        let sock = match UdpSocket::bind("0.0.0.0:0") {
            Ok(s) => s,
            Err(e) => {
                logf!("cannot open tunnel socket: {e}");
                return None;
            }
        };
        let _ = sock.set_read_timeout(Some(Duration::from_millis(20)));
        // Our LAN address (the one with a route to the internet), for same-network peers.
        let probe: SocketAddr = match &mode {
            Mode::Relay(a) => SocketAddr::V4(*a),
            Mode::Serverless(_) => "8.8.8.8:53".parse().unwrap(),
        };
        let lan_ip = UdpSocket::bind("0.0.0.0:0")
            .and_then(|s| { s.connect(probe)?; s.local_addr() })
            .ok()
            .and_then(|a| match a { SocketAddr::V4(v) => Some(*v.ip()), _ => None })
            .unwrap_or(Ipv4Addr::UNSPECIFIED);
        let serverless = matches!(mode, Mode::Serverless(_));
        let n: &'static Net = Box::leak(Box::new(Net {
            sock,
            mode,
            room: cfg.room.clone(),
            name: cfg.name.clone(),
            // Open lobby is listed by default; private rooms only if the player says so.
            listed: cfg.listed.unwrap_or(cfg.room == DEFAULT_ROOM),
            lan_ip,
            peer_id,
            // Serverless: pick our own address now; clashes are settled as notes arrive.
            my_vip: AtomicU8::new(if serverless { (peer_id % 250) as u8 + 1 } else { 0 }),
            token: AtomicU32::new(0),
            secret: AtomicU32::new(if serverless { signal::room_secret(&cfg.room) } else { 0 }),
            public: Mutex::new(None),
            peers: Mutex::new(HashMap::new()),
            injectors: Mutex::new(HashMap::new()),
            inj_by_port: Mutex::new(HashMap::new()),
        }));
        stream::init(stream_send);
        match &n.mode {
            Mode::Relay(r) => logf!("online play via relay {r}, room {}, name {}", n.room, n.name),
            Mode::Serverless(sig) => {
                logf!(
                    "online play (no server), room {}, name {}, address 10.77.0.{}",
                    n.room, n.name, n.my_vip.load(Ordering::Relaxed)
                );
                sig.start();
            }
        }
        logf!("tunnel socket {}, lan {}", n.sock.local_addr().map(|a| a.to_string()).unwrap_or_default(), lan_ip);
        std::thread::spawn(move || net_thread(n));
        Some(n)
    })
}

fn vip_of(ip: [u8; 4]) -> Option<u8> {
    if ip[0] == VNET[0] && ip[1] == VNET[1] && ip[2] == VNET[2] && ip[3] != 0 && ip[3] != 255 {
        Some(ip[3])
    } else {
        None
    }
}

fn is_broadcast(ip: [u8; 4]) -> bool {
    ip == [255, 255, 255, 255] || ip[3] == 255
}

fn my_vip() -> u8 {
    match NET.get() {
        Some(Some(n)) => n.my_vip.load(Ordering::Relaxed),
        _ => 0,
    }
}

fn vaddr(vip: u8) -> [u8; 4] {
    [VNET[0], VNET[1], VNET[2], vip]
}

/// A DirectPlay message header (DPSP_MSG_HEADER): size/token, SOCKADDR_IN, "play".
fn is_dplay(p: &[u8]) -> bool {
    p.len() >= 28 && &p[20..24] == b"play"
}

impl Net {
    fn send_raw(&self, pkt: &[u8], to: SocketAddrV4) {
        let _ = self.sock.send_to(pkt, to);
    }

    fn relay(&self) -> Option<SocketAddrV4> {
        match self.mode {
            Mode::Relay(r) => Some(r),
            Mode::Serverless(_) => None,
        }
    }

    /// Send one datagram to a peer, directly if we can, else through the relay (when
    /// there is one). Ports 0 -> 0 carry stream packets.
    fn send_game(&self, dst_vip: u8, src_port: u16, dst_port: u16, payload: &[u8]) {
        let me = self.my_vip.load(Ordering::Relaxed);
        if me == 0 {
            return;
        }
        let direct = {
            let mut peers = self.peers.lock().unwrap();
            match peers.get_mut(&dst_vip) {
                Some(p) => {
                    let d = p.direct.filter(|_| p.direct_seen.elapsed() < DIRECT_TIMEOUT);
                    if d.is_none() && self.relay().is_none() && !p.warned && p.last_note.elapsed() > Duration::from_secs(10) {
                        p.warned = true;
                        logf!("no direct path to {} yet (both routers may be strict); still trying", p.name);
                    }
                    d
                }
                None => return,
            }
        };
        match (direct, self.relay()) {
            (Some(addr), _) => {
                if test_drop() {
                    return;
                }
                let pkt = enc_direct(self.secret.load(Ordering::Relaxed), me, src_port, dst_port, payload);
                self.send_raw(&pkt, addr);
            }
            (None, Some(relay)) => {
                let pkt = enc_data(self.token.load(Ordering::Relaxed), dst_vip, src_port, dst_port, payload);
                self.send_raw(&pkt, relay);
            }
            (None, None) => {}
        }
    }

    fn broadcast_game(&self, src_port: u16, dst_port: u16, payload: &[u8]) {
        let vips: Vec<u8> = self.peers.lock().unwrap().keys().copied().collect();
        for v in vips {
            self.send_game(v, src_port, dst_port, payload);
        }
    }

    /// A datagram from a remote player: stream packet, or something for the game.
    fn deliver(&self, src_vip: u8, src_port: u16, dst_port: u16, payload: &[u8]) {
        if src_port == 0 && dst_port == 0 {
            if let Some(s) = stream::get() {
                s.on_packet(src_vip, payload);
            }
            return;
        }
        let mut owned;
        let mut payload = payload;
        // A session-list request goes to the DirectPlay helper (dplaysvr), which runs
        // outside the game and doesn't see our address rewriting. DirectPlay leaves the
        // sender's IP as 0.0.0.0 for the receiver to fill in from where the packet came
        // from, which would be loopback here: fill in the sender's virtual address.
        if dst_port == DPLAY_ENUM_PORT && is_dplay(payload) && payload[8..12] == [0, 0, 0, 0] {
            owned = payload.to_vec();
            owned[8..12].copy_from_slice(&vaddr(src_vip));
            payload = &owned;
            if verbose() {
                logf!("session query from 10.77.0.{src_vip} (reply port {})", u16::from_be_bytes([owned[6], owned[7]]));
            }
        } else {
            owned = Vec::new();
            let _ = &owned;
        }
        let mut inj = self.injectors.lock().unwrap();
        let sock = match inj.get(&(src_vip, src_port)) {
            Some(s) => s,
            None => {
                let s = match UdpSocket::bind("127.0.0.1:0") {
                    Ok(s) => s,
                    Err(_) => return,
                };
                if let Ok(SocketAddr::V4(a)) = s.local_addr() {
                    self.inj_by_port.lock().unwrap().insert(a.port(), (src_vip, src_port));
                    if verbose() {
                        logf!("injector 127.0.0.1:{} stands for 10.77.0.{}:{}", a.port(), src_vip, src_port);
                    }
                }
                inj.entry((src_vip, src_port)).or_insert(s)
            }
        };
        let _ = sock.send_to(payload, SocketAddrV4::new(Ipv4Addr::LOCALHOST, dst_port));
    }

    /// Relay mode: the relay sends the full member list.
    fn set_peers(&self, list: Vec<PeerInfo>) {
        let mut peers = self.peers.lock().unwrap();
        let me = self.my_vip.load(Ordering::Relaxed);
        let mut fresh = HashMap::new();
        for p in list {
            if p.vip == me {
                continue;
            }
            let (direct, seen) = match peers.remove(&p.vip) {
                Some(old) if old.public == p.public => (old.direct, old.direct_seen),
                _ => {
                    logf!("player joined: {} = 10.77.0.{} ({})", p.name, p.vip, p.public);
                    (None, Instant::now() - DIRECT_TIMEOUT)
                }
            };
            fresh.insert(
                p.vip,
                Peer { id: 0, name: p.name, public: p.public, lan: p.lan, direct, direct_seen: seen, last_note: Instant::now(), warned: false },
            );
        }
        for (vip, old) in peers.drain() {
            logf!("player left: {} = 10.77.0.{}", old.name, vip);
        }
        *peers = fresh;
    }

    /// Serverless mode: one player's note from the meeting board.
    fn on_note(&self, a: signal::Announce) {
        if a.id == self.peer_id || a.vip == 0 || a.vip == 255 {
            return;
        }
        let mut peers = self.peers.lock().unwrap();
        let me = self.my_vip.load(Ordering::Relaxed);
        if a.vip == me && a.id < self.peer_id {
            // Address clash: the player with the higher id moves.
            let taken: Vec<u8> = peers.keys().copied().chain([a.vip]).collect();
            let mut v = me;
            while taken.contains(&v) {
                v = (signal::random_u64() % 250) as u8 + 1;
            }
            self.my_vip.store(v, Ordering::Relaxed);
            logf!("address 10.77.0.{me} was taken; now 10.77.0.{v}");
        } else if a.vip == me {
            return; // they will move
        }
        // Same player under an old address?
        let stale: Vec<u8> = peers.iter().filter(|(v, p)| p.id == a.id && **v != a.vip).map(|(v, _)| *v).collect();
        for v in stale {
            peers.remove(&v);
        }
        match peers.get_mut(&a.vip) {
            Some(p) if p.id == a.id => {
                p.public = a.public;
                p.lan = a.lan;
                p.name = a.name;
                p.last_note = Instant::now();
            }
            _ => {
                logf!("player found: {} = 10.77.0.{} (public {}, lan {})", a.name, a.vip, a.public, a.lan);
                peers.insert(
                    a.vip,
                    Peer {
                        id: a.id,
                        name: a.name,
                        public: a.public,
                        lan: a.lan,
                        direct: None,
                        direct_seen: Instant::now() - DIRECT_TIMEOUT,
                        last_note: Instant::now(),
                        warned: false,
                    },
                );
            }
        }
    }

    fn expire_peers(&self) {
        let mut peers = self.peers.lock().unwrap();
        peers.retain(|v, p| {
            let alive = p.last_note.elapsed() < PEER_TIMEOUT || p.direct_seen.elapsed() < DIRECT_TIMEOUT;
            if !alive {
                logf!("player left: {} = 10.77.0.{}", p.name, v);
            }
            alive
        });
    }

    fn mark_direct(&self, vip: u8, from: SocketAddrV4) {
        let mut peers = self.peers.lock().unwrap();
        if let Some(p) = peers.get_mut(&vip) {
            if p.direct != Some(from) || p.direct_seen.elapsed() >= DIRECT_TIMEOUT {
                logf!("direct P2P path to {} via {}", p.name, from);
            }
            p.direct = Some(from);
            p.direct_seen = Instant::now();
            p.warned = false;
        }
    }

    fn punch_all(&self) {
        if P2P.load(Ordering::Relaxed) == 0 {
            return;
        }
        let me = self.my_vip.load(Ordering::Relaxed);
        let secret = self.secret.load(Ordering::Relaxed);
        let targets: Vec<(u8, Vec<SocketAddrV4>)> = self
            .peers
            .lock()
            .unwrap()
            .iter()
            .map(|(v, p)| {
                let mut t = Vec::new();
                match p.direct.filter(|_| p.direct_seen.elapsed() < DIRECT_TIMEOUT) {
                    Some(d) => t.push(d),
                    None => {
                        for a in [p.public, p.lan] {
                            if !a.ip().is_unspecified() && a.port() != 0 && !t.contains(&a) {
                                t.push(a);
                            }
                        }
                    }
                }
                (*v, t)
            })
            .collect();
        for (v, addrs) in targets {
            let pkt = enc_punch(PUNCH, secret, me, v);
            for a in addrs {
                self.send_raw(&pkt, a);
            }
        }
    }
}

/// Testing aid: M1ONLINE_TEST_LOSS=N drops N% of outgoing tunnel packets.
fn test_drop() -> bool {
    static LOSS: OnceLock<u64> = OnceLock::new();
    let l = *LOSS.get_or_init(|| std::env::var("M1ONLINE_TEST_LOSS").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
    l > 0 && signal::random_u64() % 100 < l
}

const DIRECT_TIMEOUT: Duration = Duration::from_secs(6);
const PEER_TIMEOUT: Duration = Duration::from_secs(15);

fn net_thread(n: &'static Net) {
    let mut buf = [0u8; 4096];
    let mut last_tick = Instant::now() - Duration::from_secs(10);
    let mut last_stream_tick = Instant::now();
    let mut last_relay_reply = Instant::now();
    let mut joined_logged = false;
    // Serverless bookkeeping
    let stun: Vec<SocketAddrV4> = match n.mode {
        Mode::Serverless(_) => signal::STUN_SERVERS.iter().filter_map(|s| resolve_v4(s)).collect(),
        Mode::Relay(_) => Vec::new(),
    };
    let mut stun_seen: HashMap<SocketAddrV4, SocketAddrV4> = HashMap::new();
    let mut last_stun = Instant::now() - Duration::from_secs(60);
    let mut nat_warned = false;
    loop {
        if last_stream_tick.elapsed() >= Duration::from_millis(20) {
            last_stream_tick = Instant::now();
            if let Some(s) = stream::get() {
                s.tick();
            }
        }
        if let Mode::Serverless(sig) = n.mode {
            for note in sig.take_inbox() {
                if let Some(a) = signal::dec_announce(&note) {
                    n.on_note(a);
                }
            }
        }
        if last_tick.elapsed() >= Duration::from_millis(1000) {
            last_tick = Instant::now();
            match n.mode {
                Mode::Relay(relay) => {
                    let me = n.my_vip.load(Ordering::Relaxed);
                    if me == 0 || last_relay_reply.elapsed() > Duration::from_secs(15) {
                        if me != 0 {
                            log("relay silent for 15s, rejoining");
                            n.my_vip.store(0, Ordering::Relaxed);
                        }
                        n.send_raw(&enc_join(&n.room, &n.name, SocketAddrV4::new(n.lan_ip, local_port(&n.sock))), relay);
                        joined_logged = false;
                    } else {
                        n.send_raw(&enc_keepalive(n.token.load(Ordering::Relaxed)), relay);
                        n.punch_all();
                    }
                }
                Mode::Serverless(sig) => {
                    let have_public = n.public.lock().unwrap().is_some();
                    let every = if have_public { 25 } else { 2 };
                    if last_stun.elapsed() >= Duration::from_secs(every) {
                        last_stun = Instant::now();
                        for s in &stun {
                            n.send_raw(&signal::stun_request(), *s);
                        }
                    }
                    let public = n.public.lock().unwrap().unwrap_or(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
                    sig.set_announce(signal::enc_announce(&signal::Announce {
                        id: n.peer_id,
                        vip: n.my_vip.load(Ordering::Relaxed),
                        public,
                        lan: SocketAddrV4::new(n.lan_ip, local_port(&n.sock)),
                        name: n.name.clone(),
                    }));
                    n.expire_peers();
                    let players = n.peers.lock().unwrap().len() + 1;
                    let note = if n.listed {
                        signal::lobby_json(n.peer_id, &n.name, Some(&n.room), players, env!("CARGO_PKG_VERSION"))
                    } else {
                        signal::lobby_json(n.peer_id, "", None, players, env!("CARGO_PKG_VERSION"))
                    };
                    sig.set_lobby(Some(note.into_bytes()));
                    n.punch_all();
                }
            }
        }

        let (len, from) = match n.sock.recv_from(&mut buf) {
            Ok((l, SocketAddr::V4(f))) => (l, f),
            _ => continue,
        };
        let pkt = &buf[..len];
        if pkt.is_empty() {
            continue;
        }
        if signal::is_stun_response(pkt) {
            if let Some(mapped) = signal::stun_mapped(pkt) {
                stun_seen.insert(from, mapped);
                let mut cur = n.public.lock().unwrap();
                if *cur != Some(mapped) {
                    logf!("public address (from STUN {from}): {mapped}");
                    *cur = Some(mapped);
                }
                let ports: Vec<u16> = stun_seen.values().map(|a| a.port()).collect();
                if !nat_warned && ports.len() >= 2 && ports.iter().any(|p| *p != ports[0]) {
                    nat_warned = true;
                    log("warning: this router changes ports per destination (symmetric NAT); direct connections may fail with some players");
                }
            }
            continue;
        }
        let secret = n.secret.load(Ordering::Relaxed);
        let from_relay = n.relay() == Some(from);
        if from_relay {
            last_relay_reply = Instant::now();
        }
        match pkt[0] {
            WELCOME if from_relay => {
                if let Some(w) = dec_welcome(pkt) {
                    n.my_vip.store(w.vip, Ordering::Relaxed);
                    n.token.store(w.token, Ordering::Relaxed);
                    n.secret.store(w.secret, Ordering::Relaxed);
                    if !joined_logged {
                        logf!("joined room {} as 10.77.0.{}", n.room, w.vip);
                        joined_logged = true;
                    }
                    n.set_peers(w.peers);
                }
            }
            PEERS if from_relay => {
                if let Some(list) = dec_peers(&pkt[1..]) {
                    n.set_peers(list);
                }
            }
            ERROR if from_relay => {
                let msg = String::from_utf8_lossy(&pkt[1..]).to_string();
                logf!("relay says: {msg}");
                if msg.starts_with("rejoin") {
                    n.my_vip.store(0, Ordering::Relaxed);
                }
            }
            DATA_IN if from_relay => {
                if let Some((src_vip, sp, dp, payload)) = dec_game(&pkt[1..]) {
                    n.deliver(src_vip, sp, dp, payload);
                }
            }
            PUNCH | PUNCH_ACK => {
                if let Some((s, src_vip, dst_vip)) = dec_punch(pkt) {
                    let me = n.my_vip.load(Ordering::Relaxed);
                    if s != secret || dst_vip != me || me == 0 {
                        continue;
                    }
                    if pkt[0] == PUNCH {
                        n.send_raw(&enc_punch(PUNCH_ACK, secret, me, src_vip), from);
                    } else {
                        n.mark_direct(src_vip, from);
                    }
                }
            }
            DIRECT => {
                if pkt.len() > 5 && u32::from_be_bytes([pkt[1], pkt[2], pkt[3], pkt[4]]) == secret {
                    if let Some((src_vip, sp, dp, payload)) = dec_game(&pkt[5..]) {
                        n.mark_direct(src_vip, from);
                        n.deliver(src_vip, sp, dp, payload);
                    }
                }
            }
            _ => {}
        }
    }
}

fn local_port(s: &UdpSocket) -> u16 {
    s.local_addr().map(|a| a.port()).unwrap_or(0)
}

fn sock_name(s: Socket) -> Option<SockAddrIn> {
    let mut sa = SockAddrIn { family: 0, port: 0, addr: [0; 4], zero: [0; 8] };
    let mut len = std::mem::size_of::<SockAddrIn>() as i32;
    let f: NameFn = match ORIG_GETSOCKNAME.load(Ordering::Relaxed) {
        0 => getsockname,
        p => unsafe { std::mem::transmute::<usize, NameFn>(p) },
    };
    if unsafe { f(s, &mut sa, &mut len) } == 0 { Some(sa) } else { None }
}

fn sock_port(s: Socket) -> u16 {
    sock_name(s).map(|a| u16::from_be(a.port)).unwrap_or(0)
}

fn fmt_sa(a: &SockAddrIn) -> String {
    format!("{}.{}.{}.{}:{}", a.addr[0], a.addr[1], a.addr[2], a.addr[3], u16::from_be(a.port))
}

/// The game is told about a loopback address (a connection or packet that came through
/// the tunnel, or our own machine): rewrite it to the matching virtual address.
unsafe fn rewrite_peer(a: *mut SockAddrIn, len: *const i32) {
    if a.is_null() || (!len.is_null() && *len < 16) || (*a).family != AF_INET || (*a).addr != LOOPBACK {
        return;
    }
    let port = u16::from_be((*a).port);
    let me = my_vip();
    if me == 0 {
        return;
    }
    let mapped = stream::get().and_then(|s| {
        s.incoming.lock().unwrap().get(&port).copied().or_else(|| s.outgoing.lock().unwrap().get(&port).copied())
    });
    let mapped = mapped.or_else(|| match NET.get() {
        Some(Some(n)) => n.inj_by_port.lock().unwrap().get(&port).copied(),
        _ => None,
    });
    match mapped {
        Some((vip, rport)) => {
            (*a).addr = vaddr(vip);
            (*a).port = rport.to_be();
        }
        None => (*a).addr = vaddr(me),
    }
}

// ---------------------------------------------------------------- hooks

unsafe extern "system" fn hook_sendto(s: Socket, buf: *const u8, len: i32, flags: i32, to: *const SockAddrIn, tolen: i32) -> i32 {
    let orig: SendToFn = std::mem::transmute(ORIG_SENDTO.load(Ordering::Relaxed));
    if !to.is_null() && tolen >= 16 && (*to).family == AF_INET && len >= 0 {
        let dst = *to;
        let dst_port = u16::from_be(dst.port);
        if verbose() {
            logf!("sendto {} len {} from :{}", fmt_sa(&dst), len, sock_port(s));
        }
        if let Some(n) = net() {
            let payload = std::slice::from_raw_parts(buf, len as usize);
            if let Some(v) = vip_of(dst.addr) {
                if v == n.my_vip.load(Ordering::Relaxed) {
                    let mut lo = dst;
                    lo.addr = LOOPBACK;
                    return orig(s, buf, len, flags, &lo, 16);
                }
                n.send_game(v, sock_port(s), dst_port, payload);
                return len;
            }
            if is_broadcast(dst.addr) {
                n.broadcast_game(sock_port(s), dst_port, payload);
                if LAN.load(Ordering::Relaxed) == 0 {
                    return len;
                }
                // fall through: keep real-LAN broadcasts working as well
            }
        }
    }
    orig(s, buf, len, flags, to, tolen)
}

unsafe extern "system" fn hook_recvfrom(s: Socket, buf: *mut u8, len: i32, flags: i32, from: *mut SockAddrIn, fromlen: *mut i32) -> i32 {
    let orig: RecvFromFn = std::mem::transmute(ORIG_RECVFROM.load(Ordering::Relaxed));
    let r = orig(s, buf, len, flags, from, fromlen);
    if r >= 0 && !from.is_null() && !fromlen.is_null() {
        rewrite_peer(from, fromlen);
        if verbose() && r > 0 {
            logf!("recvfrom {} len {} on :{}", fmt_sa(&*from), r, sock_port(s));
        }
    }
    r
}

unsafe extern "system" fn hook_bind(s: Socket, name: *const SockAddrIn, namelen: i32) -> i32 {
    let orig: BindFn = std::mem::transmute(ORIG_BIND.load(Ordering::Relaxed));
    if !name.is_null() && namelen >= 16 && (*name).family == AF_INET {
        let mut sa = *name;
        let _ = net(); // start the tunnel as soon as the game opens its network
        // Packets and connections from the tunnel arrive on loopback, so the game must
        // listen on all addresses.
        if sa.addr != [0, 0, 0, 0] && sa.addr != LOOPBACK {
            sa.addr = [0, 0, 0, 0];
        }
        let r = orig(s, &sa, 16);
        logf!("dplay bind {} -> {}", fmt_sa(&*name), if r == 0 { "ok".to_string() } else { "failed".to_string() });
        return r;
    }
    orig(s, name, namelen)
}

unsafe extern "system" fn hook_connect(s: Socket, name: *const SockAddrIn, namelen: i32) -> i32 {
    let orig: ConnectFn = std::mem::transmute(ORIG_CONNECT.load(Ordering::Relaxed));
    if !name.is_null() && namelen >= 16 && (*name).family == AF_INET {
        let dst = *name;
        if let (Some(v), Some(n)) = (vip_of(dst.addr), net()) {
            let port = u16::from_be(dst.port);
            let mut lo = dst;
            lo.addr = LOOPBACK;
            if v != n.my_vip.load(Ordering::Relaxed) {
                match stream::get().and_then(|st| st.connect(v, port)) {
                    Some(lport) => lo.port = lport.to_be(),
                    None => {
                        logf!("could not set up a connection to {}", fmt_sa(&dst));
                        return orig(s, name, namelen);
                    }
                }
            }
            if verbose() {
                logf!("connect {} (via {})", fmt_sa(&dst), fmt_sa(&lo));
            }
            return orig(s, &lo, 16);
        }
        if verbose() {
            logf!("connect {}", fmt_sa(&dst));
        }
    }
    orig(s, name, namelen)
}

unsafe extern "system" fn hook_accept(s: Socket, addr: *mut SockAddrIn, addrlen: *mut i32) -> Socket {
    let orig: AcceptFn = std::mem::transmute(ORIG_ACCEPT.load(Ordering::Relaxed));
    let r = orig(s, addr, addrlen);
    if r != usize::MAX && !addr.is_null() {
        rewrite_peer(addr, addrlen);
        if verbose() {
            logf!("accept on :{} from {}", sock_port(s), fmt_sa(&*addr));
        }
    }
    r
}

unsafe extern "system" fn hook_getpeername(s: Socket, addr: *mut SockAddrIn, addrlen: *mut i32) -> i32 {
    let orig: NameFn = std::mem::transmute(ORIG_GETPEERNAME.load(Ordering::Relaxed));
    let r = orig(s, addr, addrlen);
    if r == 0 {
        rewrite_peer(addr, addrlen);
    }
    r
}

unsafe extern "system" fn hook_getsockname(s: Socket, addr: *mut SockAddrIn, addrlen: *mut i32) -> i32 {
    let orig: NameFn = std::mem::transmute(ORIG_GETSOCKNAME.load(Ordering::Relaxed));
    let r = orig(s, addr, addrlen);
    if r == 0 && !addr.is_null() && (*addr).family == AF_INET && (*addr).addr == LOOPBACK {
        let me = my_vip();
        if me != 0 {
            (*addr).addr = vaddr(me);
        }
    }
    r
}

/// DirectPlay asks for this machine's address (gethostbyname(gethostname())): answer
/// with our virtual address.
unsafe extern "system" fn hook_gethostbyname(name: *const u8) -> *mut HostEnt {
    let orig: GetHostByNameFn = std::mem::transmute(ORIG_GETHOSTBYNAME.load(Ordering::Relaxed));
    let h = orig(name);
    let local = name.is_null() || {
        let mut me = [0u8; 256];
        gethostname(me.as_mut_ptr(), 255) == 0
            && std::ffi::CStr::from_ptr(name as *const i8).to_bytes().eq_ignore_ascii_case(std::ffi::CStr::from_ptr(me.as_ptr() as *const i8).to_bytes())
    };
    if local && !h.is_null() && (*h).length == 4 && !(*h).addr_list.is_null() && !(*(*h).addr_list).is_null() {
        if let Some(n) = net() {
            let vip = n.my_vip.load(Ordering::Relaxed);
            if vip != 0 {
                std::ptr::copy_nonoverlapping(vaddr(vip).as_ptr(), *(*h).addr_list, 4);
                *(*h).addr_list.add(1) = std::ptr::null_mut();
                if verbose() {
                    logf!("told DirectPlay this machine is 10.77.0.{vip}");
                }
            }
        }
    }
    h
}

// ---------------------------------------------------------------- IAT patching

unsafe fn patch_iat(module: *mut u8, target: usize, hook: usize) -> usize {
    if module.is_null() || target == 0 {
        return 0;
    }
    let e_lfanew = *(module.add(0x3c) as *const i32) as usize;
    let opt = module.add(e_lfanew + 24);
    let import_rva = *(opt.add(96 + 8) as *const u32) as usize;
    if import_rva == 0 {
        return 0;
    }
    let mut count = 0;
    let mut desc = module.add(import_rva) as *const u32;
    loop {
        let name_rva = *desc.add(3);
        let first_thunk = *desc.add(4) as usize;
        if name_rva == 0 {
            break;
        }
        let mut slot = module.add(first_thunk) as *mut usize;
        while *slot != 0 {
            if *slot == target {
                let mut old = 0u32;
                VirtualProtect(slot as *mut c_void, 4, 0x04 /*PAGE_READWRITE*/, &mut old);
                *slot = hook;
                VirtualProtect(slot as *mut c_void, 4, old, &mut old);
                count += 1;
            }
            slot = slot.add(1);
        }
        desc = desc.add(5);
    }
    count
}

static WS_HOOKS: OnceLock<Vec<(&'static str, &'static AtomicUsize, usize)>> = OnceLock::new();

fn ws_hooks() -> &'static Vec<(&'static str, &'static AtomicUsize, usize)> {
    WS_HOOKS.get_or_init(|| unsafe {
        let ws2 = LoadLibraryA(b"ws2_32.dll\0".as_ptr());
        let list: Vec<(&'static str, &'static AtomicUsize, usize)> = vec![
            ("sendto", &ORIG_SENDTO, hook_sendto as *const () as usize),
            ("recvfrom", &ORIG_RECVFROM, hook_recvfrom as *const () as usize),
            ("bind", &ORIG_BIND, hook_bind as *const () as usize),
            ("connect", &ORIG_CONNECT, hook_connect as *const () as usize),
            ("accept", &ORIG_ACCEPT, hook_accept as *const () as usize),
            ("getpeername", &ORIG_GETPEERNAME, hook_getpeername as *const () as usize),
            ("getsockname", &ORIG_GETSOCKNAME, hook_getsockname as *const () as usize),
            ("gethostbyname", &ORIG_GETHOSTBYNAME, hook_gethostbyname as *const () as usize),
        ];
        for (name, orig, _) in &list {
            let c = format!("{name}\0");
            orig.store(GetProcAddress(ws2, c.as_ptr()) as usize, Ordering::Relaxed);
        }
        list
    })
}

static DPWSOCK_HOOKED: AtomicUsize = AtomicUsize::new(0);

/// Patch DirectPlay's TCP/IP service provider, once it is loaded.
fn hook_dpwsockx() {
    let m = unsafe { GetModuleHandleA(b"dpwsockx.dll\0".as_ptr()) } as usize;
    if m == 0 || DPWSOCK_HOOKED.swap(m, Ordering::SeqCst) == m {
        return;
    }
    let mut total = 0;
    for (_, orig, hook) in ws_hooks() {
        total += unsafe { patch_iat(m as *mut u8, orig.load(Ordering::Relaxed), *hook) };
    }
    logf!("hooked DirectPlay TCP/IP (dpwsockx.dll): {total} Winsock imports");
    let _ = net();
}

unsafe extern "system" fn hook_loadlibrarya(name: *const u8) -> *mut c_void {
    let orig: LoadLibraryAFn = std::mem::transmute(ORIG_LOADLIBRARYA.load(Ordering::Relaxed));
    let h = orig(name);
    if !h.is_null() {
        hook_dpwsockx();
    }
    h
}

unsafe extern "system" fn hook_loadlibraryw(name: *const u16) -> *mut c_void {
    let orig: LoadLibraryWFn = std::mem::transmute(ORIG_LOADLIBRARYW.load(Ordering::Relaxed));
    let h = orig(name);
    if !h.is_null() {
        hook_dpwsockx();
    }
    h
}

/// dplayx.dll loads the service provider with LoadLibrary: catch that moment.
unsafe fn install_hooks() {
    let k32 = GetModuleHandleA(b"kernel32.dll\0".as_ptr());
    let kb = GetModuleHandleA(b"kernelbase.dll\0".as_ptr());
    ORIG_LOADLIBRARYA.store(GetProcAddress(k32, b"LoadLibraryA\0".as_ptr()) as usize, Ordering::Relaxed);
    ORIG_LOADLIBRARYW.store(GetProcAddress(k32, b"LoadLibraryW\0".as_ptr()) as usize, Ordering::Relaxed);
    let dplayx = GetModuleHandleA(b"dplayx.dll\0".as_ptr()) as *mut u8;
    if dplayx.is_null() {
        log("dplayx.dll is not loaded; is DirectPlay installed? (Windows Features > Legacy Components > DirectPlay)");
        return;
    }
    let mut n = 0;
    for (lib, name, hook) in [
        (k32, &b"LoadLibraryA\0"[..], hook_loadlibrarya as *const () as usize),
        (k32, &b"LoadLibraryW\0"[..], hook_loadlibraryw as *const () as usize),
        (kb, &b"LoadLibraryA\0"[..], hook_loadlibrarya as *const () as usize),
        (kb, &b"LoadLibraryW\0"[..], hook_loadlibraryw as *const () as usize),
    ] {
        if !lib.is_null() {
            n += patch_iat(dplayx, GetProcAddress(lib, name.as_ptr()) as usize, hook);
        }
    }
    logf!("watching dplayx.dll for the TCP/IP provider ({n} slot(s))");
    hook_dpwsockx();
}

// ---------------------------------------------------------------- testing aid
// The game runs only once per PC (a named mutex). M1ONLINE_TEST_MULTI=1 gives each copy
// its own mutex name, so two players can be tested on one machine.

type CreateMutexAFn = unsafe extern "system" fn(*mut c_void, i32, *const u8) -> *mut c_void;
static ORIG_CREATEMUTEXA: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn hook_createmutexa(attr: *mut c_void, owner: i32, name: *const u8) -> *mut c_void {
    let orig: CreateMutexAFn = std::mem::transmute(ORIG_CREATEMUTEXA.load(Ordering::Relaxed));
    if name.is_null() {
        return orig(attr, owner, name);
    }
    let mut n = std::ffi::CStr::from_ptr(name as *const i8).to_bytes().to_vec();
    n.extend_from_slice(format!("-{}\0", std::process::id()).as_bytes());
    orig(attr, owner, n.as_ptr())
}

unsafe fn allow_second_copy() {
    let k32 = GetModuleHandleA(b"kernel32.dll\0".as_ptr());
    let exe = GetModuleHandleA(std::ptr::null()) as *mut u8;
    let mut n = 0;
    for lib in [k32, GetModuleHandleA(b"kernelbase.dll\0".as_ptr())] {
        if lib.is_null() {
            continue;
        }
        let f = GetProcAddress(lib, b"CreateMutexA\0".as_ptr()) as usize;
        if ORIG_CREATEMUTEXA.load(Ordering::Relaxed) == 0 {
            ORIG_CREATEMUTEXA.store(f, Ordering::Relaxed);
        }
        n += patch_iat(exe, f, hook_createmutexa as *const () as usize);
    }
    logf!("test mode: more than one copy of the game allowed ({n})");
}

// ---------------------------------------------------------------- entry points

static INSTALLED: AtomicU8 = AtomicU8::new(0);

fn init(module: *mut c_void) {
    if INSTALLED.swap(1, Ordering::SeqCst) != 0 {
        return;
    }
    #[cfg(target_arch = "x86")]
    proxy::init();
    unsafe {
        DisableThreadLibraryCalls(module);
        let mut h = std::ptr::null_mut();
        GetModuleHandleExA(0x1 /*PIN*/ | 0x4 /*FROM_ADDRESS*/, init as *const u8, &mut h);
    }
    let exe = std::env::current_exe().ok().and_then(|p| p.file_name().map(|f| f.to_string_lossy().to_lowercase())).unwrap_or_default();
    if !exe.starts_with("majesty") && std::env::var("M1ONLINE_ANY_EXE").is_err() {
        return; // some other program in this folder (the SDK tools): just be version.dll
    }
    logf!("m1online {} loaded into {exe}", env!("CARGO_PKG_VERSION"));
    unsafe { install_hooks() };
    let cfg = load_config();
    if cfg.enabled {
        unsafe { menu::install(&cfg.room) };
    }
    if cfg.borderless {
        unsafe { display::install(&[b""]) };
    }
    if std::env::var("M1ONLINE_TEST_MULTI").map(|v| v == "1").unwrap_or(false) {
        unsafe { allow_second_copy() };
    }
    update::start();
}

#[no_mangle]
pub extern "system" fn DllMain(module: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    if reason == 1 {
        init(module);
    }
    1
}

/// For tests: hook a module's Winsock imports the way dpwsockx.dll's are.
#[no_mangle]
pub unsafe extern "system" fn m1o_hook_module(module: *mut u8) -> u32 {
    let mut total = 0;
    for (_, orig, hook) in ws_hooks() {
        total += patch_iat(module, orig.load(Ordering::Relaxed), *hook);
    }
    let _ = net();
    total as u32
}
