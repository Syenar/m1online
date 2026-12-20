//! Windowed fullscreen and Alt+Enter.
//!
//! When the game asks Direct3D 9 for exclusive fullscreen, we give it a windowed device
//! instead and stretch the game's window, borderless, over its monitor. The game still
//! renders at the resolution it chose; Direct3D scales the picture to the window, and the
//! mouse is scaled back so the game sees the coordinates it expects. Alt+Enter switches
//! between that and an ordinary window. Alt-Tab then just switches apps, with no mode
//! change and no black screen.
//!
//! Hooks: Direct3DCreate9 (export table of d3d9.dll and import tables of loaded modules),
//! IDirect3D9::CreateDevice and IDirect3DDevice9::Reset (vtables), the game window's
//! procedure, and GetClientRect / ScreenToClient / ClientToScreen in the game's modules.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicUsize, Ordering};

type Hwnd = isize;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Rect {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
struct MonitorInfo {
    size: u32,
    monitor: Rect,
    work: Rect,
    flags: u32,
}

#[repr(C)]
struct WindowPos {
    hwnd: Hwnd,
    after: Hwnd,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: u32,
}

#[repr(C)]
struct StyleStruct {
    old: u32,
    new: u32,
}

/// D3DPRESENT_PARAMETERS (32-bit).
#[repr(C)]
struct PresentParams {
    width: u32,
    height: u32,
    format: u32,
    count: u32,
    multisample: u32,
    multisample_quality: u32,
    swap_effect: u32,
    window: Hwnd,
    windowed: i32,
    auto_depth: i32,
    depth_format: u32,
    flags: u32,
    refresh: u32,
    interval: u32,
}

#[link(name = "user32")]
extern "system" {
    fn SetWindowLongA(h: Hwnd, i: i32, v: isize) -> isize;
    fn GetWindowLongA(h: Hwnd, i: i32) -> isize;
    fn CallWindowProcA(p: usize, h: Hwnd, m: u32, w: usize, l: isize) -> isize;
    fn SetWindowPos(h: Hwnd, after: Hwnd, x: i32, y: i32, cx: i32, cy: i32, f: u32) -> i32;
    fn MonitorFromWindow(h: Hwnd, f: u32) -> isize;
    fn GetMonitorInfoA(m: isize, i: *mut MonitorInfo) -> i32;
    fn AdjustWindowRect(r: *mut Rect, style: u32, menu: i32) -> i32;
    fn GetClientRect(h: Hwnd, r: *mut Rect) -> i32;
    fn ScreenToClient(h: Hwnd, p: *mut Point) -> i32;
    fn ClientToScreen(h: Hwnd, p: *mut Point) -> i32;
    fn IsWindow(h: Hwnd) -> i32;
    fn GetAsyncKeyState(k: i32) -> i16;
    fn FillRect(dc: isize, r: *const Rect, brush: isize) -> i32;
    fn InvalidateRect(h: Hwnd, r: *const Rect, erase: i32) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn GetStockObject(i: i32) -> isize;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleA(name: *const u8) -> *mut u8;
    fn LoadLibraryA(name: *const u8) -> *mut u8;
    fn GetProcAddress(h: *mut u8, name: *const u8) -> usize;
    fn VirtualProtect(addr: *mut c_void, size: usize, new: u32, old: *mut u32) -> i32;
}

const GWL_WNDPROC: i32 = -4;
const GWL_STYLE: i32 = -16;
const WS_POPUP: u32 = 0x8000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const WS_MAXIMIZEBOX: u32 = 0x0001_0000;

/// The game window we manage (0 until a device is created).
static HWND: AtomicIsize = AtomicIsize::new(0);
static ORIG_WNDPROC: AtomicUsize = AtomicUsize::new(0);
/// true: borderless over the monitor; false: ordinary window.
static BORDERLESS: AtomicBool = AtomicBool::new(true);
/// We are moving the window ourselves, let it through.
static APPLYING: AtomicBool = AtomicBool::new(false);
/// Testing in the background (env MAJ_DISPLAY_TEST=1): never raise or activate the
/// window, and accept Alt+Enter sent as window messages.
static TEST: AtomicBool = AtomicBool::new(false);
/// The size the game renders at (back buffer).
static BB_W: AtomicU32 = AtomicU32::new(0);
static BB_H: AtomicU32 = AtomicU32::new(0);

static ORIG_CREATE9: AtomicUsize = AtomicUsize::new(0);
static ORIG_CREATEDEVICE: AtomicUsize = AtomicUsize::new(0);
static ORIG_RESET: AtomicUsize = AtomicUsize::new(0);
static ORIG_GETCLIENTRECT: AtomicUsize = AtomicUsize::new(0);
static ORIG_SCREENTOCLIENT: AtomicUsize = AtomicUsize::new(0);
static ORIG_CLIENTTOSCREEN: AtomicUsize = AtomicUsize::new(0);

/// Modules whose imports we redirect. Each game names its own.
static MODULES: std::sync::OnceLock<&'static [&'static [u8]]> = std::sync::OnceLock::new();

