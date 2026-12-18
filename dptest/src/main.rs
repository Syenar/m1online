//! Two DirectPlay players without the game, to test m1online end to end.
//!
//! It uses the system DirectPlay (IDirectPlay4A over the TCP/IP provider) exactly the way
//! a game does, with the m1online hook loaded into the process.
//!
//!   dptest <hook.dll|-> host <seconds>
//!   dptest <hook.dll|-> join <seconds> [bytes]
//!
//! The host creates a session and answers every "PING n" with "PONG n" (same size).
//! The joiner finds the session, joins, sends pings (the last one `bytes` long, to test
//! big messages) and exits 0 once every pong came back. Use the same M1ONLINE_ROOM and
//! M1ONLINE_LAN=0 for both, so they can only meet through the tunnel.

use std::ffi::c_void;
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct Guid(u32, u16, u16, [u8; 8]);

const CLSID_DIRECTPLAY: Guid = Guid(0xd1eb6d20, 0x8923, 0x11d0, [0x9d, 0x97, 0, 0xa0, 0xc9, 0xa, 0x43, 0xcb]);
const IID_IDIRECTPLAY4A: Guid = Guid(0x0ab1c531, 0x4745, 0x11d1, [0xa7, 0xa1, 0, 0, 0xf8, 3, 0xab, 0xfc]);
const DPSPGUID_TCPIP: Guid = Guid(0x36e95ee0, 0x8577, 0x11cf, [0x96, 0xc, 0, 0x80, 0xc7, 0x53, 0x4e, 0x82]);
const DPAID_TOTALSIZE: Guid = Guid(0x1318f560, 0x912c, 0x11d0, [0x9d, 0xaa, 0, 0xa0, 0xc9, 0xa, 0x43, 0xcb]);
const DPAID_SERVICEPROVIDER: Guid = Guid(0x07d916c0, 0xe0af, 0x11cf, [0x9c, 0x4e, 0, 0xa0, 0xc9, 5, 0x42, 0x5e]);
const DPAID_INET: Guid = Guid(0xc4a54da0, 0xe0af, 0x11cf, [0x9c, 0x4e, 0, 0xa0, 0xc9, 5, 0x42, 0x5e]);
/// Our made-up application id.
const APP: Guid = Guid(0x6d316f6e, 0x6c69, 0x6e65, [0x74, 0x65, 0x73, 0x74, 0x31, 0x32, 0x33, 0x34]);

#[repr(C)]
#[derive(Clone, Copy)]
struct SessionDesc {
    size: u32,
    flags: u32,
    instance: Guid,
    application: Guid,
    max_players: u32,
    current_players: u32,
    name: *const u8,
    password: *const u8,
    reserved: [u32; 2],
    user: [u32; 4],
}

#[repr(C)]
struct DpName {
    size: u32,
    flags: u32,
    short: *const u8,
    long: *const u8,
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitialize(r: *mut c_void) -> i32;
    fn CoCreateInstance(clsid: *const Guid, outer: *mut c_void, ctx: u32, iid: *const Guid, out: *mut *mut c_void) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(n: *const u8) -> *mut c_void;
}

type Obj = *mut *const usize;

unsafe fn vf<T>(o: Obj, idx: usize) -> T {
    std::mem::transmute_copy(&*(*o).add(idx))
}

const DPERR_NOMESSAGES: i32 = 0x887700BEu32 as i32;
const DPERR_BUFFERTOOSMALL: i32 = 0x8877001Eu32 as i32;

struct Dp(Obj);

