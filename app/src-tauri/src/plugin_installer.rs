//! AI Engine runtime (proot Debian bookworm, linux/arm64) and self-healing skill installer.
//!
//! Everything executable lives in the APK native library directory: `libproot.so` is exec'd
//! from there (Android 10+ forbids exec from app data), and it enters the rootfs extracted
//! under app data. Nothing in app data is ever exec'd directly.
//!
//! The frontend never sees raw tool output. Failures are classified (structured markers and
//! exit codes first, string patterns as a fallback for third-party tools) into three plain
//! English messages. Raw output goes to `<app data>/diagnostics/plugin-install.log` only.

#[cfg(unix)]
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use tauri::{AppHandle, Emitter, Manager};
use tether_core::{read_request_head, rewrite_request_head, ProxyAuth};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command as AsyncCommand};
use tokio::sync::Mutex;

/// The app embeds the pin file at compile time. The same file drives CI and the rootfs build.
const LOCK_JSON: &str = include_str!("../../../scripts/rootfs.lock.json");
/// This crate's shared library, guaranteed to be mapped; finds the native library directory.
const SELF_LIB: &str = "/libdsh_tether_app_lib.so";
/// The proot helper, shipped in jniLibs/arm64-v8a as lib*.so so Android lets us exec it.
const PROOT_NAME: &str = "libproot.so";
/// Engine directory under app data: rootfs, bound home, proot tmp, resolv.conf.
const ENGINE_DIR: &str = "dsh-engine";
/// Structured status marker written by the rootfs python shim (path inside the rootfs).
const STATUS_MARKER: &str = "tmp/dsh-tether-status.json";
/// Directory (inside the rootfs) holding the CA bundle from ca-certificates.
const CA_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
/// PATH inside the engine (Phase 3).
const ENGINE_PATH: &str = "/usr/local/bin:/usr/local/lib/node_modules/.bin:/usr/bin:/bin";
/// Minimum free space required before extraction and before skill installs.
const MIN_FREE_BYTES: u64 = 500 * 1024 * 1024;
/// Preferred proxy port for the engine (same range as the other local proxy).
const ENGINE_PROXY_PORT: u16 = 31998;
/// Default marker message written by the python shim.
const PYTHON_MARKER_MESSAGE: &str = "Setting up extra tools for this skill (one-time download)...";

pub const NETWORK_MESSAGE: &str =
    "We couldn't reach the internet. Check your Wi-Fi or mobile data and tap Try Again.";
pub const STORAGE_MESSAGE: &str =
    "Your phone is running low on storage space. Free up about 500 MB and tap Try Again.";
pub const UNKNOWN_MESSAGE: &str =
    "Something hiccuped while setting that up. Tap Try Again — it usually works on the second try.";

const UNPACK_TITLE: &str = "Unpacking your AI Engine on your phone...";
const UNPACK_SUBTITLE: &str = "No account needed.";
const PREPARING_TITLE: &str = "Getting your device ready...";
const PREPARING_SUBTITLE: &str = "Downloading a one-time helper so this skill can run on your phone. Hang tight, this only happens once!";
const FINISHING_TITLE: &str = "Almost done!";
const FINISHING_SUBTITLE: &str = "Finishing setup for your new AI skill...";
const DONE_TITLE: &str = "All set!";
const DONE_SUBTITLE: &str = "Your new AI skill is ready to use.";
const DONE_MESSAGE: &str = "Your new AI skill is ready to use.";
const INSTALLING_TITLE: &str = "Adding your new skill...";
const INSTALLING_SUBTITLE: &str = "This only takes a moment.";
const STARTING_TITLE: &str = "Waking up your AI...";
const STARTING_SUBTITLE: &str = "This only takes a moment.";
const READY_TITLE: &str = "Ready to Chat";
const READY_SUBTITLE: &str = "Your AI is ready.";

// ---------------------------------------------------------------------------
// Pins
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone, Debug)]
struct RootfsLock {
    schema: u32,
    pins: Pins,
    components: Components,
    rootfs: RootfsSpec,
}

#[derive(Deserialize, Clone, Debug)]
struct Pins {
    #[serde(default)]
    debian: String,
    node: String,
    pnpm: String,
    uv: String,
    dsh: String,
    esbuild: String,
    python: String,
    proot: String,
}

#[derive(Deserialize, Clone, Debug, Default)]
struct Components {
    #[serde(default)]
    node: Component,
    #[serde(default)]
    pnpm: Component,
    #[serde(default)]
    uv: Component,
    #[serde(default)]
    proot: Component,
    #[serde(default)]
    busybox: Component,
    #[serde(default, rename = "spikeFixture")]
    spike_fixture: Component,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
struct Component {
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    binary_sha256: String,
    #[serde(default)]
    binary_bytes: u64,
    #[serde(default)]
    path: String,
    #[serde(default)]
    bytes: u64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
struct RootfsSpec {
    name: String,
    /// APK asset path of the bundled rootfs archive (self-contained arm64 APK).
    #[serde(default)]
    bundle_asset: String,
    urls: Vec<String>,
    sha512: String,
    bytes: u64,
    unpacked_bytes: u64,
    min_free_bytes: u64,
    #[allow(dead_code)]
    budget_min_bytes: u64,
    budget_max_bytes: u64,
    #[allow(dead_code)]
    #[serde(default)]
    status: String,
}

fn load_lock() -> Result<RootfsLock> {
    let lock: RootfsLock = serde_json::from_str(LOCK_JSON).context("the AI Engine pin file is invalid")?;
    if lock.schema != 1 {
        bail!("unsupported AI Engine pin schema");
    }
    Ok(lock)
}

// ---------------------------------------------------------------------------
// Events (the only things the UI sees)
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
pub struct FriendlyStatus {
    phase: &'static str,
    title: &'static str,
    subtitle: &'static str,
    progress: u8,
}

/// Emit a friendly progress update. Never includes raw tool output.
pub fn emit_friendly(app: &AppHandle, phase: &'static str, title: &'static str, subtitle: &'static str, progress: u8) {
    let _ = app.emit("dsh-friendly-status", FriendlyStatus { phase, title, subtitle, progress });
}

#[derive(Serialize, Clone, Debug)]
struct FriendlyBanner {
    visible: bool,
    state: &'static str,
    message: String,
}

fn emit_banner(app: &AppHandle, visible: bool, message: &str) {
    let _ = app.emit(
        "dsh-friendly-banner",
        FriendlyBanner {
            visible,
            state: if visible { "provisioning" } else { "idle" },
            message: message.to_string(),
        },
    );
}

// ---------------------------------------------------------------------------
// Friendly error translator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FriendlyKind {
    Network,
    Storage,
    Unknown,
}

impl FriendlyKind {
    pub fn message(self) -> &'static str {
        match self {
            FriendlyKind::Network => NETWORK_MESSAGE,
            FriendlyKind::Storage => STORAGE_MESSAGE,
            FriendlyKind::Unknown => UNKNOWN_MESSAGE,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            FriendlyKind::Network => "network",
            FriendlyKind::Storage => "storage",
            FriendlyKind::Unknown => "unknown",
        }
    }
}

/// Classify a failure. Structured markers and our own exit codes come first; string
/// matching is only the fallback for third-party tool output.
pub fn classify_failure(exit_code: Option<i32>, output: &str) -> FriendlyKind {
    let text = output.to_ascii_lowercase();
    // Structured markers written by our own wrappers.
    if text.contains("dsh_tether_fail_storage") {
        return FriendlyKind::Storage;
    }
    if text.contains("dsh_tether_fail_network") {
        return FriendlyKind::Network;
    }
    // Exit codes reserved by the engine wrapper: 100 = network, 101 = storage.
    match exit_code {
        Some(101) => return FriendlyKind::Storage,
        Some(100) => return FriendlyKind::Network,
        _ => {}
    }
    const STORAGE_PATTERNS: &[&str] = &[
        "enospc",
        "no space left on device",
        "disk full",
        "not enough space",
        "insufficient storage",
        "edquot",
        "quota exceeded",
    ];
    if STORAGE_PATTERNS.iter().any(|p| text.contains(p)) {
        return FriendlyKind::Storage;
    }
    const NETWORK_PATTERNS: &[&str] = &[
        "enotfound",
        "eai_again",
        "etimedout",
        "econnrefused",
        "econnreset",
        "ecconnreset",
        "enetunreach",
        "ehostunreach",
        "epipe",
        "getaddrinfo",
        "could not resolve host",
        "temporary failure in name resolution",
        "network is unreachable",
        "connection timed out",
        "connection refused",
        "socket hang up",
        "fetch failed",
        "network:",
        "http 502",
        "http 503",
        "http 504",
        "503 service unavailable",
        "proxy error",
        "tunneling socket",
        "request to ",
        "failed, reason:",
    ];
    if NETWORK_PATTERNS.iter().any(|p| text.contains(p)) {
        return FriendlyKind::Network;
    }
    FriendlyKind::Unknown
}

/// Map any internal error to a friendly sentence; raw text never leaves this module.
pub fn friendly_from_error(err: &anyhow::Error) -> String {
    let text = format!("{err:#}");
    if text.contains(STORAGE_MESSAGE) {
        return STORAGE_MESSAGE.to_string();
    }
    if text.contains(NETWORK_MESSAGE) {
        return NETWORK_MESSAGE.to_string();
    }
    if text.contains(UNKNOWN_MESSAGE) {
        return UNKNOWN_MESSAGE.to_string();
    }
    classify_failure(None, &text).message().to_string()
}