fn modules() -> &'static [&'static [u8]] {
    MODULES.get().copied().unwrap_or(&[])
}

/// Scale a client coordinate between the window's real size and the game's size.
pub fn scale(v: i32, from: i32, to: i32) -> i32 {
    if from <= 0 || to <= 0 || from == to {
        v
    } else {
        ((v as i64 * to as i64 + from as i64 / 2) / from as i64) as i32
    }
}

/// The client size of an ordinary window for a game rendering at w x h: as big as the
/// game, but no bigger than 90% of the work area, keeping the aspect ratio.
pub fn windowed_client(w: i32, h: i32, work_w: i32, work_h: i32) -> (i32, i32) {
    let (mw, mh) = (work_w * 9 / 10, work_h * 9 / 10);
    if w <= mw && h <= mh {
        return (w, h);
    }
    let k = f64::min(mw as f64 / w as f64, mh as f64 / h as f64);
    ((w as f64 * k) as i32, (h as f64 * k) as i32)
}

/// Where a w x h picture goes in a cw x ch client, keeping its aspect ratio:
/// (x, y, width, height). Black bars fill the rest.
pub fn view(w: i32, h: i32, cw: i32, ch: i32) -> (i32, i32, i32, i32) {
    if w <= 0 || h <= 0 || cw <= 0 || ch <= 0 {
        return (0, 0, cw, ch);
    }
    let (dw, dh) = if cw as i64 * h as i64 > ch as i64 * w as i64 {
        ((ch as i64 * w as i64 / h as i64) as i32, ch)
    } else {
        (cw, (cw as i64 * h as i64 / w as i64) as i32)
    };
    ((cw - dw) / 2, (ch - dh) / 2, dw, dh)
}

/// Window client point -> game point.
fn to_game(x: i32, y: i32, cw: i32, ch: i32) -> (i32, i32) {
    let (bw, bh) = bb();
    let (ox, oy, dw, dh) = view(bw, bh, cw, ch);
    (scale(x - ox, dw, bw), scale(y - oy, dh, bh))
}

/// Game point -> window client point.
fn to_client(x: i32, y: i32, cw: i32, ch: i32) -> (i32, i32) {
    let (bw, bh) = bb();
    let (ox, oy, dw, dh) = view(bw, bh, cw, ch);
    (scale(x, bw, dw) + ox, scale(y, bh, dh) + oy)
}

unsafe fn real_client(h: Hwnd) -> (i32, i32) {
    let mut r = Rect::default();
    let f: unsafe extern "system" fn(Hwnd, *mut Rect) -> i32 = match ORIG_GETCLIENTRECT.load(Ordering::Relaxed) {
        0 => GetClientRect,
        p => std::mem::transmute(p),
    };
    f(h, &mut r);
    (r.r - r.l, r.b - r.t)
}

fn bb() -> (i32, i32) {
    (BB_W.load(Ordering::Relaxed) as i32, BB_H.load(Ordering::Relaxed) as i32)
}

unsafe fn monitor_rects(h: Hwnd) -> (Rect, Rect) {
    let mut mi = MonitorInfo { size: std::mem::size_of::<MonitorInfo>() as u32, monitor: Rect::default(), work: Rect::default(), flags: 0 };
    GetMonitorInfoA(MonitorFromWindow(h, 2 /*NEAREST*/), &mut mi);
    (mi.monitor, mi.work)
}

