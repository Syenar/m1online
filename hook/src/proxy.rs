//! version.dll proxy.
//!
//! Installed as version.dll next to MajestyHD.exe, Windows loads us instead of the system
//! copy (MajestyHD.exe imports version.dll, and so may other DLLs in the process). Each
//! export is a two-instruction stub that jumps to the same function in the real system
//! version.dll, so argument counts and calling conventions are passed through untouched.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(name: *const u8) -> *mut c_void;
    fn GetProcAddress(h: *mut c_void, name: *const u8) -> *mut c_void;
    fn GetSystemDirectoryA(buf: *mut u8, size: u32) -> u32;
    fn ExitProcess(code: u32) -> !;
}

macro_rules! exports {
    ($($name:ident),* $(,)?) => {
        #[allow(non_upper_case_globals)]
        mod slots { use super::AtomicUsize; $(pub static $name: AtomicUsize = AtomicUsize::new(0);)* }
        $(
            #[no_mangle]
            #[unsafe(naked)]
            pub unsafe extern "C" fn $name() {
                core::arch::naked_asm!("jmp dword ptr [{0}]", sym slots::$name);
            }
        )*
        const NAMES: &[(&[u8], &AtomicUsize)] = &[$((concat!(stringify!($name), "\0").as_bytes(), &slots::$name)),*];
    };
}

exports!(
    GetFileVersionInfoA,
    GetFileVersionInfoByHandle,
    GetFileVersionInfoExA,
    GetFileVersionInfoExW,
    GetFileVersionInfoSizeA,
    GetFileVersionInfoSizeExA,
    GetFileVersionInfoSizeExW,
    GetFileVersionInfoSizeW,
    GetFileVersionInfoW,
    VerFindFileA,
    VerFindFileW,
    VerInstallFileA,
    VerInstallFileW,
    VerLanguageNameA,
    VerLanguageNameW,
    VerQueryValueA,
    VerQueryValueW,
);

/// Called no matter what: unresolved functions jump here and end the process cleanly
/// instead of jumping to address 0.
extern "C" fn missing() {
    crate::log("a version.dll function could not be found in the system copy");
    unsafe { ExitProcess(1) }
}

/// Point every stub at the real system version.dll. Runs from DllMain.
pub fn init() {
    unsafe {
        let mut buf = [0u8; 300];
        let n = GetSystemDirectoryA(buf.as_mut_ptr(), 260) as usize;
        let tail = b"\\version.dll\0";
        buf[n..n + tail.len()].copy_from_slice(tail);
        let h = LoadLibraryA(buf.as_ptr());
        for (name, slot) in NAMES {
            let p = if h.is_null() { std::ptr::null_mut() } else { GetProcAddress(h, name.as_ptr()) };
            slot.store(if p.is_null() { missing as *const () as usize } else { p as usize }, Ordering::Relaxed);
        }
    }
}
