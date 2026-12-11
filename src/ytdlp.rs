//! Locates yt-dlp, or downloads the official standalone build into the app's
//! data folder on first use and keeps it updated.
//!
//! Order: a path set in config → our own managed copy → download the official
//! release (checksum-verified) into the data folder → one on PATH as fallback.

use anyhow::{Context, Result, bail};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const RELEASE: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/";
const UPDATE_EVERY: Duration = Duration::from_secs(7 * 24 * 3600);

/// Release asset for this platform and the executable inside it. These are
/// the unpacked ("onedir") builds: they start in well under a second, while
/// the single-file builds unpack themselves for ~5 s on every run.
fn asset() -> Option<(&'static str, &'static str)> {
    if cfg!(target_os = "macos") {
        Some(("yt-dlp_macos.zip", "yt-dlp_macos"))
    } else if cfg!(target_os = "windows") {
        Some(("yt-dlp_win.zip", "yt-dlp.exe"))
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(("yt-dlp_linux.zip", "yt-dlp_linux"))
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some(("yt-dlp_linux_aarch64.zip", "yt-dlp_linux_aarch64"))
    } else {
        None
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" }
}

fn dist_dir() -> PathBuf {
    managed_dir().join("yt-dlp")
}

pub fn managed_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(crate::config::APP_DIR_NAME)
        .join("bin")
}

pub fn managed_path() -> PathBuf {
    let exe = asset().map(|a| a.1).unwrap_or(exe_name());
    dist_dir().join(exe)
}

/// yt-dlp on PATH or in common install folders (GUI apps on macOS don't get
/// the shell's PATH).
fn system_path() -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/bin"));
    }
    for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        dirs.push(d.into());
    }
    dirs.into_iter().map(|d| d.join(exe_name())).find(|p| p.is_file())
}

