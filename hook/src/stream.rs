//! TCP connections carried over the UDP tunnel.
//!
//! Majesty uses DirectPlay, which talks to other players over TCP as well as UDP. The
//! game's TCP sockets stay real sockets on loopback: when the game connects to another
//! player's virtual address, the hook points that connect at a local listener of ours,
//! and the bytes travel as numbered segments over the same hole-punched UDP path as the
//! game's datagrams. On the other side the hook opens a real loopback connection to the
//! game's listening port and copies the bytes into it. Lost segments are sent again,
//! out-of-order segments are held back, so both games see an ordinary TCP stream.
//!
//! Stream packets (inside a tunnel datagram with ports 0 -> 0):
//!   kind u8, dir u8 (0 = from the side that opened, 1 = from the side that accepted), id u32
//!   OPEN    src port u16, dst port u16
//!   OPEN_OK
//!   DATA    seq u32, bytes
//!   ACK     next expected seq u32
//!   FIN     seq u32 (end of stream)
//!   RST

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};


const OPEN: u8 = 1;
const OPEN_OK: u8 = 2;
const DATA: u8 = 3;
const ACK: u8 = 4;
const FIN: u8 = 5;
const RST: u8 = 6;

/// Bytes per segment: fits a 1280-byte path with our headers to spare.
pub const SEG: usize = 1100;
/// Bytes in flight per connection.
const WINDOW: u32 = 128 * 1024;
const MAX_TRIES: u32 = 30;

/// (peer vip, id, we opened it)
type Key = (u8, u32, bool);

struct Seg {
    seq: u32,
    data: Vec<u8>,
    sent: Instant,
    tries: u32,
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum St {
    Opening,
    Open,
}

struct Conn {
    st: St,
    src_port: u16,
    dst_port: u16,
    opened_at: Instant,
    last_open_sent: Instant,
    // sending
    snd_next: u32,
    unacked: VecDeque<Seg>,
    pending: VecDeque<u8>,
    fin_wanted: bool,
    fin_seq: Option<u32>,
    fin_sent: Option<Instant>,
    fin_tries: u32,
    fin_acked: bool,
    srtt: Option<f32>,
    rto: Duration,
    // receiving
    rcv_next: u32,
    ooo: BTreeMap<u32, Vec<u8>>,
    peer_fin: Option<u32>,
    delivered_fin: bool,
    writer: Sender<Option<Vec<u8>>>,
    last_rx: Instant,
}

pub struct Streams {
    conns: Mutex<HashMap<Key, Conn>>,
    next_id: Mutex<u32>,
    /// loopback port of a connection we made into the game -> (remote vip, remote port);
    /// the game sees that port as the other end of an accepted connection.
    pub incoming: Mutex<HashMap<u16, (u8, u16)>>,
    /// loopback port of a listener the game was pointed at -> (remote vip, remote port);
    /// the game sees that port as the other end of its own connect.
    pub outgoing: Mutex<HashMap<u16, (u8, u16)>>,
    send: fn(u8, &[u8]),
}

static STREAMS: OnceLock<Streams> = OnceLock::new();

pub fn init(send: fn(u8, &[u8])) -> &'static Streams {
    STREAMS.get_or_init(|| Streams {
        conns: Mutex::new(HashMap::new()),
        next_id: Mutex::new(crate::signal::random_u64() as u32),
        incoming: Mutex::new(HashMap::new()),
        outgoing: Mutex::new(HashMap::new()),
        send,
    })
}

pub fn get() -> Option<&'static Streams> {
    STREAMS.get()
}

fn hdr(kind: u8, key: &Key) -> Vec<u8> {
    let mut v = Vec::with_capacity(16);
    v.push(kind);
    v.push(if key.2 { 0 } else { 1 });
    v.extend_from_slice(&key.1.to_be_bytes());
    v
}

fn new_conn(st: St, src_port: u16, dst_port: u16, writer: Sender<Option<Vec<u8>>>) -> Conn {
    Conn {
        st,
        src_port,
        dst_port,
        opened_at: Instant::now(),
        last_open_sent: Instant::now() - Duration::from_secs(10),
        snd_next: 0,
        unacked: VecDeque::new(),
        pending: VecDeque::new(),
        fin_wanted: false,
        fin_seq: None,
        fin_sent: None,
        fin_tries: 0,
        fin_acked: false,
        srtt: None,
        rto: Duration::from_millis(300),
        rcv_next: 0,
        ooo: BTreeMap::new(),
        peer_fin: None,
        delivered_fin: false,
        writer,
        last_rx: Instant::now(),
    }
}