/// Where the window should be, and with which style, in the current mode.
unsafe fn target(h: Hwnd) -> (u32, Rect) {
    let (mon, work) = monitor_rects(h);
    if BORDERLESS.load(Ordering::Relaxed) {
        return (WS_POPUP | WS_VISIBLE, mon);
    }
    let (w, hh) = bb();
    let (cw, ch) = windowed_client(w, hh, work.r - work.l, work.b - work.t);
    let style = (WS_OVERLAPPEDWINDOW & !WS_MAXIMIZEBOX) | WS_VISIBLE;
    let mut r = Rect { l: 0, t: 0, r: cw, b: ch };
    AdjustWindowRect(&mut r, style, 0);
    let (ow, oh) = (r.r - r.l, r.b - r.t);
    let x = work.l + ((work.r - work.l) - ow) / 2;
    let y = work.t + ((work.b - work.t) - oh) / 2;
    (style, Rect { l: x, t: y.max(work.t), r: x + ow, b: y.max(work.t) + oh })
}

unsafe fn apply() {
    let h = HWND.load(Ordering::Relaxed);
    if h == 0 || IsWindow(h) == 0 {
        return;
    }
    let (style, r) = target(h);
    APPLYING.store(true, Ordering::Relaxed);
    SetWindowLongA(h, GWL_STYLE, style as isize);
    let quiet = if TEST.load(Ordering::Relaxed) { 0x0004 /*NOZORDER*/ | 0x0010 /*NOACTIVATE*/ } else { 0 };
    SetWindowPos(h, 0 /*HWND_TOP*/, r.l, r.t, r.r - r.l, r.b - r.t, 0x0020 /*FRAMECHANGED*/ | 0x0040 /*SHOWWINDOW*/ | quiet);
    APPLYING.store(false, Ordering::Relaxed);
    InvalidateRect(h, std::ptr::null(), 1);
}

fn is_mouse_msg(m: u32) -> bool {
    // WM_MOUSEMOVE..WM_MBUTTONDBLCLK and the X buttons; the wheel carries screen coords.
    (0x0200..=0x0209).contains(&m) || (0x020B..=0x020D).contains(&m)
}

unsafe extern "system" fn wndproc(h: Hwnd, m: u32, w: usize, mut l: isize) -> isize {
    let orig = ORIG_WNDPROC.load(Ordering::Relaxed);
    match m {
        // Alt+Enter: toggle. Swallow the key (and its WM_SYSCHAR, which would beep).
        // Only a real key press: the keys must be down right now (messages the game
        // makes up itself don't count).
        0x0104 /*WM_SYSKEYDOWN*/ if w == 0x0D && (l >> 29) & 1 == 1 && (TEST.load(Ordering::Relaxed) || (GetAsyncKeyState(0x0D) < 0 && GetAsyncKeyState(0x12) < 0)) => {
            if (l >> 30) & 1 == 0 {
                let b = !BORDERLESS.load(Ordering::Relaxed);
                BORDERLESS.store(b, Ordering::Relaxed);
                apply();
                crate::log(if b { "display: Alt+Enter, windowed fullscreen" } else { "display: Alt+Enter, window" });
            }
            return 0;
        }
        0x0106 /*WM_SYSCHAR*/ if w == 0x0D => return 0,
        // Paint the bars around a letterboxed picture black.
        0x0014 /*WM_ERASEBKGND*/ => {
            let mut r = Rect::default();
            GetClientRect(h, &mut r);
            FillRect(w as isize, &r, GetStockObject(4 /*BLACK_BRUSH*/));
            return 1;
        }
        // In windowed fullscreen, keep the game from moving or restyling the window.
        0x0046 /*WM_WINDOWPOSCHANGING*/ if BORDERLESS.load(Ordering::Relaxed) && !APPLYING.load(Ordering::Relaxed) => {
            let wp = &mut *(l as *mut WindowPos);
            if wp.flags & 0x3 != 0x3 {
                let (_, r) = target(h);
                wp.x = r.l;
                wp.y = r.t;
                wp.cx = r.r - r.l;
                wp.cy = r.b - r.t;
                wp.flags &= !0x3; // clear NOSIZE | NOMOVE
            }
        }
        0x007C /*WM_STYLECHANGING*/ if w as i32 == GWL_STYLE && BORDERLESS.load(Ordering::Relaxed) && !APPLYING.load(Ordering::Relaxed) => {
            let ss = &mut *(l as *mut StyleStruct);
            let (style, _) = target(h);
            ss.new = (style & !WS_VISIBLE) | (ss.new & WS_VISIBLE);
        }
        0x0005 /*WM_SIZE*/ => {
            let (bw, bh) = bb();
            if bw > 0 && w != 1 /*SIZE_MINIMIZED*/ {
                l = ((bh as isize) << 16) | (bw as isize & 0xffff);
            }
        }
        _ if is_mouse_msg(m) => {
            let (bw, bh) = bb();
            let (cw, ch) = real_client(h);
            let x = (l & 0xffff) as i16 as i32;
            let y = ((l >> 16) & 0xffff) as i16 as i32;
            let _ = (bw, bh);
            let (x, y) = to_game(x, y, cw, ch);
            l = ((y as isize & 0xffff) << 16) | (x as isize & 0xffff);
        }
        _ => {}
    }
    CallWindowProcA(orig, h, m, w, l)
}