/// A `Command` that never flashes a console window on Windows.
pub fn command(path: &Path) -> std::process::Command {
    #[allow(unused_mut)]
    let mut c = std::process::Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

pub struct YtDlp {
    configured: Option<PathBuf>,
    resolved: Mutex<Option<PathBuf>>,
    agent: ureq::Agent,
}

impl YtDlp {
    pub fn new(agent: ureq::Agent, configured: Option<String>) -> Self {
        Self {
            configured: configured.map(PathBuf::from),
            resolved: Mutex::new(None),
            agent,
        }
    }

    /// Returns a usable yt-dlp path, downloading it if needed. `status` is
    /// told when a (slow) download starts. Concurrent callers wait for the
    /// first one.
    pub fn path(&self, status: &dyn Fn(&str)) -> Result<PathBuf> {
        let mut g = self.resolved.lock().unwrap();
        if let Some(p) = g.as_ref()
            && p.is_file()
        {
            return Ok(p.clone());
        }
        // Prefer our own, auto-updated copy: system installs are often stale.
        let found = self
            .configured
            .clone()
            .filter(|p| p.is_file())
            .or_else(|| Some(managed_path()).filter(|p| p.is_file()));
        let path = match found {
            Some(p) => p,
            None => {
                status("Downloading yt-dlp (first run, about 35 MB)…");
                match self.download() {
                    Ok(p) => {
                        status("");
                        p
                    }
                    Err(e) => match system_path() {
                        Some(p) => {
                            eprintln!("yt-dlp download failed ({e:#}); using {}", p.display());
                            status("");
                            p
                        }
                        None => return Err(e.context("couldn't download yt-dlp")),
                    },
                }
            }
        };
        *g = Some(path.clone());
        Ok(path)
    }

    fn get_bytes(&self, url: &str, limit: u64) -> Result<Vec<u8>> {
        let mut resp = self.agent.get(url).call().with_context(|| format!("GET {url}"))?;
        let mut buf = Vec::new();
        resp.body_mut()
            .as_reader()
            .take(limit)
            .read_to_end(&mut buf)?;
        Ok(buf)
    }

    fn download(&self) -> Result<PathBuf> {
        let Some((zip_name, _)) = asset() else {
            bail!("no official yt-dlp build for this platform; install yt-dlp and restart");
        };
        let sums = String::from_utf8_lossy(&self.get_bytes(&format!("{RELEASE}SHA2-256SUMS"), 1 << 20)?)
            .into_owned();
        let expected = sums
            .lines()
            .find_map(|l| {
                let (hash, name) = l.split_once(char::is_whitespace)?;
                (name.trim().trim_start_matches('*') == zip_name).then(|| hash.to_lowercase())
            })
            .with_context(|| format!("{zip_name} missing from the release checksums"))?;
        let bytes = self.get_bytes(&format!("{RELEASE}{zip_name}"), 300 << 20)?;
        if crate::sha256::hex(&bytes) != expected {
            bail!("checksum mismatch for {zip_name}");
        }
        let root = managed_dir();
        std::fs::create_dir_all(&root)?;
        let tmp = root.join("yt-dlp.new");
        let _ = std::fs::remove_dir_all(&tmp);
        crate::unzip::extract(&bytes, &tmp)?;
        drop(bytes);
        let dist = dist_dir();
        let _ = std::fs::remove_dir_all(&dist);
        std::fs::rename(&tmp, &dist)?;
        // Old single-file build from earlier versions of the app.
        let _ = std::fs::remove_file(root.join(exe_name()));
        stamp_update();
        let path = managed_path();
        if !path.is_file() {
            bail!("{} missing from {zip_name}", path.display());
        }
        Ok(path)
    }

    /// Pays the one-time first-launch cost (e.g. macOS scanning the new
    /// files) in the background, before the user presses play.
    pub fn warm_up(&self, path: &Path) {
        let _ = command(path).arg("--version").output();
    }

    /// Once a week, installs a newer yt-dlp release if there is one.
    pub fn maybe_update(&self) {
        let path = managed_path();
        if !path.is_file() || !update_due() {
            return;
        }
        stamp_update();
        let installed = command(&path)
            .arg("--version")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        // /releases/latest redirects to /releases/tag/<version>.
        let latest = self
            .agent
            .get("https://github.com/yt-dlp/yt-dlp/releases/latest")
            .config()
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .call()
            .ok()
            .and_then(|r| {
                r.headers()
                    .get("location")
                    .and_then(|l| l.to_str().ok())
                    .and_then(|l| l.rsplit('/').next())
                    .map(str::to_string)
            });
        if let Some(latest) = latest
            && !latest.is_empty()
            && latest != installed
        {
            let mut g = self.resolved.lock().unwrap();
            match self.download() {
                Ok(p) => *g = Some(p),
                Err(e) => eprintln!("yt-dlp update failed: {e:#}"),
            }
        }
    }
}

fn stamp_path() -> PathBuf {
    managed_dir().join("last-update")
}

fn stamp_update() {
    let _ = std::fs::write(stamp_path(), b"");
}

fn update_due() -> bool {
    std::fs::metadata(stamp_path())
        .and_then(|m| m.modified())
        .map(|t| SystemTime::now().duration_since(t).unwrap_or_default() > UPDATE_EVERY)
        .unwrap_or(true)
}

// ---------------------------------------------------------------- Deno
//
// yt-dlp needs a JavaScript runtime to unscramble the Premium-quality
// (256 kbps) stream links. We fetch the official Deno build once.

fn deno_asset() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("deno-aarch64-apple-darwin.zip")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("deno-x86_64-apple-darwin.zip")
    } else if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
        Some("deno-x86_64-pc-windows-msvc.zip")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("deno-x86_64-unknown-linux-gnu.zip")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("deno-aarch64-unknown-linux-gnu.zip")
    } else {
        None
    }
}

pub fn deno_path() -> PathBuf {
    managed_dir()
        .join("deno")
        .join(if cfg!(windows) { "deno.exe" } else { "deno" })
}

impl YtDlp {
    /// Returns Deno's path, downloading it the first time. `None` when it
    /// isn't available (the app then plays 128 kbps).
    pub fn deno(&self) -> Option<PathBuf> {
        static LOCK: Mutex<()> = Mutex::new(());
        let _g = LOCK.lock().unwrap();
        let path = deno_path();
        if path.is_file() {
            return Some(path);
        }
        match self.download_deno() {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("deno download failed: {e:#}");
                None
            }
        }
    }

    fn download_deno(&self) -> Result<PathBuf> {
        let asset = deno_asset().context("no Deno build for this platform")?;
        let base = "https://github.com/denoland/deno/releases/latest/download/";
        let sum = String::from_utf8_lossy(&self.get_bytes(&format!("{base}{asset}.sha256sum"), 4096)?)
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_lowercase();
        let bytes = self.get_bytes(&format!("{base}{asset}"), 300 << 20)?;
        if crate::sha256::hex(&bytes) != sum {
            bail!("checksum mismatch for {asset}");
        }
        let dir = managed_dir().join("deno");
        let tmp = managed_dir().join("deno.new");
        let _ = std::fs::remove_dir_all(&tmp);
        crate::unzip::extract(&bytes, &tmp)?;
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::rename(&tmp, &dir)?;
        let path = deno_path();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        Ok(path)
    }
}

