//! Minimal ZIP extractor (stored + deflate, Unix modes and symlinks), used
//! to unpack yt-dlp's official "onedir" builds.

use anyhow::{Context, Result, bail};
use std::io::Read;
use std::path::{Component, Path};

fn u16le(b: &[u8], at: usize) -> Result<u16> {
    let s = b.get(at..at + 2).context("truncated zip")?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn u32le(b: &[u8], at: usize) -> Result<u32> {
    let s = b.get(at..at + 4).context("truncated zip")?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

pub fn extract(zip: &[u8], dest: &Path) -> Result<()> {
    // End of central directory: last occurrence of its signature.
    let eocd = (0..zip.len().saturating_sub(21))
        .rev()
        .find(|&i| zip[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
        .context("not a zip file")?;
    let entries = u16le(zip, eocd + 10)? as usize;
    let mut p = u32le(zip, eocd + 16)? as usize;
    std::fs::create_dir_all(dest)?;
    for _ in 0..entries {
        if u32le(zip, p)? != 0x0201_4b50 {
            bail!("bad central directory entry");
        }
        let method = u16le(zip, p + 10)?;
        let csize = u32le(zip, p + 20)? as usize;
        let name_len = u16le(zip, p + 28)? as usize;
        let extra_len = u16le(zip, p + 30)? as usize;
        let comment_len = u16le(zip, p + 32)? as usize;
        let ext_attr = u32le(zip, p + 38)?;
        let local = u32le(zip, p + 42)? as usize;
        let name = String::from_utf8_lossy(zip.get(p + 46..p + 46 + name_len).context("truncated zip")?)
            .into_owned();
        p += 46 + name_len + extra_len + comment_len;

        // Refuse paths that escape the destination.
        let rel = Path::new(&name);
        if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
            bail!("unsafe path in zip: {name}");
        }
        let out = dest.join(rel);
        if name.ends_with('/') {
            std::fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if u32le(zip, local)? != 0x0403_4b50 {
            bail!("bad local header for {name}");
        }
        let data_at = local + 30 + u16le(zip, local + 26)? as usize + u16le(zip, local + 28)? as usize;
        let raw = zip.get(data_at..data_at + csize).context("truncated zip data")?;
        let data = match method {
            0 => raw.to_vec(),
            8 => {
                let mut v = Vec::new();
                flate2::read::DeflateDecoder::new(raw).read_to_end(&mut v)?;
                v
            }
            m => bail!("unsupported zip compression {m} for {name}"),
        };
        let mode = ext_attr >> 16;
        #[cfg(unix)]
        if mode & 0o170000 == 0o120000 {
            let target = String::from_utf8_lossy(&data).into_owned();
            let _ = std::fs::remove_file(&out);
            std::os::unix::fs::symlink(target, &out)?;
            continue;
        }
        std::fs::write(&out, &data).with_context(|| format!("writing {}", out.display()))?;
        #[cfg(unix)]
        if mode & 0o777 != 0 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&out, std::fs::Permissions::from_mode(mode & 0o777))?;
        }
        let _ = mode;
    }
    Ok(())
}
