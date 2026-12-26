//! Automatic updates from GitHub Releases.
//!
//! The updater asks the GitHub API for the latest release of one repository
//! (`owner/repo`), compares the release tag with this build's version and,
//! when the release is newer, downloads its `ringclip.exe` asset over HTTPS
//! with WinHTTP, swaps the running program in place and restarts it.
//!
//! The repository comes from the `update_repo` config field, or from the
//! `RINGCLIP_UPDATE_REPO` build-time variable (the release workflow sets it
//! to the repository that built the app). With no repository set, updates
//! stay off and no network request is made.

use crate::engine::EngineCommand;
use ringclip_ui::{NoticeKind, Notifier};
use serde_json::Value;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_ACCESS_RIGHTS, WaitForSingleObject};

/// `SYNCHRONIZE` access right: wait for a process handle to be signaled.
const SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);

const API_HOST: &str = "api.github.com";
const USER_AGENT: &str = "ringclip-updater";
/// WinHTTP access type: use the system proxy settings (Windows 8.1 and later).
const ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
/// WinHTTP request flag for HTTPS.
const FLAG_SECURE: u32 = 0x0080_0000;
/// `WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER`.
const QUERY_STATUS_CODE_NUMBER: u32 = 19 | 0x2000_0000;
/// `WINHTTP_QUERY_CONTENT_LENGTH | WINHTTP_QUERY_FLAG_NUMBER`.
const QUERY_CONTENT_LENGTH_NUMBER: u32 = 5 | 0x2000_0000;
/// Largest update file accepted (bytes), to protect RAM and disk.
const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

#[link(name = "winhttp")]
unsafe extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        bypass: *const u16,
        flags: u32,
    ) -> *mut c_void;
    fn WinHttpConnect(
        session: *mut c_void,
        server: *const u16,
        port: u16,
        reserved: u32,
    ) -> *mut c_void;
    fn WinHttpOpenRequest(
        connect: *mut c_void,
        verb: *const u16,
        path: *const u16,
        version: *const u16,
        accept_types: *const *const u16,
        accept_types_ptr: *mut *const u16,
        flags: u32,
    ) -> *mut c_void;
    fn WinHttpSendRequest(
        request: *mut c_void,
        headers: *const u16,
        headers_len: u32,
        optional: *const c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: *mut c_void,
        info_level: u32,
        name: *const u16,
        buffer: *mut c_void,
        buffer_len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpQueryDataAvailable(request: *mut c_void, available: *mut u32) -> i32;
    fn WinHttpReadData(
        request: *mut c_void,
        buffer: *mut c_void,
        to_read: u32,
        read: *mut u32,
    ) -> i32;
    fn WinHttpSetTimeouts(
        handle: *mut c_void,
        resolve_timeout: i32,
        connect_timeout: i32,
        send_timeout: i32,
        receive_timeout: i32,
    ) -> i32;
    fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
}

/// Owns a WinHTTP handle and closes it on drop.
struct HttpHandle(*mut c_void);

impl Drop for HttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last_error(context: &str) -> String {
    format!("{context}: {}", std::io::Error::last_os_error())
}

/// One GitHub release as returned by `GET /repos/{owner}/{repo}/releases/latest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Tag name, for example `v0.2.0`.
    pub tag: String,
    /// Download URL of the Windows program asset, when the release has one.
    pub asset_url: Option<String>,
    /// Optional expected SHA-256 hex digest parsed from the release notes.
    pub sha256: Option<String>,
}

/// Repository used for updates: the config value when set, else the
/// repository that built this executable (release workflow), else none.
pub fn update_repo(config_repo: &str) -> String {
    let from_config = config_repo.trim();
    if !from_config.is_empty() {
        return from_config.to_string();
    }
    option_env!("RINGCLIP_UPDATE_REPO")
        .unwrap_or("")
        .trim()
        .to_string()
}

/// Checks and installs an update in a background thread.
///
/// `manual` is true for the tray menu item: up-to-date and error results are
/// shown as notifications. Automatic startup checks stay silent unless an
/// update is found.
pub fn spawn_check(
    repo: String,
    manual: bool,
    notifier: Notifier,
    tx: Sender<EngineCommand>,
) {
    let worker_notifier = notifier.clone();
    let spawned = std::thread::Builder::new()
        .name("ringclip-update".into())
        .spawn(move || {
            if let Err(e) = check_and_apply(&repo, manual, &worker_notifier, &tx) {
                tracing::warn!(error = %e, "update check failed");
                worker_notifier.clear_progress();
                if manual {
                    worker_notifier.notify(
                        NoticeKind::Warning,
                        "Update check failed",
                        &e,
                    );
                }
            }
        });
    if let Err(e) = spawned {
        tracing::warn!("cannot start the update thread: {e}");
        if manual {
            notifier.notify(
                NoticeKind::Error,
                "Update check failed",
                &format!("cannot start the update thread: {e}"),
            );
        }
    }
}