unsafe fn manage(h: Hwnd) {
    if h == 0 || HWND.swap(h, Ordering::Relaxed) == h {
        return;
    }
    let old = SetWindowLongA(h, GWL_WNDPROC, wndproc as *const () as isize);
    ORIG_WNDPROC.store(old as usize, Ordering::Relaxed);
}

unsafe extern "system" fn hook_getclientrect(h: Hwnd, r: *mut Rect) -> i32 {
    let orig: unsafe extern "system" fn(Hwnd, *mut Rect) -> i32 = std::mem::transmute(ORIG_GETCLIENTRECT.load(Ordering::Relaxed));
    let ok = orig(h, r);
    let (bw, bh) = bb();
    if ok != 0 && h == HWND.load(Ordering::Relaxed) && bw > 0 && !r.is_null() {
        *r = Rect { l: 0, t: 0, r: bw, b: bh };
    }
    ok
}

unsafe extern "system" fn hook_screentoclient(h: Hwnd, p: *mut Point) -> i32 {
    let orig: unsafe extern "system" fn(Hwnd, *mut Point) -> i32 = std::mem::transmute(ORIG_SCREENTOCLIENT.load(Ordering::Relaxed));
    let ok = orig(h, p);
    let (bw, bh) = bb();
    if ok != 0 && h == HWND.load(Ordering::Relaxed) && bw > 0 && !p.is_null() {
        let (cw, ch) = real_client(h);
        let _ = (bw, bh);
        let (x, y) = to_game((*p).x, (*p).y, cw, ch);
        (*p).x = x;
        (*p).y = y;
    }
    ok
}

unsafe extern "system" fn hook_clienttoscreen(h: Hwnd, p: *mut Point) -> i32 {
    let orig: unsafe extern "system" fn(Hwnd, *mut Point) -> i32 = std::mem::transmute(ORIG_CLIENTTOSCREEN.load(Ordering::Relaxed));
    let (bw, bh) = bb();
    if h == HWND.load(Ordering::Relaxed) && bw > 0 && !p.is_null() {
        let (cw, ch) = real_client(h);
        let _ = (bw, bh);
        let (x, y) = to_client((*p).x, (*p).y, cw, ch);
        (*p).x = x;
        (*p).y = y;
    }
    orig(h, p)
}

/// Make a fullscreen request windowed. Returns true if it was fullscreen.
unsafe fn windowize(pp: *mut PresentParams) -> bool {
    if pp.is_null() {
        return false;
    }
    let pp = &mut *pp;
    BB_W.store(pp.width, Ordering::Relaxed);
    BB_H.store(pp.height, Ordering::Relaxed);
    let was_full = pp.windowed == 0;
    pp.windowed = 1;
    pp.refresh = 0;
    // Once we manage the window, keep the swap chain able to letterbox.
    if !was_full && HWND.load(Ordering::Relaxed) == 0 {
        return false;
    }
    // Presenting into part of the window (letterboxing) needs the COPY swap effect,
    // which can't be combined with multisampling.
    if pp.multisample == 0 {
        pp.swap_effect = 3; // D3DSWAPEFFECT_COPY (needs exactly one back buffer)
        pp.count = 1;
        COPY.store(true, Ordering::Relaxed);
    } else {
        COPY.store(false, Ordering::Relaxed);
    }
    was_full
}

unsafe fn patch_vtable(obj: *mut c_void, index: usize, hook: usize, orig: &AtomicUsize) {
    let vt = *(obj as *const *mut usize);
    let slot = vt.add(index);
    if *slot == hook {
        return;
    }
    orig.store(*slot, Ordering::Relaxed);
    let mut old = 0u32;
    VirtualProtect(slot as *mut c_void, 4, 0x04, &mut old);
    *slot = hook;
    VirtualProtect(slot as *mut c_void, 4, old, &mut old);
}