impl Dp {
    unsafe fn init_connection(&self, addr: &[u8]) -> i32 {
        let f: unsafe extern "system" fn(Obj, *const u8, u32) -> i32 = vf(self.0, 38);
        f(self.0, addr.as_ptr(), 0)
    }
    unsafe fn open(&self, d: &SessionDesc, flags: u32) -> i32 {
        let f: unsafe extern "system" fn(Obj, *const SessionDesc, u32) -> i32 = vf(self.0, 24);
        f(self.0, d, flags)
    }
    unsafe fn create_player(&self, name: &str) -> (i32, u32) {
        let f: unsafe extern "system" fn(Obj, *mut u32, *const DpName, *mut c_void, *const c_void, u32, u32) -> i32 = vf(self.0, 6);
        let n = format!("{name}\0");
        let dn = DpName { size: 16, flags: 0, short: n.as_ptr(), long: n.as_ptr() };
        let mut id = 0u32;
        let r = f(self.0, &mut id, &dn, std::ptr::null_mut(), std::ptr::null(), 0, 0);
        (r, id)
    }
    unsafe fn send(&self, from: u32, to: u32, data: &[u8]) -> i32 {
        let f: unsafe extern "system" fn(Obj, u32, u32, u32, *const u8, u32) -> i32 = vf(self.0, 26);
        f(self.0, from, to, 1 /*GUARANTEED*/, data.as_ptr(), data.len() as u32)
    }
    /// (from, to, data) or None
    unsafe fn receive(&self) -> Result<Option<(u32, u32, Vec<u8>)>, i32> {
        let f: unsafe extern "system" fn(Obj, *mut u32, *mut u32, u32, *mut u8, *mut u32) -> i32 = vf(self.0, 25);
        let mut buf = vec![0u8; 1024];
        loop {
            let (mut from, mut to, mut size) = (0u32, 0u32, buf.len() as u32);
            let r = f(self.0, &mut from, &mut to, 1 /*ALL*/, buf.as_mut_ptr(), &mut size);
            if r == DPERR_BUFFERTOOSMALL {
                buf.resize(size as usize, 0);
                continue;
            }
            if r == DPERR_NOMESSAGES {
                return Ok(None);
            }
            if r != 0 {
                return Err(r);
            }
            buf.truncate(size as usize);
            return Ok(Some((from, to, buf)));
        }
    }
}

/// DirectPlay address for TCP/IP with an empty host: broadcast on the (virtual) LAN,
/// no dialog asking for an IP.
fn tcpip_address() -> Vec<u8> {
    fn chunk(v: &mut Vec<u8>, g: Guid, data: &[u8]) {
        let p = &g as *const Guid as *const u8;
        v.extend_from_slice(unsafe { std::slice::from_raw_parts(p, 16) });
        v.extend_from_slice(&(data.len() as u32).to_le_bytes());
        v.extend_from_slice(data);
    }
    let sp = unsafe { std::slice::from_raw_parts(&DPSPGUID_TCPIP as *const Guid as *const u8, 16) }.to_vec();
    let mut body = Vec::new();
    chunk(&mut body, DPAID_SERVICEPROVIDER, &sp);
    chunk(&mut body, DPAID_INET, b"\0");
    let total = (body.len() + 24) as u32;
    let mut v = Vec::new();
    chunk(&mut v, DPAID_TOTALSIZE, &total.to_le_bytes());
    v.extend(body);
    v
}

static mut FOUND: Option<SessionDesc> = None;