/// Checks the latest release and applies it when it is newer than this build.
pub fn check_and_apply(
    repo: &str,
    manual: bool,
    notifier: &Notifier,
    tx: &Sender<EngineCommand>,
) -> Result<(), String> {
    let current = env!("CARGO_PKG_VERSION");
    if manual {
        notifier.progress("Updating ringclip", "Checking for updates...", None);
    }
    let release = latest_release(repo)?;
    if manual {
        notifier.clear_progress();
    }
    let current_v = parse_version(current).unwrap_or((0, 0, 0));
    let latest_v = parse_version(&release.tag)
        .ok_or_else(|| format!("cannot read a version from release tag \"{}\"", release.tag))?;
    tracing::info!(
        repo,
        current,
        latest = %release.tag,
        "update check finished"
    );
    if latest_v <= current_v {
        if manual {
            notifier.notify(
                NoticeKind::Info,
                "ringclip is up to date",
                &format!("You have version {current}."),
            );
        }
        return Ok(());
    }
    let Some(url) = release.asset_url else {
        let msg = format!(
            "Release {} has no ringclip.exe file to download.",
            release.tag
        );
        tracing::warn!(repo, "{}", msg);
        if manual {
            notifier.notify(NoticeKind::Warning, "Update not available", &msg);
        }
        return Ok(());
    };
    tracing::info!(repo, latest = %release.tag, "downloading update");
    let download_body = format!("Downloading version {}...", release.tag);
    notifier.progress("Updating ringclip", &download_body, Some(0.0));
    let mut last_percent = -99i32;
    let bytes = http_get(
        &url,
        &format!("User-Agent: {USER_AGENT}\r\n"),
        &mut |done, total| {
            let percent = total
                .filter(|&t| t > 0)
                .map(|t| ((done.min(t) * 100) / t) as i32);
            let key = percent.unwrap_or(-1);
            if key == last_percent {
                return;
            }
            last_percent = key;
            let body = match percent {
                Some(p) => format!("Downloading version {}... {p}%", release.tag),
                None => download_body.clone(),
            };
            let fraction = total.map(|t| {
                if t > 0 {
                    (done as f32 / t as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                }
            });
            notifier.progress("Updating ringclip", &body, fraction);
        },
    )?;
    if bytes.len() <= 100_000 || !bytes.starts_with(b"MZ") {
        return Err("the downloaded update is not a valid Windows program".into());
    }
    if let Some(expected) = &release.sha256 {
        notifier.progress(
            "Updating ringclip",
            &format!("Verifying version {}...", release.tag),
            None,
        );
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "update checksum mismatch for {} (expected {}, got {actual})",
                release.tag,
                expected.to_ascii_lowercase()
            ));
        }
        tracing::info!(latest = %release.tag, sha256 = %actual, "update checksum verified");
    } else {
        tracing::warn!(latest = %release.tag, "release notes contain no SHA-256 checksum; skipping verification");
    }
    notifier.progress(
        "Updating ringclip",
        &format!("Installing version {}...", release.tag),
        None,
    );
    let dir = update_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let new_exe = dir.join("ringclip-new.exe");
    std::fs::write(&new_exe, &bytes)
        .map_err(|e| format!("cannot write {}: {e}", new_exe.display()))?;
    install_and_restart(&new_exe, &release.tag)?;
    tracing::info!(
        repo,
        latest = %release.tag,
        "update installed; restarting"
    );
    // Clean shutdown: stop the engine, then close the tray window. The new
    // process waits for this process id before it takes the single-instance
    // mutex.
    let _ = tx.send(EngineCommand::Shutdown);
    notifier.quit();
    Ok(())
}

