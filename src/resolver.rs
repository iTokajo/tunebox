//! Turns a video id into a direct audio URL using yt-dlp, with a small cache
//! so the next track can be resolved ahead of time.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// googlevideo links are valid for ~6 h; refresh well before that.
const TTL: Duration = Duration::from_secs(60 * 60 * 4);

/// A playable stream: URL plus a human label such as "AAC 256 kbps".
#[derive(Clone, Debug)]
pub struct Stream {
    pub url: String,
    pub quality: String,
}

enum Entry {
    Pending,
    Ready(Stream, Instant),
    Failed(String),
}

type TokenFn = Arc<dyn Fn() -> Option<String> + Send + Sync>;

type Status = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct Resolver {
    ytdlp: Arc<crate::ytdlp::YtDlp>,
    status: Status,
    token: TokenFn,
    cache: Arc<(Mutex<HashMap<String, Entry>>, Condvar)>,
}

impl Resolver {
    pub fn new(
        agent: ureq::Agent,
        ytdlp: Option<String>,
        status: impl Fn(&str) + Send + Sync + 'static,
        token: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Self {
        let this = Self {
            ytdlp: Arc::new(crate::ytdlp::YtDlp::new(agent, ytdlp)),
            status: Arc::new(status),
            token: Arc::new(token),
            cache: Arc::new((Mutex::new(HashMap::new()), Condvar::new())),
        };
        // Get yt-dlp ready (download or weekly update) before the first song.
        let t = this.clone();
        std::thread::spawn(move || {
            match t.ytdlp.path(&*t.status) {
                Ok(p) => {
                    t.ytdlp.warm_up(&p);
                    // JS runtime for Premium-quality streams.
                    let _ = t.ytdlp.deno();
                }
                Err(e) => (t.status)(&format!("{e:#}")),
            }
            t.ytdlp.maybe_update();
        });
        this
    }


    /// Starts resolving in the background if not cached.
    pub fn prefetch(&self, video_id: &str) {
        let (lock, _) = &*self.cache;
        let mut map = lock.lock().unwrap();
        let fresh = matches!(map.get(video_id), Some(Entry::Pending))
            || matches!(map.get(video_id), Some(Entry::Ready(_, t)) if t.elapsed() < TTL);
        if fresh {
            return;
        }
        map.insert(video_id.to_string(), Entry::Pending);
        drop(map);
        let this = self.clone();
        let id = video_id.to_string();
        std::thread::spawn(move || {
            let res = this.run(&id);
            let (lock, cvar) = &*this.cache;
            let mut map = lock.lock().unwrap();
            map.insert(
                id,
                match res {
                    Ok(u) => Entry::Ready(u, Instant::now()),
                    Err(e) => Entry::Failed(format!("{e:#}")),
                },
            );
            // Keep the cache small.
            if map.len() > 64 {
                map.retain(|_, e| matches!(e, Entry::Ready(_, t) if t.elapsed() < TTL) || matches!(e, Entry::Pending));
            }
            cvar.notify_all();
        });
    }

    /// Blocks until the URL is known.
    pub fn resolve(&self, video_id: &str) -> Result<Stream> {
        self.prefetch(video_id);
        let (lock, cvar) = &*self.cache;
        let mut map = lock.lock().unwrap();
        loop {
            match map.get(video_id) {
                Some(Entry::Ready(u, _)) => return Ok(u.clone()),
                Some(Entry::Failed(e)) => {
                    let e = e.clone();
                    map.remove(video_id);
                    bail!(e)
                }
                _ => map = cvar.wait(map).unwrap(),
            }
        }
    }

    pub fn invalidate(&self, video_id: &str) {
        self.cache.0.lock().unwrap().remove(video_id);
    }

    fn run(&self, video_id: &str) -> Result<Stream> {
        // Signed in: ask through the TV client with the account's token,
        // which unlocks Premium AAC 256 kbps (format 141). Fall back to the
        // anonymous 128 kbps stream if that fails.
        if let Some(token) = (self.token)()
            && let Some(deno) = self.ytdlp.deno()
        {
            match self.run_ytdlp(video_id, Some((&token, &deno))) {
                Ok(s) => return Ok(s),
                Err(e) => eprintln!("high-quality resolve failed, using 128 kbps: {e:#}"),
            }
        }
        self.run_ytdlp(video_id, None)
    }

    fn run_ytdlp(&self, video_id: &str, auth: Option<(&str, &std::path::Path)>) -> Result<Stream> {
        let exe = self.ytdlp.path(&*self.status)?;
        let mut cmd = crate::ytdlp::command(&exe);
        cmd.args(["--no-warnings", "--no-playlist", "--no-update"]);
        // Keep the token off the command line (visible to other processes):
        // pass it through a private, short-lived config file.
        let mut conf_file = None;
        match auth {
            Some((token, deno)) => {
                let dir = crate::ytdlp::managed_dir();
                let path = dir.join(format!("auth-{}.conf", std::process::id()));
                write_private(&path, &format!("--add-header \"Authorization:Bearer {token}\"\n"))?;
                cmd.arg("--config-locations").arg(&path);
                cmd.arg("--js-runtimes").arg(format!("deno:{}", deno.display()));
                cmd.args([
                    "--extractor-args",
                    "youtube:player_client=tv_downgraded;player_skip=initial_data",
                    "-f",
                    "141/140/139",
                ]);
                cmd.arg(format!("https://www.youtube.com/watch?v={video_id}"));
                conf_file = Some(path);
            }
            None => {
                // 140 = AAC 128k in MP4, which symphonia decodes natively.
                cmd.args(["-f", "140/139/bestaudio[acodec^=mp4a]"]);
                cmd.arg(format!("https://music.youtube.com/watch?v={video_id}"));
            }
        }
        cmd.args(["--print", "%(format_id)s %(abr)s %(url)s"]);
        let out = cmd.output();
        if let Some(p) = conf_file {
            let _ = std::fs::remove_file(p);
        }
        let out = out.with_context(|| format!("running {}", exe.display()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let line = err
                .lines()
                .rev()
                .find(|l| l.starts_with("ERROR"))
                .unwrap_or(err.trim());
            bail!("yt-dlp: {line}");
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let line = stdout.lines().find(|l| l.contains("http")).unwrap_or_default();
        let mut parts = line.splitn(3, ' ');
        let (fmt, abr, url) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default().trim(),
        );
        if !url.starts_with("http") {
            bail!("yt-dlp returned no URL");
        }
        let kbps = match fmt {
            "141" => "256".to_string(),
            "140" => "128".to_string(),
            "139" => "48".to_string(),
            _ => abr.split('.').next().unwrap_or("?").to_string(),
        };
        Ok(Stream {
            url: url.to_string(),
            quality: format!("AAC {kbps} kbps"),
        })
    }
}

fn write_private(path: &std::path::Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(text.as_bytes())?;
    Ok(())
}