/// Copies what the writer channel gets into the local socket.
fn writer_thread(mut s: TcpStream, rx: std::sync::mpsc::Receiver<Option<Vec<u8>>>) {
    while let Ok(m) = rx.recv() {
        match m {
            Some(b) => {
                if s.write_all(&b).is_err() {
                    break;
                }
            }
            None => {
                let _ = s.shutdown(Shutdown::Write);
                break;
            }
        }
    }
}

impl Streams {
    fn emit(&self, vip: u8, pkt: &[u8]) {
        (self.send)(vip, pkt)
    }

    /// The game wants to connect to `vip:port`. Returns the loopback port to point it at.
    pub fn connect(&'static self, vip: u8, port: u16) -> Option<u16> {
        let l = TcpListener::bind("127.0.0.1:0").ok()?;
        let lport = l.local_addr().ok()?.port();
        self.outgoing.lock().unwrap().insert(lport, (vip, port));
        std::thread::spawn(move || {
            let _ = l.set_nonblocking(true);
            let t = Instant::now();
            let s = loop {
                match l.accept() {
                    Ok((s, _)) => break Some(s),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && t.elapsed() < Duration::from_secs(20) => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(_) => break None,
                }
            };
            drop(l);
            let s = match s {
                Some(s) => s,
                None => {
                    self.outgoing.lock().unwrap().remove(&lport);
                    return;
                }
            };
            let _ = s.set_nonblocking(false);
            let _ = s.set_nodelay(true);
            let src_port = match s.peer_addr() {
                Ok(SocketAddr::V4(a)) => a.port(),
                _ => 0,
            };
            let id = {
                let mut n = self.next_id.lock().unwrap();
                *n = n.wrapping_add(1);
                *n
            };
            let key: Key = (vip, id, true);
            let (tx, rx) = channel();
            let w = match s.try_clone() {
                Ok(w) => w,
                Err(_) => return,
            };
            if crate::verbose() {
                crate::logf!("tcp out: game :{src_port} -> 10.77.0.{vip}:{port} (stream {id:08x})");
            }
            self.conns.lock().unwrap().insert(key, new_conn(St::Opening, src_port, port, tx));
            self.send_open(&key);
            std::thread::spawn(move || writer_thread(w, rx));
            self.reader(key, s, lport, true);
        });
        Some(lport)
    }

    fn send_open(&self, key: &Key) {
        let pkt = {
            let mut conns = self.conns.lock().unwrap();
            let c = match conns.get_mut(key) {
                Some(c) => c,
                None => return,
            };
            c.last_open_sent = Instant::now();
            let mut p = hdr(OPEN, key);
            p.extend_from_slice(&c.src_port.to_be_bytes());
            p.extend_from_slice(&c.dst_port.to_be_bytes());
            p
        };
        self.emit(key.0, &pkt);
    }