type ResetFn = unsafe extern "system" fn(*mut c_void, *mut PresentParams) -> i32;

unsafe extern "system" fn hook_reset(dev: *mut c_void, pp: *mut PresentParams) -> i32 {
    let orig: ResetFn = std::mem::transmute(ORIG_RESET.load(Ordering::Relaxed));
    let saved = if pp.is_null() { None } else { Some(((*pp).swap_effect, (*pp).count)) };
    let was_full = windowize(pp);
    let mut r = orig(dev, pp);
    if r < 0 && COPY.load(Ordering::Relaxed) && saved.is_some() {
        // Fall back to the game's own swap chain, stretched instead of letterboxed.
        let (se, n) = saved.unwrap();
        (*pp).swap_effect = se;
        (*pp).count = n;
        COPY.store(false, Ordering::Relaxed);
        crate::log(&format!("display: Reset with COPY failed {:#x}; stretching instead", r as u32));
        r = orig(dev, pp);
    }
    if r == 0 {
        // The game's own choice (its fullscreen option) sets the mode; Alt+Enter flips it.
        // A game that asked for fullscreen once stays in windowed fullscreen when it
        // later resets as a window (games do that when they lose focus); only Alt+Enter
        // leaves it. A game that started windowed follows its own fullscreen requests.
        if was_full {
            BORDERLESS.store(true, Ordering::Relaxed);
        }
        apply();
        let (w, h) = bb();
        crate::log(&format!("display: reset to {}x{}, {}", w, h, if BORDERLESS.load(Ordering::Relaxed) { "windowed fullscreen" } else { "window" }));
    } else {
        crate::log(&format!("display: Reset failed {:#x}", r as u32));
    }
    r
}

/// The swap chain can present into part of the window.
static COPY: AtomicBool = AtomicBool::new(false);
static ORIG_PRESENT: AtomicUsize = AtomicUsize::new(0);
type PresentFn = unsafe extern "system" fn(*mut c_void, *const Rect, *const Rect, Hwnd, *const c_void) -> i32;

/// Show the picture letterboxed (same aspect ratio) instead of stretched.
unsafe extern "system" fn hook_present(dev: *mut c_void, src: *const Rect, dst: *const Rect, wnd: Hwnd, dirty: *const c_void) -> i32 {
    let orig: PresentFn = std::mem::transmute(ORIG_PRESENT.load(Ordering::Relaxed));
    if let Some(r) = letterbox(dst, wnd) {
        let res = orig(dev, src, &r, wnd, dirty);
        note_present(res, &r);
        return res;
    }
    orig(dev, src, dst, wnd, dirty)
}

/// Log the first letterboxed frame, and the first failure.
fn note_present(res: i32, r: &Rect) {
    static OK: AtomicBool = AtomicBool::new(false);
    static FAIL: AtomicBool = AtomicBool::new(false);
    if res >= 0 && !OK.swap(true, Ordering::Relaxed) {
        crate::log(&format!("display: letterboxed to {}x{} at {},{}", r.r - r.l, r.b - r.t, r.l, r.t));
    } else if res < 0 && !FAIL.swap(true, Ordering::Relaxed) {
        crate::log(&format!("display: letterboxed Present failed {:#x}", res as u32));
    }
}

static ORIG_SC_PRESENT: AtomicUsize = AtomicUsize::new(0);
type ScPresentFn = unsafe extern "system" fn(*mut c_void, *const Rect, *const Rect, Hwnd, *const c_void, u32) -> i32;

/// The letterbox rectangle, when the picture should be letterboxed right now.
unsafe fn letterbox(dst: *const Rect, wnd: Hwnd) -> Option<Rect> {
    let h = HWND.load(Ordering::Relaxed);
    let (bw, bh) = bb();
    if !dst.is_null() || !COPY.load(Ordering::Relaxed) || !BORDERLESS.load(Ordering::Relaxed) || !(wnd == 0 || wnd == h) || h == 0 || bw <= 0 {
        return None;
    }
    let (cw, ch) = real_client(h);
    let (ox, oy, dw, dh) = view(bw, bh, cw, ch);
    if (ox, oy) == (0, 0) {
        return None;
    }
    Some(Rect { l: ox, t: oy, r: ox + dw, b: oy + dh })
}