/// True when output looks like a native build failure that a build toolchain fixes.
/// Matches node-gyp, "not found: make|cc|gcc|g++", "gyp ERR! build error".
pub fn needs_build_tools(output: &str) -> bool {
    let text = output.to_ascii_lowercase();
    if text.contains("gyp err!") && text.contains("build error") {
        return true;
    }
    if text.contains("node-gyp") {
        return true;
    }
    const NEEDLES: &[&str] = &[
        "not found: make",
        "not found: cc",
        "not found: gcc",
        "not found: g++",
        "make: not found",
        "cc: not found",
        "gcc: not found",
        "g++: not found",
        "command not found: make",
        "command not found: cc",
        "command not found: gcc",
        "command not found: g++",
        "make: command not found",
        "cc: command not found",
        "gcc: command not found",
        "g++: command not found",
        "spawn make enoent",
        "spawn gcc enoent",
        "spawn g++ enoent",
        "spawn cc enoent",
    ];
    NEEDLES.iter().any(|p| text.contains(p))
}

// ---------------------------------------------------------------------------
// Diagnostic log (raw output lives here only)
// ---------------------------------------------------------------------------

fn diag_path(app: &AppHandle) -> Result<PathBuf> {
    Ok(app
        .path()
        .app_data_dir()
        .context("cannot locate the app data directory")?
        .join("diagnostics")
        .join("plugin-install.log"))
}

fn append_diag(app: &AppHandle, label: &str, exit: Option<i32>, output: &str) {
    let Ok(path) = diag_path(app) else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let entry = format!("=== {stamp} {label} exit={exit:?} ===\n{output}\n");
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        use std::io::Write as _;
        let _ = file.write_all(entry.as_bytes());
    }
}

/// Raw diagnostic log text. Surfaced only behind "Copy Diagnostic Log".
pub fn diagnostic_log_text(app: &AppHandle) -> String {
    diag_path(app)
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_else(|| "No diagnostic log yet.".to_string())
}

// ---------------------------------------------------------------------------
// Paths and helpers
// ---------------------------------------------------------------------------

fn data_dir(app: &AppHandle) -> Result<PathBuf> {
    app.path().app_data_dir().context("cannot locate the app data directory")
}

#[derive(Clone, Debug)]
struct EnginePaths {
    data: PathBuf,
    engine: PathBuf,
    rootfs: PathBuf,
    home: PathBuf,
    proot_tmp: PathBuf,
    resolv_conf: PathBuf,
    proot: PathBuf,
}

fn native_lib_dir() -> Result<PathBuf> {
    if let Ok(dir) = std::env::var("DSH_TETHER_NATIVE_LIB_DIR") {
        if !dir.is_empty() {
            return Ok(PathBuf::from(dir));
        }
    }
    #[cfg(target_os = "android")]
    {
        let maps = std::fs::read_to_string("/proc/self/maps").context("cannot read /proc/self/maps")?;
        let dir = maps
            .lines()
            .filter_map(|line| line.split_whitespace().nth(5))
            .find(|path| path.ends_with(SELF_LIB))
            .and_then(|path| Path::new(path).parent().map(Path::to_path_buf))
            .context("the app native library directory is not in the memory map")?;
        return Ok(dir);
    }
    #[cfg(not(target_os = "android"))]
    bail!("the AI Engine helper is only available in the Android build")
}

fn engine_paths(app: &AppHandle) -> Result<EnginePaths> {
    let data = data_dir(app)?;
    let engine = data.join(ENGINE_DIR);
    let rootfs = engine.join("rootfs");
    let home = engine.join("home");
    let proot_tmp = engine.join("proot-tmp");
    let resolv_conf = engine.join("resolv.conf");
    let proot = native_lib_dir()?.join(PROOT_NAME);
    Ok(EnginePaths { data, engine, rootfs, home, proot_tmp, resolv_conf, proot })
}

fn prepare_engine_dirs(paths: &EnginePaths) -> Result<()> {
    std::fs::create_dir_all(&paths.engine)?;
    std::fs::create_dir_all(&paths.home)?;
    std::fs::create_dir_all(&paths.proot_tmp)?;
    std::fs::write(&paths.resolv_conf, "nameserver 1.1.1.1\nnameserver 8.8.8.8\n")?;
    Ok(())
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn hash_file(path: &Path, sha512: bool) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; 1024 * 1024];
    if sha512 {
        let mut hasher = Sha512::new();
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(to_hex(&hasher.finalize()))
    } else {
        let mut hasher = Sha256::new();
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(to_hex(&hasher.finalize()))
    }
}

fn sha256_file(path: &Path) -> Result<String> {
    hash_file(path, false)
}

fn sha512_file(path: &Path) -> Result<String> {
    hash_file(path, true)
}

fn verify_file_sha512(path: &Path, expected: &str) -> Result<()> {
    let got = sha512_file(path).with_context(|| format!("cannot read {}", path.display()))?;
    if !got.eq_ignore_ascii_case(expected) {
        bail!("the AI Engine archive failed its integrity check");
    }
    Ok(())
}

fn nearest_existing(path: &Path) -> PathBuf {
    let mut probe = path.to_path_buf();
    while !probe.exists() {
        match probe.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => probe = parent.to_path_buf(),
            _ => break,
        }
    }
    probe
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> Result<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes()).context("invalid path")?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("cannot read free storage");
    }
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(not(unix))]
fn free_bytes(_path: &Path) -> Result<u64> {
    Ok(u64::MAX)
}

/// Require enough free space before extraction or an install; friendly storage message.
fn check_free_space(path: &Path, required: u64) -> Result<()> {
    let probe = nearest_existing(path);
    let free = free_bytes(&probe)?;
    if free < required {
        bail!("{}", STORAGE_MESSAGE);
    }
    Ok(())
}

fn rootfs_ready(paths: &EnginePaths, lock: &RootfsLock) -> bool {
    if lock.rootfs.sha512.is_empty() {
        return false;
    }
    let marker = std::fs::read_to_string(paths.rootfs.join(".dsh-tether-ready")).unwrap_or_default();
    marker.trim() == lock.rootfs.sha512 && paths.rootfs.join("usr/local/bin/node").is_file()
}

/// `<install dir>/base.apk`, derived from the native library directory
/// (`<install dir>/lib/<abi>/`), the same layout `local.rs` uses.
fn base_apk_next_to(native_lib_dir: &Path) -> Option<PathBuf> {
    let apk = native_lib_dir.parent()?.parent()?.join("base.apk");
    apk.is_file().then_some(apk)
}

/// Copy the bundled rootfs archive out of the APK to `dest` while hashing it, and verify
/// the pinned sha512 before anything unpacks it (fail closed). Ok(false) means this build
/// carries no bundled archive (the caller may fall back to the pinned download).
fn copy_bundled_archive(apk: &Path, asset: &str, dest: &Path, expected_sha512: &str) -> Result<bool> {
    use std::io::Write as _;
    if asset.is_empty() || !apk.is_file() {
        return Ok(false);
    }
    let file = std::fs::File::open(apk).context("cannot open the app package")?;
    let mut zip = zip::ZipArchive::new(file).context("the app package is damaged")?;
    let mut entry = match zip.by_name(asset) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(false),
        Err(e) => return Err(anyhow!("cannot read the bundled AI Engine: {e}")),
    };
    let mut out = std::fs::File::create(dest).context("cannot unpack the AI Engine archive")?;
    let mut hasher = Sha512::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = entry.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n])?;
    }
    drop(out);
    let got = to_hex(&hasher.finalize());
    if !got.eq_ignore_ascii_case(expected_sha512) {
        let _ = std::fs::remove_file(dest);
        bail!("the AI Engine archive failed its integrity check");
    }
    Ok(true)
}

fn verify_proot(paths: &EnginePaths, lock: &RootfsLock) -> Result<()> {
    if !paths.proot.is_file() {
        bail!("the AI Engine helper is missing from this build");
    }
    if !lock.components.proot.binary_sha256.is_empty() {
        let got = sha256_file(&paths.proot)?;
        if !got.eq_ignore_ascii_case(&lock.components.proot.binary_sha256) {
            bail!("the AI Engine helper failed its integrity check");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Extraction (zstd + tar)
// ---------------------------------------------------------------------------

struct CountingReader<R> {
    inner: R,
    read: Arc<AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// Lexically normalize a tar entry path to a relative path inside the root.
/// `Ok(None)` means the entry is `.` (nothing to create). Absolute paths and `..` are
/// rejected, so no entry can escape the extraction directory.
fn safe_entry_path(path: &Path) -> Result<Option<PathBuf>> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::RootDir | Component::Prefix(_) | Component::ParentDir => {
                bail!("the engine archive has a path outside the root")
            }
        }
    }
    Ok((!out.as_os_str().is_empty()).then_some(out))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o777))
}

/// Extraction state for the Android-safe unpacker. Directory modes are applied only at
/// the end (children first), and symlinks are tracked so no later entry can be written
/// through one.
#[cfg(unix)]
struct ExtractState {
    symlinks: HashSet<PathBuf>,
    dir_modes: Vec<(PathBuf, u32)>,
}