    /// Reads from the local socket and sends it on.
    fn reader(&'static self, key: Key, mut s: TcpStream, map_port: u16, outgoing: bool) {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            // Don't read more than the window can take: lets TCP push back on the game.
            loop {
                let full = match self.conns.lock().unwrap().get(&key) {
                    Some(c) => c.pending.len() > WINDOW as usize,
                    None => return self.forget(map_port, outgoing),
                };
                if !full {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            match s.read(&mut buf) {
                Ok(0) => {
                    if let Some(c) = self.conns.lock().unwrap().get_mut(&key) {
                        c.fin_wanted = true;
                    }
                    self.pump(&key);
                    break;
                }
                Ok(n) => {
                    if let Some(c) = self.conns.lock().unwrap().get_mut(&key) {
                        c.pending.extend(&buf[..n]);
                    } else {
                        break;
                    }
                    self.pump(&key);
                }
                Err(_) => {
                    self.reset(&key, true);
                    break;
                }
            }
        }
        // Keep the port mapping while the connection lives, for getpeername.
        while self.conns.lock().unwrap().contains_key(&key) {
            std::thread::sleep(Duration::from_millis(200));
        }
        self.forget(map_port, outgoing);
    }

    fn forget(&self, port: u16, outgoing: bool) {
        // Leave it a moment: the game may still ask who the other end was.
        std::thread::sleep(Duration::from_secs(2));
        if outgoing {
            self.outgoing.lock().unwrap().remove(&port);
        } else {
            self.incoming.lock().unwrap().remove(&port);
        }
    }

    /// Send what the window allows.
    fn pump(&self, key: &Key) {
        let mut out = Vec::new();
        {
            let mut conns = self.conns.lock().unwrap();
            let c = match conns.get_mut(key) {
                Some(c) => c,
                None => return,
            };
            if c.st != St::Open {
                return;
            }
            loop {
                let in_flight = c.unacked.iter().map(|s| s.data.len() as u32).sum::<u32>();
                if c.pending.is_empty() || in_flight >= WINDOW {
                    break;
                }
                let n = c.pending.len().min(SEG);
                let data: Vec<u8> = c.pending.drain(..n).collect();
                let seq = c.snd_next;
                c.snd_next = c.snd_next.wrapping_add(n as u32);
                let mut p = hdr(DATA, key);
                p.extend_from_slice(&seq.to_be_bytes());
                p.extend_from_slice(&data);
                out.push(p);
                c.unacked.push_back(Seg { seq, data, sent: Instant::now(), tries: 1 });
            }
            if c.fin_wanted && c.pending.is_empty() && c.fin_seq.is_none() {
                c.fin_seq = Some(c.snd_next);
            }
            if let (Some(seq), None) = (c.fin_seq, c.fin_sent) {
                let mut p = hdr(FIN, key);
                p.extend_from_slice(&seq.to_be_bytes());
                out.push(p);
                c.fin_sent = Some(Instant::now());
                c.fin_tries = 1;
            }
        }
        for p in out {
            self.emit(key.0, &p);
        }
    }

    fn reset(&self, key: &Key, tell: bool) {
        if let Some(c) = self.conns.lock().unwrap().remove(key) {
            let _ = c.writer.send(None);
            if crate::verbose() {
                crate::logf!("stream {:08x} with 10.77.0.{} reset", key.1, key.0);
            }
        }
        if tell {
            self.emit(key.0, &hdr(RST, key));
        }
    }

    /// A stream packet from `vip`.
    pub fn on_packet(&'static self, vip: u8, p: &[u8]) {
        if p.len() < 6 {
            return;
        }
        let kind = p[0];
        let from_opener = p[1] == 0;
        let id = u32::from_be_bytes([p[2], p[3], p[4], p[5]]);
        // Their opener flag is the opposite of ours.
        let key: Key = (vip, id, !from_opener);
        let body = &p[6..];
        match kind {
            OPEN if from_opener && body.len() >= 4 => {
                let src_port = u16::from_be_bytes([body[0], body[1]]);
                let dst_port = u16::from_be_bytes([body[2], body[3]]);
                if self.conns.lock().unwrap().contains_key(&key) {
                    // Our OPEN_OK got lost, or we're still connecting.
                    let open = self.conns.lock().unwrap().get(&key).map(|c| c.st == St::Open).unwrap_or(false);
                    if open {
                        self.emit(vip, &hdr(OPEN_OK, &key));
                    }
                    return;
                }
                let (tx, rx) = channel();
                self.conns.lock().unwrap().insert(key, new_conn(St::Opening, src_port, dst_port, tx));
                std::thread::spawn(move || self.accept_into_game(key, src_port, dst_port, rx));
            }
            OPEN_OK if !from_opener => {
                let ok = {
                    let mut conns = self.conns.lock().unwrap();
                    match conns.get_mut(&key) {
                        Some(c) if c.st == St::Opening => {
                            c.st = St::Open;
                            c.last_rx = Instant::now();
                            true
                        }
                        _ => false,
                    }
                };
                if ok {
                    self.pump(&key);
                }
            }
            DATA if body.len() >= 4 => {
                let seq = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let data = &body[4..];
                let ack = {
                    let mut conns = self.conns.lock().unwrap();
                    let c = match conns.get_mut(&key) {
                        Some(c) => c,
                        None => {
                            drop(conns);
                            self.emit(vip, &hdr(RST, &key));
                            return;
                        }
                    };
                    c.last_rx = Instant::now();
                    if c.st == St::Opening && !key.2 {
                        // still connecting into the game; the writer queues it
                    }
                    let off = seq.wrapping_sub(c.rcv_next) as i32;
                    if off == 0 {
                        let _ = c.writer.send(Some(data.to_vec()));
                        c.rcv_next = c.rcv_next.wrapping_add(data.len() as u32);
                        while let Some(d) = c.ooo.remove(&c.rcv_next) {
                            c.rcv_next = c.rcv_next.wrapping_add(d.len() as u32);
                            let _ = c.writer.send(Some(d));
                        }
                    } else if off > 0 && (off as u32) < 4 * WINDOW {
                        c.ooo.entry(seq).or_insert_with(|| data.to_vec());
                    }
                    if let Some(f) = c.peer_fin {
                        if f == c.rcv_next && !c.delivered_fin {
                            c.delivered_fin = true;
                            let _ = c.writer.send(None);
                        }
                    }
                    c.rcv_next
                };
                let mut a = hdr(ACK, &key);
                a.extend_from_slice(&ack.to_be_bytes());
                self.emit(vip, &a);
            }
            ACK if body.len() >= 4 => {
                let ack = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let done = {
                    let mut conns = self.conns.lock().unwrap();
                    let c = match conns.get_mut(&key) {
                        Some(c) => c,
                        None => return,
                    };
                    c.last_rx = Instant::now();
                    if c.st == St::Opening && key.2 {
                        c.st = St::Open; // OPEN_OK was lost but data is flowing
                    }
                    while let Some(s) = c.unacked.front() {
                        let end = s.seq.wrapping_add(s.data.len() as u32);
                        if (ack.wrapping_sub(end) as i32) >= 0 {
                            if s.tries == 1 {
                                let r = s.sent.elapsed().as_secs_f32();
                                let srtt = c.srtt.map(|x| x * 0.875 + r * 0.125).unwrap_or(r);
                                c.srtt = Some(srtt);
                                c.rto = Duration::from_secs_f32((srtt * 2.5).clamp(0.15, 3.0));
                            }
                            c.unacked.pop_front();
                        } else {
                            break;
                        }
                    }
                    if let Some(f) = c.fin_seq {
                        if ack == f.wrapping_add(1) {
                            c.fin_acked = true;
                        }
                    }
                    c.fin_acked && c.delivered_fin
                };
                if done {
                    self.close_done(&key);
                } else {
                    self.pump(&key);
                }
            }
            FIN if body.len() >= 4 => {
                let seq = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let (ack, done) = {
                    let mut conns = self.conns.lock().unwrap();
                    let c = match conns.get_mut(&key) {
                        Some(c) => c,
                        None => {
                            // Already gone: acknowledge so the other side can finish.
                            drop(conns);
                            let mut a = hdr(ACK, &key);
                            a.extend_from_slice(&seq.wrapping_add(1).to_be_bytes());
                            self.emit(vip, &a);
                            return;
                        }
                    };
                    c.last_rx = Instant::now();
                    c.peer_fin = Some(seq);
                    if seq == c.rcv_next && !c.delivered_fin {
                        c.delivered_fin = true;
                        let _ = c.writer.send(None);
                    }
                    let ack = if c.delivered_fin { seq.wrapping_add(1) } else { c.rcv_next };
                    (ack, c.fin_acked && c.delivered_fin)
                };
                let mut a = hdr(ACK, &key);
                a.extend_from_slice(&ack.to_be_bytes());
                self.emit(vip, &a);
                if done {
                    self.close_done(&key);
                }
            }
            RST => self.reset(&key, false),
            _ => {}
        }
    }

    fn close_done(&self, key: &Key) {
        // Linger a little so a late FIN from the other side still gets its ACK.
        if let Some(c) = self.conns.lock().unwrap().remove(key) {
            let _ = c.writer.send(None);
            if crate::verbose() {
                crate::logf!("stream {:08x} with 10.77.0.{} closed", key.1, key.0);
            }
        }
    }

    /// Someone connected to our game: open a real connection to the game's port.
    fn accept_into_game(&'static self, key: Key, src_port: u16, dst_port: u16, rx: std::sync::mpsc::Receiver<Option<Vec<u8>>>) {
        use socket2::{Domain, Protocol, SockAddr, Socket, Type};
        let fail = |why: String| {
            crate::logf!("10.77.0.{} could not reach our port {}: {}", key.0, dst_port, why);
            self.reset(&key, true);
        };
        let sock = match Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)) {
            Ok(s) => s,
            Err(e) => return fail(e.to_string()),
        };
        if let Err(e) = sock.bind(&SockAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))) {
            return fail(e.to_string());
        }
        let lport = sock.local_addr().ok().and_then(|a| a.as_socket_ipv4()).map(|a| a.port()).unwrap_or(0);
        // Register before connecting, so the game's accept() already sees who this is.
        self.incoming.lock().unwrap().insert(lport, (key.0, src_port));
        let target = SockAddr::from(SocketAddrV4::new(Ipv4Addr::LOCALHOST, dst_port));
        if let Err(e) = sock.connect_timeout(&target, Duration::from_secs(3)) {
            self.incoming.lock().unwrap().remove(&lport);
            return fail(e.to_string());
        }
        let s: TcpStream = sock.into();
        let _ = s.set_nodelay(true);
        if crate::verbose() {
            crate::logf!("tcp in: 10.77.0.{}:{} -> game :{} (stream {:08x}, via :{lport})", key.0, src_port, dst_port, key.1);
        }
        let w = match s.try_clone() {
            Ok(w) => w,
            Err(e) => return fail(e.to_string()),
        };
        {
            let mut conns = self.conns.lock().unwrap();
            match conns.get_mut(&key) {
                Some(c) => c.st = St::Open,
                None => return,
            }
        }
        std::thread::spawn(move || writer_thread(w, rx));
        self.emit(key.0, &hdr(OPEN_OK, &key));
        self.pump(&key);
        self.reader(key, s, lport, false);
    }

    /// Retransmissions and timeouts. Call often (every ~20 ms).
    pub fn tick(&'static self) {
        let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut dead: Vec<Key> = Vec::new();
        let mut reopen: Vec<Key> = Vec::new();
        {
            let mut conns = self.conns.lock().unwrap();
            for (key, c) in conns.iter_mut() {
                if c.st == St::Opening {
                    if key.2 {
                        if c.opened_at.elapsed() > Duration::from_secs(15) {
                            dead.push(*key);
                        } else if c.last_open_sent.elapsed() > Duration::from_millis(500) {
                            reopen.push(*key);
                        }
                    } else if c.opened_at.elapsed() > Duration::from_secs(15) {
                        dead.push(*key);
                    }
                    continue;
                }
                let rto = c.rto;
                let mut give_up = false;
                for s in c.unacked.iter_mut() {
                    if s.sent.elapsed() >= rto * s.tries.min(6) {
                        if s.tries >= MAX_TRIES {
                            give_up = true;
                            break;
                        }
                        s.tries += 1;
                        s.sent = Instant::now();
                        let mut p = hdr(DATA, key);
                        p.extend_from_slice(&s.seq.to_be_bytes());
                        p.extend_from_slice(&s.data);
                        out.push((key.0, p));
                    }
                }
                if let (Some(seq), Some(sent)) = (c.fin_seq, c.fin_sent) {
                    if !c.fin_acked && sent.elapsed() >= rto * c.fin_tries.min(6) {
                        if c.fin_tries >= MAX_TRIES {
                            give_up = true;
                        } else {
                            c.fin_tries += 1;
                            c.fin_sent = Some(Instant::now());
                            let mut p = hdr(FIN, key);
                            p.extend_from_slice(&seq.to_be_bytes());
                            out.push((key.0, p));
                        }
                    }
                }
                if give_up || c.last_rx.elapsed() > Duration::from_secs(120) {
                    dead.push(*key);
                }
            }
        }
        for (v, p) in out {
            self.emit(v, &p);
        }
        for k in reopen {
            self.send_open(&k);
        }
        for k in dead {
            crate::logf!("connection to 10.77.0.{} timed out", k.0);
            self.reset(&k, true);
        }
    }

    pub fn active(&self) -> usize {
        self.conns.lock().unwrap().len()
    }
}
