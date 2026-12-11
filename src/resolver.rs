//! Turns a video id into a direct audio URL using yt-dlp, with a small cache
//! so the next track can be resolved ahead of time.

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// googlevideo links are valid for ~6 h; refresh well before that.
const TTL: Duration = Duration::from_secs(60 * 60 * 4);

enum Entry {
    Pending,
    Ready(String, Instant),
    Failed(String),
}

type Status = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone)]
pub struct Resolver {
    ytdlp: Arc<crate::ytdlp::YtDlp>,
    status: Status,
    cache: Arc<(Mutex<HashMap<String, Entry>>, Condvar)>,
}

impl Resolver {
    pub fn new(
        agent: ureq::Agent,
        ytdlp: Option<String>,
        status: impl Fn(&str) + Send + Sync + 'static,
    ) -> Self {
        let this = Self {
            ytdlp: Arc::new(crate::ytdlp::YtDlp::new(agent, ytdlp)),
            status: Arc::new(status),
            cache: Arc::new((Mutex::new(HashMap::new()), Condvar::new())),
        };
        // Get yt-dlp ready (download or weekly update) before the first song.
        let t = this.clone();
        std::thread::spawn(move || {
            match t.ytdlp.path(&*t.status) {
                Ok(p) => t.ytdlp.warm_up(&p),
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
    pub fn resolve(&self, video_id: &str) -> Result<String> {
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

    fn run(&self, video_id: &str) -> Result<String> {
        // 140 = AAC 128k in MP4, which symphonia decodes natively.
        let exe = self.ytdlp.path(&*self.status)?;
        let out = crate::ytdlp::command(&exe)
            .args([
                "--no-warnings",
                "--no-playlist",
                "--no-update",
                "-f",
                "140/139/bestaudio[acodec^=mp4a]",
                "-g",
                &format!("https://music.youtube.com/watch?v={video_id}"),
            ])
            .output()
            .with_context(|| format!("running {}", exe.display()))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            let line = err
                .lines()
                .rev()
                .find(|l| l.starts_with("ERROR"))
                .unwrap_or(err.trim());
            bail!("yt-dlp: {line}");
        }
        let url = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_string();
        if !url.starts_with("http") {
            bail!("yt-dlp returned no URL");
        }
        Ok(url)
    }
}