#[cfg(unix)]
impl ExtractState {
    fn new() -> Self {
        Self { symlinks: HashSet::new(), dir_modes: Vec::new() }
    }

    fn finish(mut self) -> Result<()> {
        self.dir_modes.sort_by_key(|(p, _)| std::cmp::Reverse(p.components().count()));
        for (dir, mode) in self.dir_modes {
            set_mode(&dir, mode).with_context(|| format!("cannot set permissions on `{}`", dir.display()))?;
        }
        Ok(())
    }
}

#[cfg(not(unix))]
struct ExtractState;

#[cfg(not(unix))]
impl ExtractState {
    fn new() -> Self {
        ExtractState
    }

    fn finish(self) -> Result<()> {
        Ok(())
    }
}

/// Unpack one tar entry without relying on `Entry::unpack_in`: file times are never set
/// (no `futimens`/`utimensat`), hard links fall back to a copy, and every failure names
/// the entry and keeps the OS error text (so ENOSPC still maps to the storage message).
/// This avoids the Android-only extraction failures the generic unpacker hits.
#[cfg(unix)]
fn unpack_entry<R: Read>(entry: &mut tar::Entry<'_, R>, into: &Path, state: &mut ExtractState) -> Result<()> {
    use std::os::unix::fs::symlink;
    let raw = entry.path().context("the engine archive is damaged")?.into_owned();
    let Some(rel) = safe_entry_path(&raw)? else { return Ok(()) };
    for ancestor in rel.ancestors().skip(1) {
        if !ancestor.as_os_str().is_empty() && state.symlinks.contains(ancestor) {
            bail!("the engine archive has a path outside the root");
        }
    }
    let dst = into.join(&rel);
    let parent = dst
        .parent()
        .ok_or_else(|| anyhow!("the engine archive has a path outside the root"))?
        .to_path_buf();
    let kind = entry.header().entry_type();
    let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
    let ensure_parent = || -> Result<()> {
        std::fs::create_dir_all(&parent).with_context(|| format!("cannot unpack `{}`", raw.display()))
    };
    let clear_dst = || -> Result<()> {
        match std::fs::remove_file(&dst) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("cannot unpack `{}`", raw.display())),
        }
    };
    if kind.is_dir() {
        std::fs::create_dir_all(&dst).with_context(|| format!("cannot unpack `{}`", raw.display()))?;
        state.dir_modes.push((dst, mode));
    } else if kind.is_symlink() {
        let target = entry
            .link_name()
            .context("the engine archive is damaged")?
            .ok_or_else(|| anyhow!("the engine archive is damaged"))?;
        if target.as_os_str().is_empty() {
            bail!("the engine archive is damaged");
        }
        ensure_parent()?;
        clear_dst()?;
        symlink(target.as_ref(), &dst).with_context(|| format!("cannot unpack `{}`", raw.display()))?;
        state.symlinks.insert(rel);
    } else if kind.is_hard_link() {
        let target = entry
            .link_name()
            .context("the engine archive is damaged")?
            .ok_or_else(|| anyhow!("the engine archive is damaged"))?;
        let target_rel = safe_entry_path(&target)?
            .ok_or_else(|| anyhow!("the engine archive is damaged"))?;
        let src = into.join(&target_rel);
        ensure_parent()?;
        clear_dst()?;
        if std::fs::hard_link(&src, &dst).is_err() {
            // Some Android storage setups refuse hard links. Copy the target instead so
            // a link entry never fails the whole extraction.
            let meta = std::fs::symlink_metadata(&src)
                .with_context(|| format!("cannot unpack `{}`", raw.display()))?;
            if meta.file_type().is_symlink() {
                let link_target = std::fs::read_link(&src)
                    .with_context(|| format!("cannot unpack `{}`", raw.display()))?;
                symlink(link_target, &dst)
                    .with_context(|| format!("cannot unpack `{}`", raw.display()))?;
                state.symlinks.insert(rel);
            } else if meta.is_file() {
                std::fs::copy(&src, &dst)
                    .with_context(|| format!("cannot unpack `{}`", raw.display()))?;
            } else {
                bail!("cannot unpack `{}`: unsupported hard link target", raw.display());
            }
        }
    } else if kind.is_pax_global_extensions()
        || kind.is_pax_local_extensions()
        || kind.is_gnu_longname()
        || kind.is_gnu_longlink()
        || kind.is_gnu_sparse()
        || kind.is_fifo()
        || kind.is_character_special()
        || kind.is_block_special()
    {
        return Ok(());
    } else {
        // Regular file (also the fallback for unknown types, as tar specifies).
        ensure_parent()?;
        clear_dst()?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dst)
            .with_context(|| format!("cannot unpack `{}`", raw.display()))?;
        std::io::copy(entry, &mut file)
            .with_context(|| format!("cannot unpack `{}`", raw.display()))?;
        drop(file);
        set_mode(&dst, mode).with_context(|| format!("cannot set permissions on `{}`", raw.display()))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn unpack_entry<R: Read>(entry: &mut tar::Entry<'_, R>, into: &Path, _state: &mut ExtractState) -> Result<()> {
    if !entry.unpack_in(into).context("cannot unpack the engine archive")? {
        bail!("the engine archive has a path outside the root");
    }
    Ok(())
}

/// Decompress a tar.zst archive into `into`, reporting compressed progress 0..=100.
pub fn extract_tar_zst(archive: &Path, into: &Path, mut progress: impl FnMut(u8)) -> Result<()> {
    let file = std::fs::File::open(archive).context("cannot open the engine archive")?;
    let total = file.metadata().map(|m| m.len()).unwrap_or(0).max(1);
    let read = Arc::new(AtomicU64::new(0));
    let counting = CountingReader { inner: file, read: read.clone() };
    let decoder = zstd::stream::read::Decoder::new(counting).context("the engine archive is damaged")?;
    let mut tar = tar::Archive::new(decoder);
    // File times are not needed inside the engine; skipping them avoids utimensat/futimens
    // failures on locked-down Android builds and makes extraction faster.
    tar.set_preserve_mtime(false);
    let entries = tar.entries().context("the engine archive is damaged")?;
    let mut last = 255u8;
    let mut state = ExtractState::new();
    for entry in entries {
        let mut entry = entry.context("the engine archive is damaged")?;
        unpack_entry(&mut entry, into, &mut state)?;
        let pct = (read.load(Ordering::Relaxed).saturating_mul(100) / total).min(100) as u8;
        if pct != last {
            last = pct;
            progress(pct);
        }
    }
    state.finish()?;
    progress(100);
    Ok(())
}

/// Free space needed before extraction: the bundled archive, the unpacked tree, and 25%
/// slack for filesystem block overhead (the archive is ~127 MiB, but it unpacks to
/// ~702 MiB / ~791 MiB on disk). The old 500 MiB + archive check let extraction start
/// and then die half-way with ENOSPC.
fn required_extract_bytes(lock: &RootfsLock) -> u64 {
    let unpacked = lock.rootfs.unpacked_bytes.max(lock.rootfs.bytes);
    let extracted = unpacked.saturating_add(unpacked / 4);
    let headroom = extracted.max(lock.rootfs.min_free_bytes).max(MIN_FREE_BYTES);
    lock.rootfs.bytes.saturating_add(headroom)
}

// ---------------------------------------------------------------------------
// Bootstrap: download, verify sha512, extract, fail closed
// ---------------------------------------------------------------------------

static BOOTSTRAP_LOCK: StdMutex<()> = StdMutex::new(());
static ENGINE_HOST: Mutex<Option<EngineHost>> = Mutex::const_new(None);
static ENGINE_GATE: Mutex<()> = Mutex::const_new(());

