//! In-game updater.
//!
//! When the game starts, a background thread asks GitHub for the latest release. If it
//! is newer than this build and has the hook DLL attached, the DLL is downloaded,
//! checked (SHA-256 from GitHub's asset digest, PE header, our marker string) and put
//! in place of the running one. A loaded DLL can't be overwritten but it can be renamed,
//! so the running copy moves aside and the new one is used from the next start. Nothing
//! blocks the game, and `update=0` in the ini turns it off.

use sha2::{Digest, Sha256};
use std::ffi::c_void;
use std::path::{Path, PathBuf};

use crate::{log, logf};

pub const REPO: &str = "Syenar/m1online";
/// Release asset with the hook DLL.
pub const ASSET: &str = "m1online.dll";
/// The name the hook is installed under in the game folder.
pub const INSTALLED_AS: &str = "version.dll";
/// Our DLL contains this string (the installer and the updater check it).
pub const MARKER: &[u8] = b"m1online";
/// Also how the installer reads the version of an installed DLL.
pub static VERSION_TAG: &str = concat!("m1online/", env!("CARGO_PKG_VERSION"));

#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(agent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> *mut c_void;
    fn WinHttpConnect(s: *mut c_void, host: *const u16, port: u16, reserved: u32) -> *mut c_void;
    fn WinHttpOpenRequest(c: *mut c_void, verb: *const u16, path: *const u16, ver: *const u16, referrer: *const u16, accept: *const *const u16, flags: u32) -> *mut c_void;
    fn WinHttpSendRequest(r: *mut c_void, headers: *const u16, hlen: u32, opt: *const c_void, olen: u32, total: u32, ctx: usize) -> i32;
    fn WinHttpReceiveResponse(r: *mut c_void, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(r: *mut c_void, level: u32, name: *const u16, buf: *mut c_void, len: *mut u32, index: *mut u32) -> i32;
    fn WinHttpReadData(r: *mut c_void, buf: *mut c_void, len: u32, read: *mut u32) -> i32;
    fn WinHttpCloseHandle(h: *mut c_void) -> i32;
    fn WinHttpSetTimeouts(h: *mut c_void, resolve: i32, connect: i32, send: i32, recv: i32) -> i32;
}

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// HTTPS GET, following redirects (WinHTTP does that by default). Returns status, body.
pub fn https_get(url: &str, max: usize) -> Result<(u32, Vec<u8>), String> {
    let rest = url.strip_prefix("https://").ok_or("not https")?;
    let (host, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    unsafe {
        let agent = w(VERSION_TAG);
        let s = WinHttpOpen(agent.as_ptr(), 4 /*AUTOMATIC_PROXY*/, std::ptr::null(), std::ptr::null(), 0);
        if s.is_null() {
            return Err("WinHttpOpen failed".into());
        }
        WinHttpSetTimeouts(s, 10_000, 10_000, 15_000, 30_000);
        let c = WinHttpConnect(s, w(host).as_ptr(), 443, 0);
        let r = if c.is_null() { std::ptr::null_mut() } else {
            WinHttpOpenRequest(c, w("GET").as_ptr(), w(&path).as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0x0080_0000 /*SECURE*/)
        };
        let close = |r: *mut c_void| {
            if !r.is_null() { WinHttpCloseHandle(r); }
            if !c.is_null() { WinHttpCloseHandle(c); }
            WinHttpCloseHandle(s);
        };
        if r.is_null() {
            close(r);
            return Err("could not open request".into());
        }
        let hdrs = w("Accept: application/vnd.github+json\r\n");
        if WinHttpSendRequest(r, hdrs.as_ptr(), u32::MAX, std::ptr::null(), 0, 0, 0) == 0 || WinHttpReceiveResponse(r, std::ptr::null_mut()) == 0 {
            close(r);
            return Err("no response".into());
        }
        let mut status = 0u32;
        let mut len = 4u32;
        WinHttpQueryHeaders(r, 19 /*STATUS_CODE*/ | 0x2000_0000 /*FLAG_NUMBER*/, std::ptr::null(), &mut status as *mut u32 as *mut c_void, &mut len, std::ptr::null_mut());
        let mut body = Vec::new();
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let mut n = 0u32;
            if WinHttpReadData(r, chunk.as_mut_ptr() as *mut c_void, chunk.len() as u32, &mut n) == 0 {
                close(r);
                return Err("read failed".into());
            }
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n as usize]);
            if body.len() > max {
                close(r);
                return Err("too large".into());
            }
        }
        close(r);
        Ok((status, body))
    }
}