/// Fetches release metadata for the latest published release of `repo`.
pub fn latest_release(repo: &str) -> Result<Release, String> {
    let (owner, name) = parse_repo(repo)?;
    let url = format!("https://{API_HOST}/repos/{owner}/{name}/releases/latest");
    let headers = format!(
        "User-Agent: {USER_AGENT}\r\nAccept: application/vnd.github+json\r\n"
    );
    let body = http_get(&url, &headers, &mut |_, _| {}).map_err(|e| {
        if e == "HTTP 404" {
            "no published release found for this repository".to_string()
        } else {
            e
        }
    })?;
    let text = String::from_utf8(body)
        .map_err(|_| "the release information is not valid text".to_string())?;
    parse_release(&text)
}

/// Splits `owner/repo` into its two parts and rejects unusable names.
fn parse_repo(repo: &str) -> Result<(String, String), String> {
    let repo = repo.trim();
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| format!("\"{repo}\" is not a GitHub repository (use owner/repo)"))?;
    let good = |part: &str| {
        !part.is_empty()
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !good(owner) || !good(name) {
        return Err(format!(
            "\"{repo}\" is not a GitHub repository (use owner/repo)"
        ));
    }
    Ok((owner.to_string(), name.to_string()))
}

/// Reads the fields the updater needs from the GitHub release JSON.
fn parse_release(json: &str) -> Result<Release, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|e| format!("cannot read release information: {e}"))?;
    let tag = value
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "the release has no tag name".to_string())?
        .trim()
        .to_string();
    if tag.is_empty() {
        return Err("the release has no tag name".into());
    }
    let mut exact: Option<String> = None;
    let mut any_exe: Option<String> = None;
    if let Some(assets) = value.get("assets").and_then(Value::as_array) {
        for asset in assets {
            let name = asset.get("name").and_then(Value::as_str).unwrap_or("");
            let url = asset
                .get("browser_download_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            if url.is_empty() {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if lower == "ringclip.exe" {
                exact = Some(url.to_string());
                break;
            }
            if any_exe.is_none() && lower.starts_with("ringclip") && lower.ends_with(".exe") {
                any_exe = Some(url.to_string());
            }
        }
    }
    let sha256 = value
        .get("body")
        .and_then(Value::as_str)
        .and_then(extract_sha256);
    Ok(Release {
        tag,
        asset_url: exact.or(any_exe),
        sha256,
    })
}