fn ensure_rootfs_blocking(app: &AppHandle) -> Result<EnginePaths> {
    let lock = load_lock()?;
    let paths = engine_paths(app)?;
    let _guard = BOOTSTRAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    prepare_engine_dirs(&paths)?;
    verify_proot(&paths, &lock)?;
    if rootfs_ready(&paths, &lock) {
        return Ok(paths);
    }
    if lock.rootfs.sha512.len() != 128 || lock.rootfs.bytes == 0 {
        bail!("the AI Engine is not pinned in this build");
    }
    if lock.rootfs.bytes > lock.rootfs.budget_max_bytes {
        bail!("the pinned AI Engine archive exceeds the size budget");
    }
    // A killed earlier attempt can leave a partial tree or archive behind. Drop them
    // before measuring free space, otherwise a retry can fail its own space check.
    let archive = paths.engine.join(&lock.rootfs.name);
    let part = paths.engine.join(format!("{}.part", lock.rootfs.name));
    for leftover in [paths.engine.join("rootfs.extracting"), paths.engine.join("rootfs.old")] {
        let _ = std::fs::remove_dir_all(&leftover);
    }
    let _ = std::fs::remove_file(&archive);
    let _ = std::fs::remove_file(&part);
    // Pre-flight storage check before unpacking: archive + extracted tree + slack.
    // Surface the friendly storage message up front, never half-way through extraction.
    check_free_space(&paths.data, required_extract_bytes(&lock))?;

    emit_friendly(app, "unpacking", UNPACK_TITLE, UNPACK_SUBTITLE, 2);

    // Self-contained APK: the rootfs archive ships inside the APK and is sha512-verified
    // as it is copied out. Only a build without the bundled archive falls back to download.
    let bundled = match paths.proot.parent().and_then(base_apk_next_to) {
        Some(apk) => copy_bundled_archive(&apk, &lock.rootfs.bundle_asset, &part, &lock.rootfs.sha512)?,
        None => false,
    };
    if bundled {
        emit_friendly(app, "unpacking", UNPACK_TITLE, UNPACK_SUBTITLE, 4);
    } else {
        let _ = std::fs::remove_file(&part);
        if lock.rootfs.urls.is_empty() {
            bail!("the AI Engine helper is missing from this build");
        }
        let dest = part.to_string_lossy().into_owned();
        tauri_plugin_dshlocal::fetch_raw(app, &lock.rootfs.urls, &lock.rootfs.sha512, &dest)
            .map_err(|e| anyhow!("network: {e}"))?;
        if let Err(e) = verify_file_sha512(&part, &lock.rootfs.sha512) {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    }
    std::fs::rename(&part, &archive)?;
    emit_friendly(app, "unpacking", UNPACK_TITLE, UNPACK_SUBTITLE, 5);

    let extracting = paths.engine.join("rootfs.extracting");
    let _ = std::fs::remove_dir_all(&extracting);
    std::fs::create_dir_all(&extracting)?;
    let app_for_progress = app.clone();
    let extracted = extract_tar_zst(&archive, &extracting, move |pct| {
        let overall = 5 + (pct as u16 * 85 / 100) as u8;
        emit_friendly(&app_for_progress, "unpacking", UNPACK_TITLE, UNPACK_SUBTITLE, overall);
    });
    if let Err(e) = extracted {
        let _ = std::fs::remove_dir_all(&extracting);
        let _ = std::fs::remove_file(&archive);
        return Err(e);
    }
    std::fs::create_dir_all(extracting.join("root"))?;
    std::fs::create_dir_all(extracting.join("tmp"))?;
    std::fs::write(extracting.join(".dsh-tether-ready"), &lock.rootfs.sha512)?;
    if paths.rootfs.exists() {
        let old = paths.engine.join("rootfs.old");
        let _ = std::fs::remove_dir_all(&old);
        let _ = std::fs::rename(&paths.rootfs, &old);
        let _ = std::fs::remove_dir_all(&old);
    }
    std::fs::rename(&extracting, &paths.rootfs)?;
    let _ = std::fs::remove_file(&archive);
    emit_friendly(app, "unpacking", UNPACK_TITLE, UNPACK_SUBTITLE, 92);
    Ok(paths)
}

// ---------------------------------------------------------------------------
// Running commands inside the engine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CommandOutput {
    status: Option<i32>,
    success: bool,
    stdout: String,
    stderr: String,
}

impl CommandOutput {
    fn combined(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }
}