unsafe extern "system" fn enum_cb(d: *const SessionDesc, _timeout: *mut u32, flags: u32, _ctx: *mut c_void) -> i32 {
    if flags & 1 != 0 || d.is_null() {
        return 0; // timed out: stop
    }
    let name = if (*d).name.is_null() { String::new() } else { std::ffi::CStr::from_ptr((*d).name as *const i8).to_string_lossy().into() };
    println!("found session '{name}' ({} players)", (*d).current_players);
    let mut c = *d;
    c.name = std::ptr::null();
    c.password = std::ptr::null();
    FOUND = Some(c);
    0
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let (dll, mode, secs) = (a[1].clone(), a[2].clone(), a[3].parse::<u64>().unwrap());
    let big: usize = a.get(4).and_then(|x| x.parse().ok()).unwrap_or(30000);
    let deadline = Instant::now() + Duration::from_secs(secs);
    unsafe {
        assert!(!LoadLibraryA(b"dplayx.dll\0".as_ptr()).is_null(), "DirectPlay is not installed");
        if dll != "-" {
            std::env::set_var("M1ONLINE_ANY_EXE", "1");
            let p = format!("{dll}\0");
            assert!(!LoadLibraryA(p.as_ptr()).is_null(), "could not load {dll}");
        }
        CoInitialize(std::ptr::null_mut());
        let mut o: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(&CLSID_DIRECTPLAY, std::ptr::null_mut(), 1, &IID_IDIRECTPLAY4A, &mut o);
        assert!(hr == 0, "CoCreateInstance {hr:#x}");
        let dp = Dp(o as Obj);
        let hr = dp.init_connection(&tcpip_address());
        assert!(hr == 0, "InitializeConnection {hr:#x}");
        let mut desc = SessionDesc {
            size: std::mem::size_of::<SessionDesc>() as u32,
            flags: 0,
            instance: Guid(0, 0, 0, [0; 8]),
            application: APP,
            max_players: 8,
            current_players: 0,
            name: b"m1online test\0".as_ptr(),
            password: std::ptr::null(),
            reserved: [0; 2],
            user: [0; 4],
        };
        if mode == "host" {
            let hr = dp.open(&desc, 2 /*CREATE*/);
            assert!(hr == 0, "Open(create) {hr:#x}");
            let (hr, me) = dp.create_player("host");
            assert!(hr == 0, "CreatePlayer {hr:#x}");
            println!("hosting as player {me:#x}");
            let mut answered = 0;
            while Instant::now() < deadline {
                match dp.receive() {
                    Ok(Some((0, _, m))) => {
                        let kind = u32::from_le_bytes([m[0], m[1], m[2], m[3]]);
                        println!("system message {kind:#x}");
                    }
                    Ok(Some((from, _, m))) => {
                        if m.starts_with(b"PING") {
                            let mut r = m.clone();
                            r[1] = b'O';
                            let hr = dp.send(me, from, &r);
                            answered += 1;
                            println!("ping {} bytes from {from:#x}, answered ({hr:#x})", m.len());
                        }
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(e) => println!("Receive {e:#x}"),
                }
            }
            println!("host done, answered {answered}");
            std::process::exit(if answered > 0 { 0 } else { 2 });
        }
        // join
        let enum_fn: unsafe extern "system" fn(Obj, *const SessionDesc, u32, unsafe extern "system" fn(*const SessionDesc, *mut u32, u32, *mut c_void) -> i32, *mut c_void, u32) -> i32 = vf(dp.0, 13);
        let found = loop {
            let hr = enum_fn(dp.0, &desc, 1500, enum_cb, std::ptr::null_mut(), 2 /*ALL*/);
            if let Some(f) = FOUND {
                break f;
            }
            if Instant::now() > deadline {
                println!("no session found (last EnumSessions {hr:#x})");
                std::process::exit(3);
            }
        };
        desc = found;
        desc.size = std::mem::size_of::<SessionDesc>() as u32;
        let t = Instant::now();
        let hr = dp.open(&desc, 1 /*JOIN*/);
        assert!(hr == 0, "Open(join) {hr:#x}");
        let (hr, me) = dp.create_player("joiner");
        assert!(hr == 0, "CreatePlayer {hr:#x}");
        println!("joined as player {me:#x} in {:?}", t.elapsed());
        let sizes = [8usize, 100, 1000, 5000, big];
        let mut got = vec![false; sizes.len()];
        let mut sent_at = vec![None; sizes.len()];
        let mut next = 0;
        while Instant::now() < deadline && got.iter().any(|g| !g) {
            if next < sizes.len() && (next == 0 || got[next - 1]) {
                let mut m = format!("PING {next} ").into_bytes();
                m.resize(sizes[next].max(m.len()), b'x' + (next as u8));
                let hr = dp.send(me, 0 /*everyone*/, &m);
                println!("sent ping {next} ({} bytes): {hr:#x}", m.len());
                sent_at[next] = Some(Instant::now());
                next += 1;
            }
            match dp.receive() {
                Ok(Some((0, _, m))) => {
                    let kind = u32::from_le_bytes([m[0], m[1], m[2], m[3]]);
                    println!("system message {kind:#x}");
                }
                Ok(Some((from, _, m))) => {
                    if m.starts_with(b"PONG") {
                        let n: usize = String::from_utf8_lossy(&m[5..m.len().min(12)]).split(' ').next().unwrap_or("99").parse().unwrap_or(99);
                        let want = sizes.get(n).copied().unwrap_or(0).max(7);
                        let ok = m.len() == want && m[5..].iter().skip(3).all(|b| *b == b'x' + n as u8 || *b == b' ' || b.is_ascii_digit());
                        if n < got.len() {
                            got[n] = ok;
                        }
                        println!("pong {n} from {from:#x}: {} bytes, {} in {:?}", m.len(), if ok { "intact" } else { "DAMAGED" }, sent_at.get(n).copied().flatten().map(|t| t.elapsed()));
                    }
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(5)),
                Err(e) => println!("Receive {e:#x}"),
            }
        }
        let ok = got.iter().all(|g| *g);
        println!("{}", if ok { "PASS: all pings answered" } else { "FAIL: missing pongs" });
        std::process::exit(if ok { 0 } else { 1 });
    }
}
