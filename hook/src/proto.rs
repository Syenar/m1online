//! Wire format shared with relay/relay.ts. All integers are big-endian.

use std::net::{Ipv4Addr, SocketAddrV4};

pub const VNET: [u8; 3] = [10, 77, 0];
pub const MAGIC: &[u8; 4] = b"M1O1";

pub const JOIN: u8 = 0x01; //      c->r  magic, room, name, lan ip, lan port
pub const WELCOME: u8 = 0x02; //   r->c  vip, token, secret, peers
pub const PEERS: u8 = 0x03; //     r->c  peers
pub const KEEPALIVE: u8 = 0x04; // c->r  token
pub const ERROR: u8 = 0x05; //     r->c  utf8 text
pub const DATA_OUT: u8 = 0x10; //  c->r  token, dst vip, src port, dst port, payload
pub const DATA_IN: u8 = 0x11; //   r->c  src vip, src port, dst port, payload
pub const PUNCH: u8 = 0x20; //     p->p  secret, src vip, dst vip
pub const PUNCH_ACK: u8 = 0x21; // p->p  secret, src vip, dst vip
pub const DIRECT: u8 = 0x30; //    p->p  secret, src vip, src port, dst port, payload

pub struct PeerInfo {
    pub vip: u8,
    pub public: SocketAddrV4,
    pub lan: SocketAddrV4,
    pub name: String,
}

pub struct Welcome {
    pub vip: u8,
    pub token: u32,
    pub secret: u32,
    pub peers: Vec<PeerInfo>,
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let b = &s.as_bytes()[..s.len().min(32)];
    out.push(b.len() as u8);
    out.extend_from_slice(b);
}

fn put_addr(out: &mut Vec<u8>, a: SocketAddrV4) {
    out.extend_from_slice(&a.ip().octets());
    out.extend_from_slice(&a.port().to_be_bytes());
}

pub fn enc_join(room: &str, name: &str, lan: SocketAddrV4) -> Vec<u8> {
    let mut v = vec![JOIN];
    v.extend_from_slice(MAGIC);
    put_str(&mut v, room);
    put_str(&mut v, name);
    put_addr(&mut v, lan);
    v
}

pub fn enc_keepalive(token: u32) -> Vec<u8> {
    let mut v = vec![KEEPALIVE];
    v.extend_from_slice(&token.to_be_bytes());
    v
}

pub fn enc_data(token: u32, dst_vip: u8, sp: u16, dp: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(10 + payload.len());
    v.push(DATA_OUT);
    v.extend_from_slice(&token.to_be_bytes());
    v.push(dst_vip);
    v.extend_from_slice(&sp.to_be_bytes());
    v.extend_from_slice(&dp.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn enc_direct(secret: u32, src_vip: u8, sp: u16, dp: u16, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(10 + payload.len());
    v.push(DIRECT);
    v.extend_from_slice(&secret.to_be_bytes());
    v.push(src_vip);
    v.extend_from_slice(&sp.to_be_bytes());
    v.extend_from_slice(&dp.to_be_bytes());
    v.extend_from_slice(payload);
    v
}

pub fn enc_punch(kind: u8, secret: u32, src_vip: u8, dst_vip: u8) -> Vec<u8> {
    let mut v = vec![kind];
    v.extend_from_slice(&secret.to_be_bytes());
    v.push(src_vip);
    v.push(dst_vip);
    v
}

pub fn dec_punch(p: &[u8]) -> Option<(u32, u8, u8)> {
    if p.len() < 7 {
        return None;
    }
    Some((u32::from_be_bytes([p[1], p[2], p[3], p[4]]), p[5], p[6]))
}

/// src vip, src port, dst port, payload
pub fn dec_game(p: &[u8]) -> Option<(u8, u16, u16, &[u8])> {
    if p.len() < 5 {
        return None;
    }
    Some((p[0], u16::from_be_bytes([p[1], p[2]]), u16::from_be_bytes([p[3], p[4]]), &p[5..]))
}

struct Rd<'a>(&'a [u8]);
impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> { self.take(1).map(|b| b[0]) }
    fn u32(&mut self) -> Option<u32> { self.take(4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]])) }
    fn addr(&mut self) -> Option<SocketAddrV4> {
        let b = self.take(6)?;
        Some(SocketAddrV4::new(Ipv4Addr::new(b[0], b[1], b[2], b[3]), u16::from_be_bytes([b[4], b[5]])))
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u8()? as usize;
        Some(String::from_utf8_lossy(self.take(n)?).to_string())
    }
}

fn read_peers(r: &mut Rd) -> Option<Vec<PeerInfo>> {
    let n = r.u8()?;
    let mut v = Vec::new();
    for _ in 0..n {
        let vip = r.u8()?;
        let public = r.addr()?;
        let lan = r.addr()?;
        let name = r.str()?;
        v.push(PeerInfo { vip, public, lan, name });
    }
    Some(v)
}

pub fn dec_peers(p: &[u8]) -> Option<Vec<PeerInfo>> {
    read_peers(&mut Rd(p))
}

pub fn dec_welcome(p: &[u8]) -> Option<Welcome> {
    let mut r = Rd(&p[1..]);
    let vip = r.u8()?;
    let token = r.u32()?;
    let secret = r.u32()?;
    let peers = read_peers(&mut r)?;
    Some(Welcome { vip, token, secret, peers })
}