unsafe extern "system" fn hook_sc_present(sc: *mut c_void, src: *const Rect, dst: *const Rect, wnd: Hwnd, dirty: *const c_void, flags: u32) -> i32 {
    let orig: ScPresentFn = std::mem::transmute(ORIG_SC_PRESENT.load(Ordering::Relaxed));
    match letterbox(dst, wnd) {
        Some(r) => {
            let res = orig(sc, src, &r, wnd, dirty, flags);
            note_present(res, &r);
            res
        }
        None => orig(sc, src, dst, wnd, dirty, flags),
    }
}

type GetSwapChainFn = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32;
type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;

/// The game may present through the device's swap chain; hook that too.
unsafe fn hook_swapchain(dev: *mut c_void) {
    let vt = *(dev as *const *const usize);
    let get: GetSwapChainFn = std::mem::transmute(*vt.add(14));
    let mut sc: *mut c_void = std::ptr::null_mut();
    if get(dev, 0, &mut sc) == 0 && !sc.is_null() {
        patch_vtable(sc, 3, hook_sc_present as *const () as usize, &ORIG_SC_PRESENT);
        let svt = *(sc as *const *const usize);
        let release: ReleaseFn = std::mem::transmute(*svt.add(2));
        release(sc);
    }
}

type CreateDeviceFn = unsafe extern "system" fn(*mut c_void, u32, u32, Hwnd, u32, *mut PresentParams, *mut *mut c_void) -> i32;

unsafe extern "system" fn hook_createdevice(d3d: *mut c_void, adapter: u32, kind: u32, focus: Hwnd, flags: u32, pp: *mut PresentParams, out: *mut *mut c_void) -> i32 {
    let orig: CreateDeviceFn = std::mem::transmute(ORIG_CREATEDEVICE.load(Ordering::Relaxed));
    let saved = if pp.is_null() { None } else { Some(((*pp).swap_effect, (*pp).count)) };
    let was_full = windowize(pp);
    let window = if !pp.is_null() && (*pp).window != 0 { (*pp).window } else { focus };
    let mut r = orig(d3d, adapter, kind, focus, flags, pp, out);
    if r < 0 && COPY.load(Ordering::Relaxed) && saved.is_some() {
        let (se, n) = saved.unwrap();
        (*pp).swap_effect = se;
        (*pp).count = n;
        COPY.store(false, Ordering::Relaxed);
        crate::log(&format!("display: CreateDevice with COPY failed {:#x}; stretching instead", r as u32));
        r = orig(d3d, adapter, kind, focus, flags, pp, out);
    }
    if r == 0 && !out.is_null() && !(*out).is_null() {
        patch_vtable(*out, 16, hook_reset as *const () as usize, &ORIG_RESET);
        patch_vtable(*out, 17, hook_present as *const () as usize, &ORIG_PRESENT);
        hook_swapchain(*out);
        BORDERLESS.store(was_full, Ordering::Relaxed);
        hook_window_apis();
        manage(window);
        if was_full {
            apply();
        }
        let (w, h) = bb();
        crate::log(&format!("display: {}x{} device, {}", w, h, if was_full { "windowed fullscreen (Alt+Enter for a window)" } else { "window (Alt+Enter for fullscreen)" }));
    } else if r != 0 {
        crate::log(&format!("display: CreateDevice failed {:#x}", r as u32));
    }
    r
}

type Create9Fn = unsafe extern "system" fn(u32) -> *mut c_void;

unsafe extern "system" fn hook_create9(sdk: u32) -> *mut c_void {
    let orig: Create9Fn = std::mem::transmute(ORIG_CREATE9.load(Ordering::Relaxed));
    let d3d = orig(sdk);
    if !d3d.is_null() {
        patch_vtable(d3d, 16, hook_createdevice as *const () as usize, &ORIG_CREATEDEVICE);
    }
    d3d
}

unsafe fn hook_window_apis() {
    static DONE: AtomicBool = AtomicBool::new(false);
    let user32 = GetModuleHandleA(b"user32.dll\0".as_ptr());
    let list: [(&[u8], &AtomicUsize, usize); 3] = [
        (b"GetClientRect\0", &ORIG_GETCLIENTRECT, hook_getclientrect as *const () as usize),
        (b"ScreenToClient\0", &ORIG_SCREENTOCLIENT, hook_screentoclient as *const () as usize),
        (b"ClientToScreen\0", &ORIG_CLIENTTOSCREEN, hook_clienttoscreen as *const () as usize),
    ];
    if !DONE.swap(true, Ordering::Relaxed) {
        for (name, orig, _) in list.iter() {
            orig.store(GetProcAddress(user32, name.as_ptr()), Ordering::Relaxed);
        }
    }
    for m in modules() {
        let h = if m.is_empty() { GetModuleHandleA(std::ptr::null()) } else { GetModuleHandleA(m.as_ptr()) };
        for (_, orig, hook) in list.iter() {
            crate::patch_iat(h, orig.load(Ordering::Relaxed), *hook);
        }
    }
}