/// "v1.2.3" / "1.2.3" -> (1, 2, 3)
pub fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let mut it = v.split(['.', '-', '+']).map(|x| x.parse::<u32>());
    Some((it.next()?.ok()?, it.next().and_then(|x| x.ok()).unwrap_or(0), it.next().and_then(|x| x.ok()).unwrap_or(0)))
}

/// The string value of `"key": "..."` that follows `from` in a JSON text. Enough for
/// GitHub's release JSON without a JSON parser.
pub fn json_str_after<'a>(json: &'a str, from: usize, key: &str) -> Option<(usize, &'a str)> {
    let pat = format!("\"{key}\"");
    let i = from + json.get(from..)?.find(&pat)? + pat.len();
    let rest = &json[i..];
    let q = rest.find('"')?;
    if rest[..q].trim() != ":" {
        // value isn't a string (null, number): no match here
        return None;
    }
    let start = i + q + 1;
    let end = start + json[start..].find('"')?;
    Some((end, &json[start..end]))
}

pub struct Release {
    pub tag: String,
    pub url: String,
    pub sha256: Option<String>,
}

/// Newest published release (pre-releases included: they are how this project ships)
/// and the download of `asset` in it.
pub fn latest_release(repo: &str, asset: &str) -> Result<Release, String> {
    let (status, body) = https_get(&format!("https://api.github.com/repos/{repo}/releases?per_page=5"), 4 << 20)?;
    if status != 200 {
        return Err(format!("GitHub answered {status}"));
    }
    parse_latest(&String::from_utf8_lossy(&body), asset)
}

/// From GitHub's release list JSON (newest first), the first release and its `asset`.
pub fn parse_latest(json: &str, asset: &str) -> Result<Release, String> {
    let compact: String = json.chars().filter(|c| !c.is_whitespace()).collect();
    // A release's assets come after its tag_name and before the next release's.
    let first = compact.find("\"tag_name\"").ok_or("no releases yet")?;
    let next = compact[first + 10..].find("\"tag_name\"").map(|i| first + 10 + i).unwrap_or(compact.len());
    let rel = &compact[first..next];
    let (_, tag) = json_str_after(rel, 0, "tag_name").ok_or("no tag in release")?;
    let name_pat = format!("\"name\":\"{asset}\"");
    let at = rel.find(&name_pat).ok_or(format!("release {tag} has no {asset}"))?;
    // The asset object starts at the nearest {"url" before its name, and ends after its
    // browser_download_url (the nested uploader object comes before that).
    let start = rel[..at].rfind("{\"url\"").unwrap_or(at);
    let tail = &rel[at..];
    let end = tail
        .find("\"browser_download_url\"")
        .and_then(|i| tail[i..].find('}').map(|j| i + j))
        .unwrap_or(tail.len());
    let block = &rel[start..at + end];
    let url = json_str_after(block, 0, "browser_download_url").map(|x| x.1.to_string()).ok_or("no download url")?;
    let sha256 = json_str_after(block, 0, "digest").and_then(|x| x.1.strip_prefix("sha256:").map(|s| s.to_ascii_lowercase()));
    Ok(Release { tag: tag.to_string(), url, sha256 })
}

pub fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// A plausible build of our DLL: a 32-bit PE with our marker in it.
pub fn looks_like_ours(b: &[u8]) -> bool {
    if b.len() < 4096 || &b[..2] != b"MZ" {
        return false;
    }
    let pe = u32::from_le_bytes([b[0x3c], b[0x3d], b[0x3e], b[0x3f]]) as usize;
    if b.len() < pe + 6 || &b[pe..pe + 4] != b"PE\0\0" || u16::from_le_bytes([b[pe + 4], b[pe + 5]]) != 0x14c {
        return false;
    }
    b.windows(MARKER.len()).any(|x| x == MARKER)
}

/// Put `new` in place of the (possibly running) DLL at `target`.
pub fn swap_in(target: &Path, new: &[u8]) -> std::io::Result<()> {
    let staged = target.with_extension("dll.new");
    let old = target.with_extension("dll.old");
    std::fs::write(&staged, new)?;
    let _ = std::fs::remove_file(&old);
    std::fs::rename(target, &old)?;
    if let Err(e) = std::fs::rename(&staged, target) {
        let _ = std::fs::rename(&old, target);
        return Err(e);
    }
    Ok(())
}

fn status_file() -> PathBuf {
    crate::game_dir().join("m1online-update.txt")
}

