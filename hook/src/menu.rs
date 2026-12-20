//! Puts online play into Majesty HD's own Multiplayer Protocol menu.
//!
//! The menu's fourth entry, "Play Over the Internet on GameSpy Arcade", opens a dead
//! GameSpy web link and quits the game. We relabel it "Play Online (room ROOM)" and make
//! it start the TCP/IP (LAN) mode, which the mod carries over the internet.
//!
//! - The label lives in DataMX\mx_textdata.cam. We rewrite it in memory as the game reads
//!   the file (a ReadFile hook), never on disk.
//! - The behaviour is two small code patches in MajestyHD.exe 1.5.2.24, applied in memory
//!   and only if the original bytes are exactly what we expect.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

const GAMESPY_LABEL: &[u8] = b"Play Over the Internet on GameSpy Arcade";

static LABEL: OnceLock<Vec<u8>> = OnceLock::new();

/// The new label, padded with zeros to the old label's length so the string table keeps
/// its layout.
pub fn label_for(room: &str) -> Vec<u8> {
    let room: String = room.chars().filter(|c| c.is_ascii_graphic()).take(16).collect();
    let mut v = if room.is_empty() { b"Play Online".to_vec() } else { format!("Play Online (room {room})").into_bytes() };
    v.truncate(GAMESPY_LABEL.len());
    v.resize(GAMESPY_LABEL.len(), 0);
    v
}

/// Replace every GameSpy label in a buffer the game just read. Returns how many.
pub fn relabel(buf: &mut [u8], label: &[u8]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while let Some(p) = buf[i..].windows(GAMESPY_LABEL.len()).position(|w| w == GAMESPY_LABEL) {
        let at = i + p;
        buf[at..at + label.len()].copy_from_slice(label);
        n += 1;
        i = at + label.len();
    }
    n
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(h: *mut c_void, name: *const u8) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, new: u32, old: *mut u32) -> i32;
    fn VirtualAlloc(addr: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut u8;
    fn FlushInstructionCache(p: *mut c_void, base: *const c_void, size: usize) -> i32;
}

type ReadFileFn = unsafe extern "system" fn(*mut c_void, *mut u8, u32, *mut u32, *mut c_void) -> i32;
static ORIG_READFILE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn hook_readfile(h: *mut c_void, buf: *mut u8, len: u32, read: *mut u32, ovl: *mut c_void) -> i32 {
    let orig: ReadFileFn = std::mem::transmute(ORIG_READFILE.load(Ordering::Relaxed));
    let r = orig(h, buf, len, read, ovl);
    if r != 0 && !buf.is_null() && !read.is_null() && *read as usize >= GAMESPY_LABEL.len() {
        if let Some(label) = LABEL.get() {
            let b = std::slice::from_raw_parts_mut(buf, *read as usize);
            if relabel(b, label) > 0 {
                crate::log("menu: GameSpy entry relabelled for online play");
            }
        }
    }
    r
}

/// One in-memory code patch: virtual address (image base 0x400000), expected bytes, new bytes.
const ITEM10_BRANCH: usize = 0x4915e0;
/// Where items 7-9 (modem, serial, TCP/IP) go on to set up the session.
const SETUP: usize = 0x491652;

struct Patch {
    va: usize,
    old: &'static [u8],
    new: &'static [u8],
}

const PATCHES: &[Patch] = &[
    // GameSpy (item 10) selects protocol 3; make it protocol 2, TCP/IP.
    // mov dword ptr [0x7b6d1c], 3  ->  mov dword ptr [0x7b6d1c], 2
    Patch { va: 0x49158c, old: &[0xc7, 0x05, 0x1c, 0x6d, 0x7b, 0x00, 0x03, 0x00, 0x00, 0x00], new: &[0xc7, 0x05, 0x1c, 0x6d, 0x7b, 0x00, 0x02, 0x00, 0x00, 0x00] },
    // Item 10 opened the GameSpy link and quit. It now jumps to a stub (see `stub`) that
    // turns it into item 9, TCP/IP, and carries on into the multiplayer setup.
    // call 0x646870  ->  jmp stub   (the new bytes are filled in at run time)
    Patch { va: ITEM10_BRANCH, old: &[0xe8, 0x8b, 0x52, 0x1b, 0x00], new: &[0xe9, 0, 0, 0, 0] },
];