/// Extracts a 64-character SHA-256 hex digest from GitHub release notes.
fn extract_sha256(body: &str) -> Option<String> {
    for line in body.lines() {
        let lower = line.to_ascii_lowercase();
        if !lower.contains("sha-256") && !lower.contains("sha256") {
            continue;
        }
        for token in line.split(|c: char| !c.is_ascii_hexdigit()) {
            if token.len() == 64 {
                return Some(token.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Computes the lowercase hex SHA-256 digest of `data` (FIPS 180-4).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut w = [0u32; 64];
    for chunk in msg.chunks_exact(64) {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *slot = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

/// Parses a version such as `v0.2.0` or `1.2.3-beta` into (major, minor, patch).
pub fn parse_version(text: &str) -> Option<(u64, u64, u64)> {
    let text = text.trim().trim_start_matches(['v', 'V']);
    let core = text.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let mut nums = [0u64; 3];
    let mut count = 0;
    for part in parts.by_ref() {
        if count == 3 || part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        nums[count] = part.parse().ok()?;
        count += 1;
    }
    if count == 0 {
        return None;
    }
    Some((nums[0], nums[1], nums[2]))
}

struct UrlParts {
    host: String,
    port: u16,
    path: String,
    secure: bool,
}

fn parse_url(url: &str) -> Result<UrlParts, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("unsupported update address: {url}"))?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "https" => true,
        "http" => false,
        _ => return Err(format!("unsupported update address: {url}")),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .map_err(|_| format!("invalid port in update address: {url}"))?,
        ),
        None => (authority, if secure { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err(format!("invalid update address: {url}"));
    }
    Ok(UrlParts {
        host: host.to_string(),
        port,
        path: path.to_string(),
        secure,
    })
}

/// Downloads `url` with WinHTTP. Redirects (including the GitHub asset
/// redirect) are followed automatically. Returns an error for any status
/// other than 200. `on_progress` is called with the bytes received so far and
/// the total size when the server sends a content length.
fn http_get(
    url: &str,
    headers: &str,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<Vec<u8>, String> {
    let parts = parse_url(url)?;
    let agent = wide(USER_AGENT);
    let session = HttpHandle(unsafe {
        WinHttpOpen(
            agent.as_ptr(),
            ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err(last_error("WinHttpOpen"));
    }
    unsafe {
        // 10 s to resolve and connect, 15 s to send, 30 s between reads.
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, 30_000);
    }
    let host = wide(&parts.host);
    let connect = HttpHandle(unsafe { WinHttpConnect(session.0, host.as_ptr(), parts.port, 0) });
    if connect.0.is_null() {
        return Err(last_error("WinHttpConnect"));
    }
    let verb = wide("GET");
    let path = wide(&parts.path);
    let flags = if parts.secure { FLAG_SECURE } else { 0 };
    let request = HttpHandle(unsafe {
        WinHttpOpenRequest(
            connect.0,
            verb.as_ptr(),
            path.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            flags,
        )
    });
    if request.0.is_null() {
        return Err(last_error("WinHttpOpenRequest"));
    }
    let header_w = wide(headers);
    let ok = unsafe {
        WinHttpSendRequest(
            request.0,
            header_w.as_ptr(),
            u32::MAX, // header string is null-terminated
            std::ptr::null(),
            0,
            0,
            0,
        )
    };
    if ok == 0 {
        return Err(last_error("WinHttpSendRequest"));
    }
    let ok = unsafe { WinHttpReceiveResponse(request.0, std::ptr::null_mut()) };
    if ok == 0 {
        return Err(last_error("WinHttpReceiveResponse"));
    }
    let mut status = 0u32;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        WinHttpQueryHeaders(
            request.0,
            QUERY_STATUS_CODE_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut status_len,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(last_error("WinHttpQueryHeaders"));
    }
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let mut total_len: u64 = 0;
    let mut total_size = std::mem::size_of::<u64>() as u32;
    let have_total = unsafe {
        WinHttpQueryHeaders(
            request.0,
            QUERY_CONTENT_LENGTH_NUMBER,
            std::ptr::null(),
            &mut total_len as *mut u64 as *mut c_void,
            &mut total_size,
            std::ptr::null_mut(),
        )
    } != 0
        && total_len > 0;
    let total = if have_total { Some(total_len) } else { None };
    let mut body: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut available = 0u32;
        let ok = unsafe { WinHttpQueryDataAvailable(request.0, &mut available) };
        if ok == 0 {
            return Err(last_error("WinHttpQueryDataAvailable"));
        }
        if available == 0 {
            break;
        }
        let to_read = available.min(buf.len() as u32);
        let mut read = 0u32;
        let ok = unsafe {
            WinHttpReadData(
                request.0,
                buf.as_mut_ptr() as *mut c_void,
                to_read,
                &mut read,
            )
        };
        if ok == 0 {
            return Err(last_error("WinHttpReadData"));
        }
        if read == 0 {
            break;
        }
        if body.len() + read as usize > MAX_DOWNLOAD_BYTES {
            return Err("the update file is too large".into());
        }
        body.extend_from_slice(&buf[..read as usize]);
        on_progress(body.len() as u64, total);
    }
    Ok(body)
}

/// Folder for temporary update downloads under the user's local app data.
fn update_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("ringclip")
        .join("update")
}

/// Side-by-side name of the previous executable (`ringclip.exe.old`).
fn old_exe_path(current: &Path) -> PathBuf {
    let mut name = current.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    current.with_file_name(name)
}

/// Swaps `new_exe` in for the running program and starts the new version.
///
/// Windows cannot overwrite a running `.exe`, but it can rename it. So the
/// current program is renamed to `<name>.old`, the new file takes its place
/// and a new process starts with `--wait-pid <old pid>`. If starting the new
/// process fails, the old program is restored.
fn install_and_restart(new_exe: &Path, tag: &str) -> Result<(), String> {
    let current = std::env::current_exe()
        .map_err(|e| format!("cannot find the ringclip program: {e}"))?;
    let old = old_exe_path(&current);
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
    std::fs::rename(&current, &old)
        .map_err(|e| format!("cannot move the current program aside: {e}"))?;
    if let Err(e) = std::fs::copy(new_exe, &current) {
        let _ = std::fs::rename(&old, &current);
        return Err(format!("cannot install the update: {e}"));
    }
    // Keep the downloaded file for inspection.
    tracing::info!(path = %current.display(), new_exe = %new_exe.display(), "spawning updated executable");
    let pid = std::process::id().to_string();
    let current_str = current.to_string_lossy().to_string();
    // Use `cmd /c start` to launch the new instance detached. CreateProcess
    // returns ERROR_NOT_SUPPORTED (50) for the in-place swap in this app, but
    // `start` launches the same image reliably.
    let status = std::process::Command::new("cmd")
        .args([
            "/c",
            "start",
            "",
            &current_str,
            "--wait-pid",
            &pid,
            "--updated",
            tag,
        ])
        .status();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => {
            let _ = std::fs::remove_file(&current);
            let _ = std::fs::rename(&old, &current);
            Err(format!("cannot start the new version: cmd exited with {s}"))
        }
        Err(e) => {
            let _ = std::fs::remove_file(&current);
            let _ = std::fs::rename(&old, &current);
            Err(format!("cannot start the new version: {e}"))
        }
    }
}

/// Startup work for the updater: when started by an update, waits for the old
/// process to exit first so the single-instance check passes, then removes the
/// leftover `.old` executable and temporary `ringclip-new.exe` download.
/// Returns the version tag passed with `--updated` when this launch came from
/// an update.
pub fn prepare_startup() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid) = args.get(pos + 1).and_then(|s| s.parse::<u32>().ok()) {
            tracing::info!(pid, "waiting for the previous ringclip process to exit");
            unsafe {
                if let Ok(handle) = OpenProcess(SYNCHRONIZE, false, pid) {
                    let _ = WaitForSingleObject(handle, 10_000);
                    let _ = CloseHandle(handle);
                }
            }
            // Give the OS time to release the single-instance mutex and file handle.
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    if let Ok(current) = std::env::current_exe() {
        let _ = std::fs::remove_file(old_exe_path(&current));
    }
    let _ = std::fs::remove_file(update_dir().join("ringclip-new.exe"));
    args.iter()
        .position(|a| a == "--updated")
        .and_then(|pos| args.get(pos + 1))
        .map(|tag| tag.trim().to_string())
        .filter(|tag| !tag.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_compared_numerically() {
        assert_eq!(parse_version("v0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version("1.10.3-beta.1"), Some((1, 10, 3)));
        assert_eq!(parse_version("2"), Some((2, 0, 0)));
        assert_eq!(parse_version("v0.1"), Some((0, 1, 0)));
        assert_eq!(parse_version("nightly"), None);
        assert_eq!(parse_version("1..2"), None);
        assert!(parse_version("0.2.0").unwrap() > parse_version("0.1.9").unwrap());
        assert!(parse_version("0.10.0").unwrap() > parse_version("0.9.9").unwrap());
    }

    #[test]
    fn repository_names_are_validated() {
        assert_eq!(
            parse_repo("someuser/ringclip").unwrap(),
            ("someuser".to_string(), "ringclip".to_string())
        );
        assert!(parse_repo("ringclip").is_err());
        assert!(parse_repo("a/b/c").is_err());
        assert!(parse_repo("bad user/ringclip").is_err());
        assert!(parse_repo("user/").is_err());
    }

    #[test]
    fn release_json_picks_the_windows_program_asset() {
        let json = r#"{
            "tag_name": "v0.3.0",
            "assets": [
                {"name": "README.md", "browser_download_url": "https://example.com/README.md"},
                {"name": "ringclip.exe", "browser_download_url": "https://example.com/ringclip.exe"}
            ]
        }"#;
        let rel = parse_release(json).unwrap();
        assert_eq!(rel.tag, "v0.3.0");
        assert_eq!(rel.asset_url.as_deref(), Some("https://example.com/ringclip.exe"));

        let json = r#"{"tag_name": "v0.4.0", "assets": []}"#;
        let rel = parse_release(json).unwrap();
        assert_eq!(rel.tag, "v0.4.0");
        assert_eq!(rel.asset_url, None);

        assert!(parse_release(r#"{"assets": []}"#).is_err());
    }

    #[test]
    fn update_addresses_are_parsed() {
        let parts = parse_url("https://github.com/user/repo/releases/download/v0.2.0/ringclip.exe").unwrap();
        assert_eq!(parts.host, "github.com");
        assert_eq!(parts.port, 443);
        assert!(parts.secure);
        assert_eq!(parts.path, "/user/repo/releases/download/v0.2.0/ringclip.exe");
        assert!(parse_url("ftp://example.com/file").is_err());
        assert!(parse_url("not a url").is_err());
    }

    #[test]
    fn sha256_matches_standard_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn extracts_sha256_from_release_notes() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let body = format!("**SHA-256 of `ringclip.exe`:** `{hash}`\n\n## What's Changed\n");
        assert_eq!(extract_sha256(&body).as_deref(), Some(hash));
        assert_eq!(extract_sha256("no checksum here"), None);
    }
}
