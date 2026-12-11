//! Progressive HTTP source: downloads an audio file in ranged chunks on a
//! background thread and exposes it as `Read + Seek`.
//!
//! googlevideo throttles single long requests, so we fetch fixed-size ranges.
//! Reads block until the requested bytes have arrived. The whole file is kept
//! in memory: a 4-minute AAC track at 128 kbps is about 4 MB.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const CHUNK: u64 = 512 * 1024;

struct Shared {
    data: Vec<u8>,
    total: Option<u64>,
    error: Option<String>,
    done: bool,
}

pub struct HttpStream {
    shared: Arc<(Mutex<Shared>, Condvar)>,
    cancel: Arc<AtomicBool>,
    pos: u64,
}

impl HttpStream {
    /// Starts downloading `url`. `size_hint` is the `clen` query parameter when
    /// the URL carries one, which saves us from having to parse Content-Range.
    pub fn open(agent: ureq::Agent, url: String) -> Self {
        let size_hint = content_length_from_url(&url);
        let shared = Arc::new((
            Mutex::new(Shared {
                data: Vec::with_capacity(size_hint.unwrap_or(4 << 20) as usize),
                total: size_hint,
                error: None,
                done: false,
            }),
            Condvar::new(),
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let (s, c) = (shared.clone(), cancel.clone());
        std::thread::Builder::new()
            .name("http-stream".into())
            .spawn(move || download(agent, url, s, c))
            .expect("spawn downloader");
        Self {
            shared,
            cancel,
            pos: 0,
        }
    }

    pub fn total_len(&self) -> Option<u64> {
        self.shared.0.lock().unwrap().total
    }

    /// Fraction downloaded, for a buffering indicator.
    pub fn progress(&self) -> f32 {
        let g = self.shared.0.lock().unwrap();
        match g.total {
            Some(t) if t > 0 => g.data.len() as f32 / t as f32,
            _ => 0.0,
        }
    }
}

impl Drop for HttpStream {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

fn content_length_from_url(url: &str) -> Option<u64> {
    url.split(['?', '&'])
        .find_map(|kv| kv.strip_prefix("clen="))
        .and_then(|v| v.parse().ok())
}

fn download(
    agent: ureq::Agent,
    url: String,
    shared: Arc<(Mutex<Shared>, Condvar)>,
    cancel: Arc<AtomicBool>,
) {
    let (lock, cvar) = &*shared;
    let mut offset = 0u64;
    let mut retries = 0;
    let mut buf = Vec::with_capacity(CHUNK as usize);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        let total = lock.lock().unwrap().total;
        if let Some(t) = total
            && offset >= t
        {
            break;
        }
        let end = match total {
            Some(t) => (offset + CHUNK).min(t) - 1,
            None => offset + CHUNK - 1,
        };
        let result = agent
            .get(&url)
            .header("Range", &format!("bytes={offset}-{end}"))
            .call()
            .map_err(|e| e.to_string())
            .and_then(|mut resp| {
                if total.is_none() {
                    let t = resp
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.rsplit('/').next())
                        .and_then(|v| v.parse::<u64>().ok());
                    lock.lock().unwrap().total = t;
                }
                buf.clear();
                resp.body_mut()
                    .as_reader()
                    .read_to_end(&mut buf)
                    .map_err(|e| e.to_string())
            });
        match result {
            Ok(0) => break,
            Ok(n) => {
                retries = 0;
                offset += n as u64;
                let mut g = lock.lock().unwrap();
                g.data.extend_from_slice(&buf);
                drop(g);
                cvar.notify_all();
            }
            Err(e) if retries < 4 => {
                retries += 1;
                eprintln!("stream chunk at {offset} failed ({e}), retry {retries}");
                std::thread::sleep(Duration::from_millis(300 * retries));
            }
            Err(e) => {
                lock.lock().unwrap().error = Some(e);
                break;
            }
        }
    }
    let mut g = lock.lock().unwrap();
    g.done = true;
    if g.total.is_none() {
        g.total = Some(g.data.len() as u64);
    }
    drop(g);
    cvar.notify_all();
}

impl Read for HttpStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap();
        loop {
            let have = g.data.len() as u64;
            if self.pos < have {
                let start = self.pos as usize;
                let n = out.len().min(have as usize - start);
                out[..n].copy_from_slice(&g.data[start..start + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            if g.done {
                return match &g.error {
                    Some(e) => Err(io::Error::other(e.clone())),
                    None => Ok(0),
                };
            }
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(0);
            }
            g = cvar.wait_timeout(g, Duration::from_millis(250)).unwrap().0;
        }
    }
}

impl Seek for HttpStream {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let new = match to {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::Current(d) => self.pos as i64 + d,
            SeekFrom::End(d) => {
                // Wait for the length to be known.
                let (lock, cvar) = &*self.shared;
                let mut g = lock.lock().unwrap();
                while g.total.is_none() && !g.done {
                    g = cvar.wait_timeout(g, Duration::from_millis(250)).unwrap().0;
                }
                g.total.unwrap_or(g.data.len() as u64) as i64 + d
            }
        };
        if new < 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek before start"));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn clen_is_parsed() {
        assert_eq!(
            super::content_length_from_url("https://x/videoplayback?a=1&clen=3449447&dur=1"),
            Some(3449447)
        );
        assert_eq!(super::content_length_from_url("https://x/?a=1"), None);
    }
}