/// mov esi, 9 ; mov dword ptr [esp+0x1c], 9 ; push SETUP ; ret
/// The menu code keeps the chosen item in esi and in [esp+0x1c]; at the item-10 branch
/// the stack is the same as where items 7-9 jump to SETUP.
fn stub(setup: u32) -> Vec<u8> {
    let mut v = vec![0xbe, 9, 0, 0, 0, 0xc7, 0x44, 0x24, 0x1c, 9, 0, 0, 0, 0x68];
    v.extend_from_slice(&setup.to_le_bytes());
    v.push(0xc3);
    v
}

unsafe fn apply_code_patches() -> Result<(), String> {
    let base = GetModuleHandleA(std::ptr::null()) as usize;
    let at = |va: usize| (base + va - 0x400000) as *mut u8;
    for p in PATCHES {
        let cur = std::slice::from_raw_parts(at(p.va), p.old.len());
        if cur != p.old {
            return Err(format!("unexpected bytes at {:#x}; this MajestyHD.exe is a version the menu patch doesn't know", p.va));
        }
    }
    let code = stub(at(SETUP) as u32);
    let cave = VirtualAlloc(std::ptr::null_mut(), 4096, 0x3000 /*COMMIT|RESERVE*/, 0x40 /*PAGE_EXECUTE_READWRITE*/);
    if cave.is_null() {
        return Err("VirtualAlloc failed".into());
    }
    std::ptr::copy_nonoverlapping(code.as_ptr(), cave, code.len());
    for p in PATCHES {
        let mut new = p.new.to_vec();
        if p.va == ITEM10_BRANCH {
            let rel = (cave as usize).wrapping_sub(at(p.va) as usize + 5) as u32;
            new[1..5].copy_from_slice(&rel.to_le_bytes());
        }
        let mut old = 0u32;
        VirtualProtect(at(p.va) as *mut c_void, new.len(), 0x40 /*PAGE_EXECUTE_READWRITE*/, &mut old);
        std::ptr::copy_nonoverlapping(new.as_ptr(), at(p.va), new.len());
        VirtualProtect(at(p.va) as *mut c_void, new.len(), old, &mut old);
    }
    FlushInstructionCache(-1isize as *mut c_void, std::ptr::null(), 0);
    Ok(())
}

/// Install the label hook and the code patches. Logs what happened.
pub unsafe fn install(room: &str) {
    if let Err(e) = apply_code_patches() {
        logf!("menu: {e}; GameSpy entry left as it was");
        return;
    }
    let _ = LABEL.set(label_for(room));
    let exe = GetModuleHandleA(std::ptr::null()) as *mut u8;
    let mut slots = 0;
    for lib in [b"kernel32.dll\0".as_ptr(), b"kernelbase.dll\0".as_ptr()] {
        let h = GetModuleHandleA(lib);
        if h.is_null() {
            continue;
        }
        let f = GetProcAddress(h, b"ReadFile\0".as_ptr()) as usize;
        if f == 0 {
            continue;
        }
        if ORIG_READFILE.load(Ordering::Relaxed) == 0 {
            ORIG_READFILE.store(f, Ordering::Relaxed);
        }
        slots += crate::patch_iat(exe, f, hook_readfile as *const () as usize);
        // The C runtime (fread) reads through its own import table.
        for crt in [b"msvcr90.dll\0".as_ptr(), b"msvcr80.dll\0".as_ptr()] {
            let m = GetModuleHandleA(crt) as *mut u8;
            if !m.is_null() {
                slots += crate::patch_iat(m, f, hook_readfile as *const () as usize);
            }
        }
    }
    logf!("menu: GameSpy entry now plays online ({slots} read hook slot(s))");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_fit_and_pad() {
        let l = label_for("PUBLIC");
        assert_eq!(l.len(), GAMESPY_LABEL.len());
        assert!(l.starts_with(b"Play Online (room PUBLIC)\0"));
        assert!(label_for("").starts_with(b"Play Online\0"));
        assert_eq!(label_for("ABCDEFGHIJKLMNOPQRSTUVWXYZ").len(), GAMESPY_LABEL.len());
    }

    #[test]
    fn relabels_in_place() {
        let mut b = b"\x07\x00Play Over LAN (TCP/IP)\x00\x08\x00Play Over the Internet on GameSpy Arcade\x00\x1b".to_vec();
        let len = b.len();
        assert_eq!(relabel(&mut b, &label_for("PUBLIC")), 1);
        assert_eq!(b.len(), len);
        assert!(b.windows(25).any(|w| w == b"Play Online (room PUBLIC)"));
        assert!(b.ends_with(b"\x00\x00\x1b"));
        assert_eq!(relabel(&mut b, &label_for("PUBLIC")), 0);
    }
}