fn engine_envs(extra: &[(String, String)]) -> Vec<(String, String)> {
    let mut envs: Vec<(String, String)> = vec![
        ("HOME", "/root"),
        ("PATH", ENGINE_PATH),
        ("LANG", "C.UTF-8"),
        ("TERM", "dumb"),
        ("NODE_EXTRA_CA_CERTS", CA_BUNDLE),
        ("SSL_CERT_FILE", CA_BUNDLE),
        ("CURL_CA_BUNDLE", CA_BUNDLE),
        ("PIP_CERT", CA_BUNDLE),
        ("GIT_SSL_CAINFO", CA_BUNDLE),
        ("REQUESTS_CA_BUNDLE", CA_BUNDLE),
        ("PNPM_HOME", "/root/.local/share/pnpm"),
        ("npm_config_cache", "/root/.cache/npm"),
        ("XDG_CACHE_HOME", "/root/.cache"),
        ("XDG_DATA_HOME", "/root/.local/share"),
        ("UV_CACHE_DIR", "/root/.cache/uv"),
        ("UV_PYTHON_INSTALL_DIR", "/root/.local/share/uv/python"),
        ("DSH_HOME", "/root/.dsh"),
        ("TMPDIR", "/tmp"),
        ("DEBIAN_FRONTEND", "noninteractive"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    envs.extend(extra.iter().cloned());
    envs
}

/// proot argv for entering the engine with `script` under /bin/sh.
/// `--kill-on-exit`, fake root (-0), binds for the persistent home, DNS and /dev|/proc|/sys.
/// Caches, DSH_HOME and pnpm store all live in the bound home under app data.
fn engine_program_and_args(paths: &EnginePaths, script: &str, extra_env: &[(String, String)]) -> (PathBuf, Vec<OsString>) {
    let mut args: Vec<OsString> = Vec::new();
    for a in ["--kill-on-exit", "-0", "-r"] {
        args.push(a.into());
    }
    args.push(paths.rootfs.clone().into_os_string());
    args.push("-w".into());
    args.push("/root".into());
    let binds: Vec<(PathBuf, &str)> = vec![
        (paths.home.clone(), "/root"),
        (paths.resolv_conf.clone(), "/etc/resolv.conf"),
        (PathBuf::from("/dev"), "/dev"),
        (PathBuf::from("/proc"), "/proc"),
        (PathBuf::from("/sys"), "/sys"),
    ];
    for (src, dst) in binds {
        if !src.exists() {
            continue;
        }
        args.push("-b".into());
        args.push(format!("{}:{}", src.display(), dst).into());
    }
    args.push("/usr/bin/env".into());
    args.push("-i".into());
    for (key, value) in engine_envs(extra_env) {
        args.push(format!("{key}={value}").into());
    }
    args.push("/bin/sh".into());
    args.push("-c".into());
    args.push(script.into());
    (paths.proot.clone(), args)
}

fn run_engine_blocking(paths: &EnginePaths, script: &str, extra_env: &[(String, String)]) -> Result<CommandOutput> {
    let (program, args) = engine_program_and_args(paths, script, extra_env);
    let out = std::process::Command::new(&program)
        .args(&args)
        .env("PROOT_TMP_DIR", &paths.proot_tmp)
        .stdin(Stdio::null())
        .output()
        .context("cannot run the AI Engine")?;
    Ok(CommandOutput {
        status: out.status.code(),
        success: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

// ---------------------------------------------------------------------------
// Python provisioning marker watcher
// ---------------------------------------------------------------------------

fn marker_message(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value.get("state").and_then(|v| v.as_str()) != Some("provisioning") {
        return None;
    }
    let message = value
        .get("message")
        .and_then(|v| v.as_str())
        .filter(|m| !m.is_empty())
        .unwrap_or(PYTHON_MARKER_MESSAGE);
    Some(message.to_string())
}

/// Poll `<rootfs>/tmp/dsh-tether-status.json` while an install runs. Shows the friendly
/// one-time-download banner while the marker exists, clears it when the file disappears.
fn spawn_marker_watcher(app: AppHandle, rootfs: PathBuf, stop: Arc<AtomicBool>) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        let marker = rootfs.join(STATUS_MARKER);
        let mut shown: Option<String> = None;
        loop {
            let current = marker_message(&marker);
            if current != shown {
                match &current {
                    Some(message) => emit_banner(&app, true, message),
                    None => emit_banner(&app, false, ""),
                }
                shown = current;
            }
            if stop.load(Ordering::SeqCst) {
                // One last look, then always clear the banner.
                if marker_message(&marker).is_some() || shown.is_some() {
                    emit_banner(&app, false, "");
                }
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
}

// ---------------------------------------------------------------------------
// Self-healing skill installer
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct InstallOutcome {
    pub ok: bool,
    pub provisioned: bool,
    pub message: String,
}

pub fn valid_package_spec(spec: &str) -> bool {
    let s = spec.trim();
    if s.is_empty() || s.len() > 160 || s.starts_with('-') {
        return false;
    }
    if s.contains("..") || s.contains("//") {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '/' | '.' | '_' | '-' | '+' | '~' | ':'))
}

fn run_install_once_blocking(paths: &EnginePaths, package: &str) -> Result<CommandOutput> {
    // `dsh plugin --profile web add <package>` forwards to pnpm inside the profile.
    // dangerously-allow-all-builds lets node-gyp / native modules and git-hosted plugins
    // run their build scripts without an interactive approval step.
    let script = format!(
        "dsh plugin --profile web add '{}' --config.dangerously-allow-all-builds=true",
        package
    );
    let extra = vec![("npm_config_dangerously_allow_all_builds".to_string(), "true".to_string())];
    run_engine_blocking(paths, &script, &extra)
}

const BUILD_TOOLS_SCRIPT: &str = "apt-get update -qq && apt-get install -y --no-install-recommends build-essential && rm -rf /var/lib/apt/lists/*";

#[tauri::command]
pub async fn install_skill(app: AppHandle, package: String) -> Result<InstallOutcome, String> {
    let package = package.trim().to_string();
    if !valid_package_spec(&package) {
        append_diag(&app, "skill install rejected", None, &format!("invalid package spec: {package}"));
        return Err(UNKNOWN_MESSAGE.to_string());
    }

    let app_boot = app.clone();
    let boot = tauri::async_runtime::spawn_blocking(move || ensure_rootfs_blocking(&app_boot))
        .await
        .map_err(|e| e.to_string())?;
    let paths = match boot {
        Ok(paths) => paths,
        Err(e) => {
            append_diag(&app, "engine bootstrap", None, &format!("{e:#}"));
            return Err(friendly_from_error(&e));
        }
    };
    // Pre-flight storage check before every skill install (same friendly message).
    if let Err(e) = check_free_space(&paths.data, MIN_FREE_BYTES) {
        append_diag(&app, "storage pre-flight", None, &format!("{e:#}"));
        return Err(friendly_from_error(&e));
    }

    emit_friendly(&app, "installing", INSTALLING_TITLE, INSTALLING_SUBTITLE, 15);
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = spawn_marker_watcher(app.clone(), paths.rootfs.clone(), stop.clone());

    let first_paths = paths.clone();
    let first_pkg = package.clone();
    let first = tauri::async_runtime::spawn_blocking(move || run_install_once_blocking(&first_paths, &first_pkg))
        .await
        .map_err(|e| e.to_string())?;
    let first = match first {
        Ok(out) => out,
        Err(e) => {
            stop.store(true, Ordering::SeqCst);
            let _ = watcher.await;
            append_diag(&app, "skill install", None, &format!("{e:#}"));
            return Err(UNKNOWN_MESSAGE.to_string());
        }
    };
    if first.success {
        stop.store(true, Ordering::SeqCst);
        let _ = watcher.await;
        append_diag(&app, &format!("skill install ok: {package}"), first.status, &first.combined());
        emit_friendly(&app, "done", DONE_TITLE, DONE_SUBTITLE, 100);
        return Ok(InstallOutcome { ok: true, provisioned: false, message: DONE_MESSAGE.to_string() });
    }

    append_diag(&app, &format!("skill install failed: {package}"), first.status, &first.combined());
    let combined = first.combined();
    if needs_build_tools(&combined) {
        // 1. friendly "preparing" event
        emit_friendly(&app, "preparing", PREPARING_TITLE, PREPARING_SUBTITLE, 35);
        // 2. one-time build toolchain inside the engine, then clean apt lists
        let apt_paths = paths.clone();
        let apt = tauri::async_runtime::spawn_blocking(move || run_engine_blocking(&apt_paths, BUILD_TOOLS_SCRIPT, &[]))
            .await
            .map_err(|e| e.to_string())?;
        let apt = match apt {
            Ok(out) => out,
            Err(e) => {
                stop.store(true, Ordering::SeqCst);
                let _ = watcher.await;
                append_diag(&app, "build tools install", None, &format!("{e:#}"));
                return Err(UNKNOWN_MESSAGE.to_string());
            }
        };
        append_diag(&app, "build tools (build-essential)", apt.status, &apt.combined());
        if !apt.success {
            stop.store(true, Ordering::SeqCst);
            let _ = watcher.await;
            return Err(classify_failure(apt.status, &apt.combined()).message().to_string());
        }
        // 3. friendly "finishing" event
        emit_friendly(&app, "finishing", FINISHING_TITLE, FINISHING_SUBTITLE, 80);
        // 4. retry the install exactly once
        let second_paths = paths.clone();
        let second_pkg = package.clone();
        let second = tauri::async_runtime::spawn_blocking(move || run_install_once_blocking(&second_paths, &second_pkg))
            .await
            .map_err(|e| e.to_string())?;
        stop.store(true, Ordering::SeqCst);
        let _ = watcher.await;
        match second {
            Ok(out) if out.success => {
                append_diag(&app, &format!("skill install retry ok: {package}"), out.status, &out.combined());
                emit_friendly(&app, "done", DONE_TITLE, DONE_SUBTITLE, 100);
                return Ok(InstallOutcome { ok: true, provisioned: true, message: DONE_MESSAGE.to_string() });
            }
            Ok(out) => {
                append_diag(&app, &format!("skill install retry failed: {package}"), out.status, &out.combined());
                return Err(classify_failure(out.status, &out.combined()).message().to_string());
            }
            Err(e) => {
                append_diag(&app, "skill install retry", None, &format!("{e:#}"));
                return Err(UNKNOWN_MESSAGE.to_string());
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    let _ = watcher.await;
    Err(classify_failure(first.status, &combined).message().to_string())
}

// ---------------------------------------------------------------------------
// Engine lifecycle (start / stop / status / repair)
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EngineInfo {
    pub ready: bool,
    pub pinned: bool,
    pub running: bool,
    pub archive_bytes: u64,
    pub unpacked_bytes: u64,
    pub dsh: String,
    pub node: String,
    pub python: String,
    pub proot: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EngineStart {
    pub url: String,
}

struct EngineHost {
    child: Child,
    proxy_port: u16,
    proxy_task: tauri::async_runtime::JoinHandle<()>,
}

impl EngineHost {
    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.proxy_port)
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    async fn stop(mut self) {
        self.proxy_task.abort();
        let _ = self.child.kill().await;
    }
}

fn engine_info_blocking(lock: &RootfsLock, paths: &EnginePaths) -> EngineInfo {
    let pinned = lock.rootfs.sha512.len() == 128 && lock.rootfs.bytes > 0;
    EngineInfo {
        ready: rootfs_ready(paths, lock),
        pinned,
        running: false,
        archive_bytes: lock.rootfs.bytes,
        unpacked_bytes: lock.rootfs.unpacked_bytes,
        dsh: lock.pins.dsh.clone(),
        node: lock.pins.node.clone(),
        python: lock.pins.python.clone(),
        proot: lock.pins.proot.clone(),
    }
}

#[tauri::command]
pub async fn engine_status(app: AppHandle) -> Result<EngineInfo, String> {
    let lock = load_lock().map_err(|e| friendly_from_error(&e))?;
    let paths = engine_paths(&app).map_err(|e| friendly_from_error(&e))?;
    let mut info = engine_info_blocking(&lock, &paths);
    let mut guard = ENGINE_HOST.lock().await;
    if guard.as_mut().is_some_and(|host| !host.alive()) {
        *guard = None;
    }
    info.running = guard.is_some();
    Ok(info)
}

#[tauri::command]
pub async fn engine_bootstrap(app: AppHandle) -> Result<EngineInfo, String> {
    let app_boot = app.clone();
    let boot = tauri::async_runtime::spawn_blocking(move || ensure_rootfs_blocking(&app_boot))
        .await
        .map_err(|e| e.to_string())?;
    match boot {
        Ok(paths) => {
            let lock = load_lock().map_err(|e| friendly_from_error(&e))?;
            let mut info = engine_info_blocking(&lock, &paths);
            info.ready = true;
            info.running = ENGINE_HOST.lock().await.is_some();
            Ok(info)
        }
        Err(e) => {
            append_diag(&app, "engine bootstrap", None, &format!("{e:#}"));
            Err(friendly_from_error(&e))
        }
    }
}

/// Troubleshooting "Repair Engine": drop the extracted rootfs and bootstrap again.
#[tauri::command]
pub async fn engine_repair(app: AppHandle) -> Result<EngineInfo, String> {
    {
        let _gate = ENGINE_GATE.lock().await;
        if let Some(host) = ENGINE_HOST.lock().await.take() {
            host.stop().await;
        }
    }
    let app_clean = app.clone();
    let cleaned = tauri::async_runtime::spawn_blocking(move || -> Result<()> {
        let _guard = BOOTSTRAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let paths = engine_paths(&app_clean)?;
        for target in [
            paths.rootfs.clone(),
            paths.engine.join("rootfs.extracting"),
            paths.engine.join("rootfs.old"),
            paths.engine.join(load_lock()?.rootfs.name),
        ] {
            match std::fs::remove_dir_all(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let _ = std::fs::remove_file(&target);
                }
                Err(e) if target.is_file() => {
                    let _ = e;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?;
    if let Err(e) = cleaned {
        append_diag(&app, "engine repair clean", None, &format!("{e:#}"));
        return Err(friendly_from_error(&e));
    }
    engine_bootstrap(app).await
}

// --- cookie exchange + local injecting proxy (same behaviour as the bundled local mode) ---

fn parse_ready_line(line: &str) -> Option<(u16, String)> {
    let rest = line.trim().strip_prefix("dsh web: http://127.0.0.1:")?;
    let (port, query) = rest.split_once("/?token=")?;
    Some((port.parse().ok()?, query.trim().to_string()))
}

async fn exchange_cookie(port: u16, token: &str) -> Result<String> {
    let mut tcp = TcpStream::connect(("127.0.0.1", port)).await.context("cannot reach the AI Engine")?;
    let req = format!("GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    tcp.write_all(req.as_bytes()).await?;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 64 * 1024 {
        let n = tcp.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    for line in head.lines() {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case("set-cookie") {
                let pair = value.trim().split(';').next().unwrap_or_default().trim();
                if !pair.is_empty() {
                    return Ok(pair.to_string());
                }
            }
        }
    }
    bail!("the AI Engine returned no sign-in cookie")
}

async fn start_proxy(dsh_port: u16, auth: Arc<ProxyAuth>) -> Result<(u16, tauri::async_runtime::JoinHandle<()>)> {
    let listener = match TcpListener::bind(("127.0.0.1", ENGINE_PROXY_PORT)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind(("127.0.0.1", 0)).await.context("the local proxy could not listen")?,
    };
    let port = listener.local_addr()?.port();
    let task = tauri::async_runtime::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else { break };
            let auth = auth.clone();
            tauri::async_runtime::spawn(async move {
                let Ok(head) = read_request_head(&mut tcp).await else { return };
                let head = rewrite_request_head(&head, &auth);
                let Ok(mut upstream) = TcpStream::connect(("127.0.0.1", dsh_port)).await else { return };
                if upstream.write_all(head.as_bytes()).await.is_err() {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut tcp, &mut upstream).await;
            });
        }
    });
    Ok((port, task))
}

#[tauri::command]
pub async fn engine_start(app: AppHandle) -> Result<EngineStart, String> {
    let _gate = ENGINE_GATE.lock().await;
    {
        let mut guard = ENGINE_HOST.lock().await;
        if let Some(host) = guard.as_mut() {
            if host.alive() {
                return Ok(EngineStart { url: host.url() });
            }
            *guard = None;
        }
    }
    let app_boot = app.clone();
    let boot = tauri::async_runtime::spawn_blocking(move || ensure_rootfs_blocking(&app_boot))
        .await
        .map_err(|e| e.to_string())?;
    let paths = match boot {
        Ok(paths) => paths,
        Err(e) => {
            append_diag(&app, "engine bootstrap", None, &format!("{e:#}"));
            return Err(friendly_from_error(&e));
        }
    };
    emit_friendly(&app, "starting", STARTING_TITLE, STARTING_SUBTITLE, 96);

    let (program, args) = engine_program_and_args(&paths, "exec dsh web --no-open --port 0", &[]);
    let mut child = AsyncCommand::new(&program)
        .args(&args)
        .env("PROOT_TMP_DIR", &paths.proot_tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            append_diag(&app, "engine start spawn", None, &format!("{e:#}"));
            UNKNOWN_MESSAGE.to_string()
        })?;
    let log: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    let stdout = child.stdout.take().ok_or_else(|| UNKNOWN_MESSAGE.to_string())?;
    let stderr = child.stderr.take().ok_or_else(|| UNKNOWN_MESSAGE.to_string())?;
    {
        let log = log.clone();
        tauri::async_runtime::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut guard = log.lock().await;
                if guard.len() >= 200 {
                    guard.pop_front();
                }
                guard.push_back(line);
            }
        });
    }
    let mut lines = BufReader::new(stdout).lines();
    let ready = tokio::time::timeout(Duration::from_secs(120), async {
        while let Some(line) = lines.next_line().await? {
            if let Some(found) = parse_ready_line(&line) {
                return Ok::<_, anyhow::Error>(Some(found));
            }
            let mut guard = log.lock().await;
            if guard.len() >= 200 {
                guard.pop_front();
            }
            guard.push_back(line);
        }
        Ok(None)
    })
    .await;
    let (dsh_port, token) = match ready {
        Ok(Ok(Some(found))) => found,
        other => {
            let _ = child.kill().await;
            let detail = match other {
                Ok(Ok(None)) => "the assistant stopped before it was ready".to_string(),
                Ok(Err(e)) => format!("cannot read the assistant output: {e:#}"),
                Err(_) => "the assistant did not become ready within 120 seconds".to_string(),
                Ok(Ok(Some(_))) => unreachable!(),
            };
            let tail = log.lock().await.drain(..).collect::<Vec<_>>().join("\n");
            append_diag(&app, "engine start", None, &format!("{detail}\n{tail}"));
            let kind = classify_failure(None, &format!("{detail}\n{tail}"));
            return Err(kind.message().to_string());
        }
    };
    {
        let log = log.clone();
        tauri::async_runtime::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let mut guard = log.lock().await;
                if guard.len() >= 200 {
                    guard.pop_front();
                }
                guard.push_back(line);
            }
        });
    }
    let cookie = exchange_cookie(dsh_port, &token).await.map_err(|e| {
        append_diag(&app, "engine cookie", None, &format!("{e:#}"));
        friendly_from_error(&e)
    })?;
    let auth = Arc::new(ProxyAuth { cookie, authority: format!("127.0.0.1:{dsh_port}") });
    let (proxy_port, proxy_task) = start_proxy(dsh_port, auth).await.map_err(|e| {
        append_diag(&app, "engine proxy", None, &format!("{e:#}"));
        friendly_from_error(&e)
    })?;
    let host = EngineHost { child, proxy_port, proxy_task };
    let url = host.url();
    *ENGINE_HOST.lock().await = Some(host);
    emit_friendly(&app, "ready", READY_TITLE, READY_SUBTITLE, 100);
    let _ = tauri_plugin_dshlocal::start_service(&app, "DSH Tether", "Ready to Chat");
    Ok(EngineStart { url })
}

#[tauri::command]
pub async fn engine_stop(app: AppHandle) {
    let _gate = ENGINE_GATE.lock().await;
    if let Some(host) = ENGINE_HOST.lock().await.take() {
        host.stop().await;
    }
    let _ = tauri_plugin_dshlocal::stop_service(&app);
}

#[tauri::command]
pub fn diagnostic_log(app: AppHandle) -> String {
    diagnostic_log_text(&app)
}

// ---------------------------------------------------------------------------
// Phase 0 spike gate: unpack the tar.zst fixture with zstd and run sh -c 'echo ok'
// through libproot.so from nativeLibraryDir. Reports raw timings for the gate report.
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SpikeReport {
    pub fixture_ok: bool,
    pub fixture_sha256: String,
    pub proot_sha256_ok: bool,
    pub echo_ok: bool,
    pub echo_stdout: String,
    pub first_run_ms: u64,
    pub warm_run_ms: u64,
    pub engine_ready: bool,
    pub pnpm_install_ms: Option<u64>,
    pub android_release: String,
    pub android_sdk: i32,
    pub error: Option<String>,
}

fn spike_phase0_blocking(app: &AppHandle, fixture: Option<String>) -> Result<SpikeReport, String> {
    let lock = load_lock().map_err(|e| friendly_from_error(&e))?;
    let data = data_dir(app).map_err(|e| friendly_from_error(&e))?;
    let fixture_path = fixture
        .map(PathBuf::from)
        .unwrap_or_else(|| data.join("spike").join("stub-rootfs-arm64.tar.zst"));
    let mut report = SpikeReport {
        fixture_ok: false,
        fixture_sha256: String::new(),
        proot_sha256_ok: false,
        echo_ok: false,
        echo_stdout: String::new(),
        first_run_ms: 0,
        warm_run_ms: 0,
        engine_ready: false,
        pnpm_install_ms: None,
        android_release: String::new(),
        android_sdk: 0,
        error: None,
    };
    if let Ok(info) = tauri_plugin_dshlocal::device_info(app) {
        report.android_release = info.release;
        report.android_sdk = info.sdk;
    }
    let mut run = || -> Result<(), String> {
        if !fixture_path.is_file() {
            return Err(format!("fixture not found: {}", fixture_path.display()));
        }
        let fixture_sha = sha256_file(&fixture_path).map_err(|e| format!("{e:#}"))?;
        report.fixture_sha256 = fixture_sha.clone();
        report.fixture_ok = fixture_sha.eq_ignore_ascii_case(&lock.components.spike_fixture.sha256);
        if !report.fixture_ok {
            return Err(format!("fixture sha256 mismatch: {fixture_sha}"));
        }
        let paths = engine_paths(app).map_err(|e| format!("{e:#}"))?;
        prepare_engine_dirs(&paths).map_err(|e| format!("{e:#}"))?;
        let proot_sha = sha256_file(&paths.proot).map_err(|e| format!("{e:#}"))?;
        report.proot_sha256_ok = proot_sha.eq_ignore_ascii_case(&lock.components.proot.binary_sha256);
        if !report.proot_sha256_ok {
            return Err(format!("proot sha256 mismatch: {proot_sha}"));
        }
        let stub = paths.engine.join("spike-rootfs");
        let _ = std::fs::remove_dir_all(&stub);
        std::fs::create_dir_all(&stub).map_err(|e| format!("{e:#}"))?;
        extract_tar_zst(&fixture_path, &stub, |_| {}).map_err(|e| format!("{e:#}"))?;

        let run_once = |proot: &Path, rootfs: &Path, tmp: &Path| -> std::io::Result<std::process::Output> {
            std::process::Command::new(proot)
                .args(["--kill-on-exit", "-0", "-r"])
                .arg(rootfs)
                .args(["-w", "/", "-b", "/dev", "-b", "/proc", "/bin/sh", "-c", "echo ok"])
                .env("PROOT_TMP_DIR", tmp)
                .stdin(Stdio::null())
                .output()
        };
        let started = Instant::now();
        let first = run_once(&paths.proot, &stub, &paths.proot_tmp).map_err(|e| format!("cannot run proot: {e}"))?;
        report.first_run_ms = started.elapsed().as_millis() as u64;
        report.echo_stdout = String::from_utf8_lossy(&first.stdout).trim().to_string();
        report.echo_ok = first.status.success() && report.echo_stdout == "ok";
        let mut warm_best = u64::MAX;
        for _ in 0..3 {
            let t = Instant::now();
            let out = run_once(&paths.proot, &stub, &paths.proot_tmp).map_err(|e| format!("cannot run proot: {e}"))?;
            if out.status.success() {
                warm_best = warm_best.min(t.elapsed().as_millis() as u64);
            }
        }
        report.warm_run_ms = if warm_best == u64::MAX { 0 } else { warm_best };
        if !report.echo_ok {
            return Err(format!(
                "proot echo failed (status {:?}, stderr {})",
                first.status.code(),
                String::from_utf8_lossy(&first.stderr).trim()
            ));
        }
        report.engine_ready = rootfs_ready(&paths, &lock);
        if report.engine_ready {
            // Sample pnpm install latency under proot (tiny pure-JS package, network required).
            let script = "mkdir -p /root/spike-pnpm && printf '{\"name\":\"spike-pnpm\",\"private\":true}' > /root/spike-pnpm/package.json && cd /root/spike-pnpm && pnpm add is-number@7.0.0 --reporter=silent";
            let t = Instant::now();
            if let Ok(out) = run_engine_blocking(&paths, script, &[]) {
                if out.success {
                    report.pnpm_install_ms = Some(t.elapsed().as_millis() as u64);
                }
            }
        }
        Ok(())
    };
    if let Err(e) = run() {
        report.error = Some(e);
    }
    Ok(report)
}

#[tauri::command]
pub async fn spike_phase0(app: AppHandle, fixture: Option<String>) -> Result<SpikeReport, String> {
    tauri::async_runtime::spawn_blocking(move || spike_phase0_blocking(&app, fixture))
        .await
        .map_err(|e| e.to_string())?
}

// ---------------------------------------------------------------------------
// Phase 3 on-device smoke tests (adb -> WebView CDP -> engine_smoke)
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SmokeCheck {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SmokeReport {
    pub ok: bool,
    pub checks: Vec<SmokeCheck>,
    pub provisioned_build_tools: bool,
}

fn trim_detail(text: &str) -> String {
    let one = text.replace('\n', " | ");
    let one = one.trim();
    if one.chars().count() > 240 {
        one.chars().take(240).collect::<String>()
    } else {
        one.to_string()
    }
}

fn push_check(checks: &mut Vec<SmokeCheck>, name: &str, ok: bool, detail: &str) {
    checks.push(SmokeCheck { name: name.to_string(), ok, detail: trim_detail(detail) });
}

fn smoke_phase3_blocking(app: &AppHandle) -> Result<SmokeReport, String> {
    let lock = load_lock().map_err(|e| friendly_from_error(&e))?;
    let paths = ensure_rootfs_blocking(app).map_err(|e| friendly_from_error(&e))?;
    let mut checks: Vec<SmokeCheck> = Vec::new();

    // rootfs boot + sh -c 'echo ok' through libproot.so from nativeLibraryDir
    let boot = run_engine_blocking(&paths, "test -x /bin/sh && echo ok", &[]).map_err(|e| format!("{e:#}"))?;
    push_check(&mut checks, "rootfs_boot", boot.success && boot.stdout.trim() == "ok", &boot.combined());
    let echo = run_engine_blocking(&paths, "/bin/sh -c 'echo ok'", &[]).map_err(|e| format!("{e:#}"))?;
    push_check(&mut checks, "echo_ok", echo.success && echo.stdout.trim() == "ok", &echo.combined());

    let node = run_engine_blocking(&paths, "node -v", &[]).map_err(|e| format!("{e:#}"))?;
    push_check(&mut checks, "node", node.success && node.stdout.trim() == format!("v{}", lock.pins.node), &node.combined());

    let pnpm = run_engine_blocking(&paths, "pnpm --version", &[]).map_err(|e| format!("{e:#}"))?;
    push_check(&mut checks, "pnpm", pnpm.success && pnpm.stdout.trim() == lock.pins.pnpm, &pnpm.combined());

    let esbuild = run_engine_blocking(&paths, "esbuild --version", &[]).map_err(|e| format!("{e:#}"))?;
    push_check(&mut checks, "esbuild", esbuild.success && esbuild.stdout.trim() == lock.pins.esbuild, &esbuild.combined());

    // First python3 call triggers the uv shim: one-time Python 3.12 download + ssl check.
    let py_script = "python3 -c 'import ssl; print(\"ok\")'";
    let py = run_engine_blocking(&paths, py_script, &[]).map_err(|e| format!("{e:#}"))?;
    push_check(&mut checks, "python_ssl", py.success && py.stdout.trim() == "ok", &py.combined());

    let pip_script = "(python3 -m pip --version >/dev/null 2>&1 || python3 -m ensurepip --upgrade >/dev/null 2>&1 || true) && python3 -m pip install --user --quiet --disable-pip-version-check six && python3 -c 'import six; print(six.__version__)'";
    let pip = run_engine_blocking(&paths, pip_script, &[]).map_err(|e| format!("{e:#}"))?;
    push_check(&mut checks, "pip_pure_python", pip.success && !pip.stdout.trim().is_empty(), &pip.combined());

    // Pure-JS plugin install through the same dsh plugin path the app uses.
    let pure_install = run_install_once_blocking(&paths, "file:/opt/dsh-tether-smoke/pure-js-skill")
        .map_err(|e| format!("{e:#}"))?;
    let pure_verify = run_engine_blocking(
        &paths,
        "test -f /root/.dsh/profiles/web/node_modules/dsh-tether-pure-js-smoke/index.js && echo installed",
        &[],
    )
    .map_err(|e| format!("{e:#}"))?;
    push_check(
        &mut checks,
        "pure_js_plugin",
        pure_install.success && pure_verify.success && pure_verify.stdout.trim() == "installed",
        &format!("{}\n{}", pure_install.combined(), pure_verify.combined()),
    );

    // Simulated native-build retry: the fixture's postinstall fails with node-gyp style output
    // until make exists; the installer provisions build-essential once and retries.
    let native_first = run_engine_blocking(
        &paths,
        "rm -rf /root/smoke-native && cp -r /opt/dsh-tether-smoke/native-skill /root/smoke-native && cd /root/smoke-native && pnpm install --config.dangerously-allow-all-builds=true",
        &[],
    )
    .map_err(|e| format!("{e:#}"))?;
    let mut provisioned = false;
    let mut native_detail = native_first.combined();
    let mut native_ok = native_first.success;
    if !native_first.success && needs_build_tools(&native_detail) {
        emit_friendly(app, "preparing", PREPARING_TITLE, PREPARING_SUBTITLE, 35);
        let apt = run_engine_blocking(&paths, BUILD_TOOLS_SCRIPT, &[]).map_err(|e| format!("{e:#}"))?;
        append_diag(app, "smoke build tools", apt.status, &apt.combined());
        if apt.success {
            provisioned = true;
            emit_friendly(app, "finishing", FINISHING_TITLE, FINISHING_SUBTITLE, 80);
            let native_second = run_engine_blocking(
                &paths,
                "cd /root/smoke-native && pnpm install --config.dangerously-allow-all-builds=true",
                &[],
            )
            .map_err(|e| format!("{e:#}"))?;
            native_ok = native_second.success;
            native_detail = native_second.combined();
        } else {
            native_ok = false;
            native_detail = apt.combined();
        }
    }
    let native_built = run_engine_blocking(&paths, "test -f /root/smoke-native/build/Release/addon.node && echo built", &[])
        .map_err(|e| format!("{e:#}"))?;
    native_ok = native_ok && native_built.success && native_built.stdout.trim() == "built";
    push_check(&mut checks, "native_build_retry", native_ok, &native_detail);

    let ok = checks.iter().all(|c| c.ok);
    if ok {
        emit_friendly(app, "done", DONE_TITLE, DONE_SUBTITLE, 100);
    }
    Ok(SmokeReport { ok, checks, provisioned_build_tools: provisioned })
}

#[tauri::command]
pub async fn engine_smoke(app: AppHandle) -> Result<SmokeReport, String> {
    tauri::async_runtime::spawn_blocking(move || smoke_phase3_blocking(&app))
        .await
        .map_err(|e| e.to_string())?
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_translator_maps_network_storage_and_unknown() {
        assert_eq!(classify_failure(None, "getaddrinfo ENOTFOUND registry.npmjs.org"), FriendlyKind::Network);
        assert_eq!(classify_failure(None, "fatal: unable to access: Could not resolve host: github.com"), FriendlyKind::Network);
        assert_eq!(classify_failure(None, "request to https://registry.npmjs.org failed, reason: connect ETIMEDOUT"), FriendlyKind::Network);
        assert_eq!(classify_failure(None, "npm ERR! code ENOSPC\nnpm ERR! no space left on device"), FriendlyKind::Storage);
        assert_eq!(classify_failure(Some(101), "anything"), FriendlyKind::Storage);
        assert_eq!(classify_failure(Some(100), "anything"), FriendlyKind::Network);
        assert_eq!(classify_failure(None, "DSH_TETHER_FAIL_NETWORK"), FriendlyKind::Network);
        assert_eq!(classify_failure(None, "DSH_TETHER_FAIL_STORAGE"), FriendlyKind::Storage);
        assert_eq!(classify_failure(Some(1), "weird unexpected failure"), FriendlyKind::Unknown);
        assert_eq!(FriendlyKind::Network.message(), "We couldn't reach the internet. Check your Wi-Fi or mobile data and tap Try Again.");
        assert_eq!(FriendlyKind::Storage.message(), "Your phone is running low on storage space. Free up about 500 MB and tap Try Again.");
        assert_eq!(FriendlyKind::Unknown.message(), "Something hiccuped while setting that up. Tap Try Again — it usually works on the second try.");
    }

    #[test]
    fn build_failure_patterns_are_detected() {
        assert!(needs_build_tools("gyp ERR! build error\ngyp ERR! stack Error: `make` failed with exit code: 2"));
        assert!(needs_build_tools("sh: 1: node-gyp: not found"));
        assert!(needs_build_tools("gcc: not found"));
        assert!(needs_build_tools("sh: 1: make: not found"));
        assert!(needs_build_tools("not found: g++"));
        assert!(!needs_build_tools("npm ERR! 404 Not Found - GET https://registry.npmjs.org/nope"));
    }

    #[test]
    fn package_specs_are_validated() {
        assert!(valid_package_spec("@linxin666/dsh-web-all"));
        assert!(valid_package_spec("@deepseek-ai/dsh@0.4.0-rc.1"));
        assert!(valid_package_spec("dsh-plugin-tether"));
        assert!(!valid_package_spec("--global"));
        assert!(!valid_package_spec("foo; rm -rf /"));
        assert!(!valid_package_spec("foo bar"));
        assert!(!valid_package_spec(""));
        assert!(!valid_package_spec("../etc/passwd"));
    }

    #[test]
    fn lock_is_valid_and_pins_agree() {
        let lock = load_lock().expect("lock parses");
        assert_eq!(lock.pins.dsh, "0.4.0-rc.1");
        assert_eq!(lock.pins.node, "24.24.0");
        assert_eq!(lock.components.proot.binary_sha256.len(), 64);
        assert!(lock.rootfs.budget_min_bytes >= 55 * 1024 * 1024);
        assert!(lock.rootfs.budget_max_bytes <= 128 * 1024 * 1024);
        assert_eq!(lock.rootfs.bundle_asset, "assets/dsh-engine/rootfs-arm64.tar.zst");
        assert!(lock.rootfs.bundle_asset.ends_with(&lock.rootfs.name));
    }

    #[test]
    fn bundled_rootfs_archive_is_verified_fail_closed() {
        use sha2::Digest as _;
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("dsh-tether-bundle-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let apk = dir.join("base.apk");
        let bytes = b"rootfs-archive-bytes".to_vec();
        let asset = "assets/dsh-engine/rootfs-arm64.tar.zst";
        {
            let file = std::fs::File::create(&apk).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            zip.start_file("AndroidManifest.xml", opts).unwrap();
            zip.write_all(b"manifest").unwrap();
            zip.start_file(asset, opts).unwrap();
            zip.write_all(&bytes).unwrap();
            zip.finish().unwrap();
        }
        let expected = to_hex(&Sha512::digest(&bytes));
        let out = dir.join("out.part");
        assert!(copy_bundled_archive(&apk, asset, &out, &expected).unwrap());
        assert_eq!(std::fs::read(&out).unwrap(), bytes);
        // Wrong pin: fails closed and removes the partial copy.
        let out2 = dir.join("out2.part");
        let err = copy_bundled_archive(&apk, asset, &out2, &"0".repeat(128)).unwrap_err();
        assert!(err.to_string().contains("integrity check"));
        assert!(!out2.exists());
        // No bundled archive in this APK: caller may fall back to the pinned download.
        assert!(!copy_bundled_archive(&apk, "assets/dsh-engine/other.tar.zst", &dir.join("out3.part"), &expected).unwrap());
        // No APK at all (desktop/unit host): caller may fall back to the pinned download.
        assert!(!copy_bundled_archive(&dir.join("missing.apk"), asset, &dir.join("out4.part"), &expected).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zstd_fixture_round_trip() {
        let dir = std::env::temp_dir().join(format!("dsh-tether-extract-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let archive = dir.join("fixture.tar.zst");
        // Build a small tar.zst with one executable script using the zstd encoder.
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let data = b"#!/bin/sh\necho ok\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_mtime(0);
            header.set_cksum();
            builder.append_data(&mut header, "bin/hello", &data[..]).unwrap();
            builder.finish().unwrap();
        }
        let encoded = zstd::stream::encode_all(&tar_bytes[..], 3).unwrap();
        std::fs::write(&archive, &encoded).unwrap();
        let into = dir.join("root");
        std::fs::create_dir_all(&into).unwrap();
        let mut last = 0u8;
        extract_tar_zst(&archive, &into, |p| last = p).unwrap();
        assert_eq!(last, 100);
        let text = std::fs::read_to_string(into.join("bin/hello")).unwrap();
        assert_eq!(text, "#!/bin/sh\necho ok\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn make_archive(dir: &Path, build: impl FnOnce(&mut tar::Builder<&mut Vec<u8>>)) -> std::path::PathBuf {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            build(&mut builder);
            builder.finish().unwrap();
        }
        let archive = dir.join("test.tar.zst");
        let encoded = zstd::stream::encode_all(&tar_bytes[..], 3).unwrap();
        std::fs::write(&archive, &encoded).unwrap();
        archive
    }

    fn append(
        builder: &mut tar::Builder<&mut Vec<u8>>,
        path: &str,
        kind: tar::EntryType,
        mode: u32,
        link: Option<&str>,
        data: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(data.len() as u64);
        header.set_mode(mode);
        header.set_mtime(0);
        if let Some(target) = link {
            header.set_link_name(target).unwrap();
        }
        header.set_cksum();
        builder.append_data(&mut header, path, data).unwrap();
    }

    /// Real Android failure modes: hard links, symlinks, zero/garbage mtimes, read-only
    /// directories that arrive before their children.
    #[test]
    fn extraction_handles_links_readonly_dirs_and_zero_mtimes() {
        let dir = std::env::temp_dir().join(format!("dsh-tether-extract-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let archive = make_archive(&dir, |b| {
            append(b, "bin", tar::EntryType::Directory, 0o755, None, &[]);
            append(b, "bin/tool", tar::EntryType::Regular, 0o755, None, b"#!/bin/sh\necho ok\n");
            append(b, "bin/sh", tar::EntryType::Symlink, 0o777, Some("tool"), &[]);
            append(b, "bin/alias", tar::EntryType::Link, 0o755, Some("bin/tool"), &[]);
            append(b, "ro", tar::EntryType::Directory, 0o555, None, &[]);
            append(b, "ro/data", tar::EntryType::Regular, 0o444, None, b"secret");
        });
        let into = dir.join("root");
        std::fs::create_dir_all(&into).unwrap();
        let mut last = 0u8;
        extract_tar_zst(&archive, &into, |p| last = p).unwrap();
        assert_eq!(last, 100);
        assert_eq!(std::fs::read_to_string(into.join("bin/tool")).unwrap(), "#!/bin/sh\necho ok\n");
        assert_eq!(std::fs::read_to_string(into.join("bin/alias")).unwrap(), "#!/bin/sh\necho ok\n");
        assert_eq!(std::fs::read_link(into.join("bin/sh")).unwrap(), PathBuf::from("tool"));
        assert_eq!(std::fs::read_to_string(into.join("ro/data")).unwrap(), "secret");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(into.join("bin/tool")).unwrap().permissions().mode();
            assert_ne!(mode & 0o111, 0);
            let mode = std::fs::metadata(into.join("ro")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o555);
            let _ = std::fs::set_permissions(into.join("ro"), std::fs::Permissions::from_mode(0o755));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extraction_rejects_paths_outside_the_root() {
        let dir = std::env::temp_dir().join(format!("dsh-tether-extract-escape-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // tar::Builder refuses `..` paths, so write the header by hand.
        let data = b"bad";
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        {
            let name = b"../escape.txt";
            header.as_old_mut().name[..name.len()].copy_from_slice(name);
        }
        header.set_cksum();
        let mut tar_bytes = header.as_bytes().to_vec();
        tar_bytes.extend_from_slice(data);
        while tar_bytes.len() % 512 != 0 {
            tar_bytes.push(0);
        }
        tar_bytes.extend_from_slice(&[0u8; 1024]);
        let archive = dir.join("escape.tar.zst");
        std::fs::write(&archive, zstd::stream::encode_all(&tar_bytes[..], 3).unwrap()).unwrap();
        let into = dir.join("root");
        std::fs::create_dir_all(&into).unwrap();
        let err = extract_tar_zst(&archive, &into, |_| {}).unwrap_err();
        assert!(format!("{err:#}").contains("outside the root"), "unexpected error: {err:#}");
        assert!(!dir.join("escape.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extraction_rejects_writing_through_a_symlink() {
        let dir = std::env::temp_dir().join(format!("dsh-tether-extract-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let archive = make_archive(&dir, |b| {
            append(b, "link", tar::EntryType::Symlink, 0o777, Some("."), &[]);
            append(b, "link/evil.txt", tar::EntryType::Regular, 0o644, None, b"bad");
        });
        let into = dir.join("root");
        std::fs::create_dir_all(&into).unwrap();
        let err = extract_tar_zst(&archive, &into, |_| {}).unwrap_err();
        assert!(format!("{err:#}").contains("outside the root"), "unexpected error: {err:#}");
        assert!(!into.join("evil.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_space_preflight_covers_archive_and_unpacked_tree() {
        let mut lock = load_lock().expect("lock parses");
        // The measured rootfs unpacks to 736,566,272 bytes of tar (~791 MiB on disk).
        assert!(lock.rootfs.unpacked_bytes >= 600 * 1024 * 1024, "lock unpackedBytes is the old 176 MiB guess");
        lock.rootfs.bytes = 132_899_047;
        let need = required_extract_bytes(&lock);
        assert!(need >= lock.rootfs.bytes.saturating_add(lock.rootfs.unpacked_bytes));
        // The old 500 MiB + archive check let extraction start and run out of space half-way.
        assert!(need >= 1000 * 1024 * 1024, "pre-flight need is only {need} bytes");
    }
}