/// Patch an export of a loaded DLL so modules that bind to it later get `hook`.
unsafe fn patch_export(module: *mut u8, name: &[u8], hook: usize) -> bool {
    let e_lfanew = *(module.add(0x3c) as *const i32) as usize;
    let opt = module.add(e_lfanew + 24);
    let exp_rva = *(opt.add(96) as *const u32) as usize;
    if exp_rva == 0 {
        return false;
    }
    let exp = module.add(exp_rva) as *const u32;
    let (nnames, funcs, names, ords) = (*exp.add(6) as usize, *exp.add(7) as usize, *exp.add(8) as usize, *exp.add(9) as usize);
    let want = &name[..name.len() - 1];
    for i in 0..nnames {
        let np = module.add(*(module.add(names) as *const u32).add(i) as usize);
        let n = std::ffi::CStr::from_ptr(np as *const i8).to_bytes();
        if n == want {
            let ord = *(module.add(ords) as *const u16).add(i) as usize;
            let slot = (module.add(funcs) as *mut u32).add(ord);
            let mut old = 0u32;
            VirtualProtect(slot as *mut c_void, 4, 0x04, &mut old);
            *slot = (hook as u32).wrapping_sub(module as u32);
            VirtualProtect(slot as *mut c_void, 4, old, &mut old);
            return true;
        }
    }
    false
}

/// Install. `game_modules` are the game's own modules (zero-terminated names; an empty
/// name is the exe) whose window API calls get the mouse scaling.
pub unsafe fn install(game_modules: &'static [&'static [u8]]) {
    let _ = MODULES.set(game_modules);
    TEST.store(std::env::var("MAJ_DISPLAY_TEST").map(|v| v == "1").unwrap_or(false), Ordering::Relaxed);
    let d3d9 = LoadLibraryA(b"d3d9.dll\0".as_ptr());
    let f = GetProcAddress(d3d9, b"Direct3DCreate9\0".as_ptr());
    if f == 0 {
        crate::log("display: d3d9.dll not found; fullscreen left as it is");
        return;
    }
    ORIG_CREATE9.store(f, Ordering::Relaxed);
    let hook = hook_create9 as *const () as usize;
    let exported = patch_export(d3d9, b"Direct3DCreate9\0", hook);
    let mut slots = 0;
    for m in game_modules.iter() {
        let h = if m.is_empty() { GetModuleHandleA(std::ptr::null()) } else { GetModuleHandleA(m.as_ptr()) };
        slots += crate::patch_iat(h, f, hook);
    }
    crate::log(&format!("display: windowed fullscreen ready (export {}, {} import slot(s))", if exported { "patched" } else { "not patched" }, slots));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales() {
        assert_eq!(scale(1920, 3840, 1024), 512);
        assert_eq!(scale(100, 1024, 1024), 100);
        assert_eq!(scale(5, 0, 1024), 5);
        assert_eq!(scale(512, 1024, 3840), 1920);
    }

    #[test]
    fn letterboxes() {
        assert_eq!(view(1024, 768, 3840, 2160), (480, 0, 2880, 2160));
        assert_eq!(view(1920, 1080, 3840, 2160), (0, 0, 3840, 2160));
        assert_eq!(view(1920, 1080, 1024, 768), (0, 96, 1024, 576));
    }

    #[test]
    fn window_fits_the_screen() {
        assert_eq!(windowed_client(1024, 768, 3840, 2100), (1024, 768));
        let (w, h) = windowed_client(3840, 2160, 3840, 2100);
        assert!(h <= 1890 && (w as f64 / h as f64 - 16.0 / 9.0).abs() < 0.01);
    }

    #[test]
    #[cfg(target_pointer_width = "32")]
    fn present_params_layout() {
        assert_eq!(std::mem::size_of::<PresentParams>(), 56);
    }
}
