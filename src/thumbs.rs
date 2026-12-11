//! Thumbnail downloader with an on-disk cache and a small fixed worker pool.
//! Requests are served newest-first so the visible page loads before
//! anything the user has already scrolled or navigated past.

use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};

type Done = Box<dyn FnOnce(PathBuf) + Send>;

struct Job {
    url: String,
    px: u32,
    done: Done,
}

struct Queue {
    jobs: Vec<Job>,
}

#[derive(Clone)]
pub struct Loader {
    dir: PathBuf,
    q: Arc<(Mutex<Queue>, Condvar)>,
}

const WORKERS: usize = 4;
const MAX_PENDING: usize = 400;

fn key(url: &str, px: u32) -> String {
    // FNV-1a, enough to name cache files.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in url.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}_{px}")
}

/// File extension from magic bytes, so the image decoder picks the right format.
fn ext(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => "webp",
        [b'G', b'I', b'F', ..] => "gif",
        _ => "jpg",
    }
}

/// Finds an already-cached file for `stem` regardless of its extension.
fn cached(dir: &std::path::Path, stem: &str) -> Option<PathBuf> {
    ["jpg", "png", "webp", "gif"]
        .iter()
        .map(|e| dir.join(format!("{stem}.{e}")))
        .find(|p| p.is_file())
}

impl Loader {
    pub fn new(agent: ureq::Agent, dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        let q = Arc::new((Mutex::new(Queue { jobs: Vec::new() }), Condvar::new()));
        for i in 0..WORKERS {
            let (q, agent, dir) = (q.clone(), agent.clone(), dir.clone());
            std::thread::Builder::new()
                .name(format!("thumbs-{i}"))
                .spawn(move || worker(q, agent, dir))
                .expect("spawn thumb worker");
        }
        Self { dir, q }
    }

    /// Calls `done` with the local file path once the image is available.
    /// `px` is the largest side, in physical pixels, the image is shown at;
    /// bigger images are center-cropped to a square and scaled down so the
    /// UI never holds more pixels than it draws.
    pub fn request(&self, url: String, px: u32, done: impl FnOnce(PathBuf) + Send + 'static) {
        if let Some(path) = cached(&self.dir, &key(&url, px)) {
            done(path);
            return;
        }
        let (lock, cvar) = &*self.q;
        let mut g = lock.lock().unwrap();
        g.jobs.push(Job { url, px, done: Box::new(done) });
        if g.jobs.len() > MAX_PENDING {
            let excess = g.jobs.len() - MAX_PENDING;
            g.jobs.drain(..excess);
        }
        cvar.notify_one();
    }
}

fn worker(q: Arc<(Mutex<Queue>, Condvar)>, agent: ureq::Agent, dir: PathBuf) {
    let (lock, cvar) = &*q;
    loop {
        let Job { url, px, done } = {
            let mut g = lock.lock().unwrap();
            loop {
                if let Some(job) = g.jobs.pop() {
                    break job;
                }
                g = cvar.wait(g).unwrap();
            }
        };
        let stem = key(&url, px);
        if let Some(path) = cached(&dir, &stem) {
            done(path);
            continue;
        }
        let res = agent.get(&url).call().and_then(|mut r| {
            let mut buf = Vec::with_capacity(16 * 1024);
            r.body_mut()
                .as_reader()
                .take(4 << 20)
                .read_to_end(&mut buf)
                .map_err(ureq::Error::from)?;
            Ok(buf)
        });
        match res {
            Ok(bytes) if !bytes.is_empty() => {
                let (bytes, ext) = shrink(bytes, px);
                let path = dir.join(format!("{stem}.{ext}"));
                let tmp = dir.join(format!("{stem}.part"));
                if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
                    done(path);
                }
            }
            Ok(_) => {}
            Err(e) => eprintln!("thumbnail {url}: {e}"),
        }
    }
}

/// Center-crops to a square and scales down to `px` when the image is larger;
/// returns the bytes to store and their file extension.
fn shrink(bytes: Vec<u8>, px: u32) -> (Vec<u8>, &'static str) {
    let original_ext = ext(&bytes);
    let Ok(img) = image::load_from_memory(&bytes) else {
        return (bytes, original_ext);
    };
    let (w, h) = (img.width(), img.height());
    if w <= px && h <= px && w == h {
        return (bytes, original_ext);
    }
    let side = w.min(h);
    let cropped = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let scaled = if side > px {
        cropped.resize_exact(px, px, image::imageops::FilterType::Triangle)
    } else {
        cropped
    };
    let mut out = std::io::Cursor::new(Vec::with_capacity(16 * 1024));
    let rgb = scaled.to_rgb8();
    match image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&rgb) {
        Ok(()) => (out.into_inner(), "jpg"),
        Err(_) => (bytes, original_ext),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn shrinks_wide_image_to_square() {
        let img = image::RgbImage::from_pixel(480, 360, image::Rgb([200, 10, 10]));
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let (out, ext) = super::shrink(png.into_inner(), 96);
        assert_eq!(ext, "jpg");
        let back = image::load_from_memory(&out).unwrap();
        assert_eq!((back.width(), back.height()), (96, 96));
    }
}