/// Check, download and stage an update. Returns the new version when one was installed.
pub fn run_once() -> Result<Option<String>, String> {
    let me = parse_version(env!("CARGO_PKG_VERSION")).unwrap_or((0, 0, 0));
    let rel = latest_release(REPO, ASSET)?;
    let theirs = parse_version(&rel.tag).ok_or(format!("odd version tag {}", rel.tag))?;
    if theirs <= me {
        return Ok(None);
    }
    logf!("update {} found; downloading", rel.tag);
    let (status, dll) = https_get(&rel.url, 32 << 20)?;
    if status != 200 {
        return Err(format!("download answered {status}"));
    }
    if let Some(want) = &rel.sha256 {
        let got = sha256_hex(&dll);
        if &got != want {
            return Err(format!("download is damaged (sha256 {got}, expected {want})"));
        }
    }
    if !looks_like_ours(&dll) {
        return Err("download is not an m1online DLL".into());
    }
    let target = crate::game_dir().join(INSTALLED_AS);
    if !std::fs::read(&target).map(|b| looks_like_ours(&b)).unwrap_or(false) {
        return Err(format!("{} in the game folder isn't ours; leaving it alone", INSTALLED_AS));
    }
    swap_in(&target, &dll).map_err(|e| format!("could not replace {INSTALLED_AS}: {e}"))?;
    Ok(Some(rel.tag))
}

pub fn start() {
    // Tidy up after a previous update.
    let _ = std::fs::remove_file(crate::game_dir().join(INSTALLED_AS).with_extension("dll.old"));
    if !crate::load_config().update {
        return;
    }
    std::thread::spawn(|| {
        // Let the game get going first.
        std::thread::sleep(std::time::Duration::from_secs(3));
        let msg = match run_once() {
            Ok(Some(tag)) => {
                logf!("updated to {tag}; it takes effect the next time the game starts");
                format!("updated to {tag}; restart the game to use it\n")
            }
            Ok(None) => {
                log("up to date");
                return;
            }
            Err(e) => {
                logf!("update check: {e}");
                return;
            }
        };
        let _ = std::fs::write(status_file(), msg);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("v0.2.10"), Some((0, 2, 10)));
        assert_eq!(parse_version("1.0"), Some((1, 0, 0)));
        assert!(parse_version("v0.10.0") > parse_version("v0.9.9"));
        assert_eq!(parse_version("latest"), None);
    }

    #[test]
    fn release_json() {
        let j = r#"[{"url": "x", "author": {"url": "u"}, "tag_name": "v0.2.0", "prerelease": true, "assets": [
          {"url": "https://api.github.com/a/1", "name": "M1OnlineSetup.exe", "uploader": {"url": "y"}, "digest": "sha256:aa", "browser_download_url": "https://github.com/x/setup.exe"},
          {"url": "https://api.github.com/a/2", "name": "m1online.dll", "uploader": {"url": "y"}, "digest": "sha256:BB", "browser_download_url": "https://github.com/x/m1online.dll"}]},
          {"url": "z", "tag_name": "v0.1.0", "assets": [{"url": "w", "name": "m1online.dll", "browser_download_url": "https://github.com/old.dll"}]}]"#;
        let r = parse_latest(j, "m1online.dll").unwrap();
        assert_eq!((r.tag.as_str(), r.url.as_str(), r.sha256.as_deref()), ("v0.2.0", "https://github.com/x/m1online.dll", Some("bb")));
        let r = parse_latest(j, "M1OnlineSetup.exe").unwrap();
        assert_eq!(r.url, "https://github.com/x/setup.exe");
        assert!(parse_latest(j, "other.dll").is_err());
        assert!(parse_latest("[]", "m1online.dll").is_err());
    }

    /// Talks to GitHub: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_github() {
        let r = latest_release("Syenar/m2online", "M2OnlineSetup.exe").unwrap();
        assert!(parse_version(&r.tag).is_some() && r.url.starts_with("https://github.com/"), "{} {}", r.tag, r.url);
        let (status, body) = https_get(&r.url, 200 << 20).unwrap();
        assert_eq!(status, 200);
        assert_eq!(&body[..2], b"MZ");
        if let Some(want) = r.sha256 {
            assert_eq!(sha256_hex(&body), want);
        }
    }

    #[test]
    fn swap_keeps_old_copy_aside() {
        let d = std::env::temp_dir().join(format!("m1o-swap-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let t = d.join("version.dll");
        std::fs::write(&t, b"old").unwrap();
        swap_in(&t, b"new").unwrap();
        assert_eq!(std::fs::read(&t).unwrap(), b"new");
        assert_eq!(std::fs::read(t.with_extension("dll.old")).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn json_null_is_not_a_string() {
        assert!(json_str_after(r#"{"digest":null,"x":"y"}"#, 0, "digest").is_none());
    }
}
