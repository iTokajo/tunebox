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

/// Release asset for this platform.
fn asset_name() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("yt-dlp_macos")
    } else if cfg!(target_os = "windows") {
        Some("yt-dlp.exe")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("yt-dlp_linux")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("yt-dlp_linux_aarch64")
    } else {
        None
    }
}

fn exe_name() -> &'static str {
    if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" }
}

pub fn managed_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("ytmusic-standalone")
        .join("bin")
}

pub fn managed_path() -> PathBuf {
    managed_dir().join(exe_name())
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
        let Some(asset) = asset_name() else {
            bail!("no official yt-dlp build for this platform; install yt-dlp and restart");
        };
        let sums = String::from_utf8_lossy(&self.get_bytes(&format!("{RELEASE}SHA2-256SUMS"), 1 << 20)?)
            .into_owned();
        let expected = sums
            .lines()
            .find_map(|l| {
                let (hash, name) = l.split_once(char::is_whitespace)?;
                (name.trim().trim_start_matches('*') == asset).then(|| hash.to_lowercase())
            })
            .with_context(|| format!("{asset} missing from the release checksums"))?;
        let bytes = self.get_bytes(&format!("{RELEASE}{asset}"), 200 << 20)?;
        let actual = crate::sha256::hex(&bytes);
        if actual != expected {
            bail!("checksum mismatch for {asset}");
        }
        let dir = managed_dir();
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("{}.part", exe_name()));
        std::fs::write(&tmp, &bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
        }
        let path = managed_path();
        std::fs::rename(&tmp, &path)?;
        stamp_update();
        Ok(path)
    }

    /// Runs `yt-dlp -U` on our managed copy at most once a week.
    pub fn maybe_update(&self) {
        let path = managed_path();
        if !path.is_file() || !update_due() {
            return;
        }
        stamp_update();
        match command(&path).arg("-U").output() {
            Ok(o) if o.status.success() => {}
            Ok(o) => eprintln!("yt-dlp update failed: {}", String::from_utf8_lossy(&o.stderr)),
            Err(e) => eprintln!("yt-dlp update failed: {e}"),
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
