//! Read an image from the system clipboard for `Ctrl+V` image paste.
//!
//! Uses `wl-paste` on Wayland and `xclip` on X11. Large screenshots are
//! downscaled and re-encoded so a single paste stays within provider limits.
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use image::{DynamicImage, GenericImageView, ImageFormat};
use hux_core::ImageAttachment;
use tokio::process::Command;

use crate::selection::encode_base64;

/// Longest edge sent to the model. Larger images are downscaled.
pub const MAX_IMAGE_EDGE: u32 = 2000;
/// Largest encoded image (before base64) sent to the model.
pub const MAX_IMAGE_BYTES: usize = 3_500_000;
/// Largest clipboard payload read at all.
const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);

/// Image types we can pass through unchanged, most preferred first.
const PASSTHROUGH: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

/// A pasted image ready to attach, plus its pixel size for the notice.
#[derive(Debug, Clone)]
pub struct PastedImage {
    pub attachment: ImageAttachment,
    pub width: u32,
    pub height: u32,
}

/// Read the clipboard image, if any. Errors are short user-facing notices.
///
/// The original image is also saved under the paste directory and its path
/// recorded on the attachment, so the prompt can name a file that outlives
/// the turn (inline image bytes are not kept in conversation history).
pub async fn read_clipboard_image() -> Result<PastedImage, String> {
    let (mime, bytes) = read_raw().await?;
    let mut pasted = normalize(&mime, &bytes)?;
    pasted.attachment.path = save_paste(&paste_dir(), &mime, &bytes)
        .map(|p| p.display().to_string())
        .ok();
    Ok(pasted)
}

/// `$XDG_CACHE_HOME/hux/pastes` (or `~/.cache/hux/pastes`).
#[must_use]
pub fn paste_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("hux")
        .join("pastes")
}

/// Write the clipboard bytes to a new, uniquely named file in `dir`.
pub fn save_paste(dir: &Path, mime: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let ext = match mime {
        "image/jpeg" => "jpg",
        other => other
            .strip_prefix("image/")
            .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("img"),
    };
    std::fs::create_dir_all(dir)?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let pid = std::process::id();
    loop {
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = dir.join(format!("paste-{stamp}-{pid}-{seq}.{ext}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                std::io::Write::write_all(&mut file, bytes)?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

async fn read_raw() -> Result<(String, Vec<u8>), String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    if wayland && let Ok(types) = run("wl-paste", &["--list-types"]).await {
        let mime = pick_image_type(&String::from_utf8_lossy(&types))
            .ok_or_else(|| "Clipboard has no image".to_owned())?;
        let bytes = run("wl-paste", &["--no-newline", "--type", &mime]).await?;
        return Ok((mime, bytes));
    }
    if x11
        && let Ok(types) = run("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"]).await
    {
        let mime = pick_image_type(&String::from_utf8_lossy(&types))
            .ok_or_else(|| "Clipboard has no image".to_owned())?;
        let bytes = run("xclip", &["-selection", "clipboard", "-t", &mime, "-o"]).await?;
        return Ok((mime, bytes));
    }
    Err("Image paste needs wl-paste (Wayland) or xclip (X11)".to_owned())
}

async fn run(bin: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| format!("Cannot run {bin}"))?;
    let output = tokio::time::timeout(TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| format!("{bin} timed out"))?
        .map_err(|_| format!("{bin} failed"))?;
    if !output.status.success() {
        return Err("Clipboard has no image".to_owned());
    }
    if output.stdout.len() > MAX_CLIPBOARD_BYTES {
        return Err("Clipboard image is too large".to_owned());
    }
    Ok(output.stdout)
}

/// Choose the best image MIME type from a newline-separated type list.
#[must_use]
pub fn pick_image_type(types: &str) -> Option<String> {
    let offered: Vec<&str> = types.lines().map(str::trim).collect();
    PASSTHROUGH
        .iter()
        .find(|want| offered.contains(want))
        .map(|s| (*s).to_owned())
        .or_else(|| {
            offered
                .iter()
                .find(|t| t.starts_with("image/") && t.len() > "image/".len())
                .map(|s| (*s).to_owned())
        })
}

/// Validate, downscale and re-encode as needed.
pub fn normalize(mime: &str, bytes: &[u8]) -> Result<PastedImage, String> {
    if bytes.is_empty() {
        return Err("Clipboard has no image".to_owned());
    }
    let img =
        image::load_from_memory(bytes).map_err(|_| "Unsupported clipboard image".to_owned())?;
    normalize_decoded(mime, bytes, img)
}

/// [`normalize`] for an image the caller already decoded (with its own bounds) from `bytes`.
pub fn normalize_decoded(
    mime: &str,
    bytes: &[u8],
    img: DynamicImage,
) -> Result<PastedImage, String> {
    let (width, height) = img.dimensions();
    let fits = width.max(height) <= MAX_IMAGE_EDGE && bytes.len() <= MAX_IMAGE_BYTES;
    if fits && PASSTHROUGH.contains(&mime) {
        return Ok(PastedImage {
            attachment: ImageAttachment {
                data: encode_base64(bytes),
                mime_type: mime.to_owned(),
                path: None,
            },
            width,
            height,
        });
    }
    let img = if width.max(height) > MAX_IMAGE_EDGE {
        img.resize(
            MAX_IMAGE_EDGE,
            MAX_IMAGE_EDGE,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    let (width, height) = img.dimensions();
    let (mime, encoded) = encode(&img)?;
    Ok(PastedImage {
        attachment: ImageAttachment {
            data: encode_base64(&encoded),
            mime_type: mime.to_owned(),
            path: None,
        },
        width,
        height,
    })
}

fn encode(img: &DynamicImage) -> Result<(&'static str, Vec<u8>), String> {
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|_| "Could not encode clipboard image".to_owned())?;
    if png.len() <= MAX_IMAGE_BYTES {
        return Ok(("image/png", png));
    }
    let mut jpeg = Vec::new();
    let rgb = DynamicImage::ImageRgb8(img.to_rgb8());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut Cursor::new(&mut jpeg), 85)
        .encode_image(&rgb)
        .map_err(|_| "Could not encode clipboard image".to_owned())?;
    if jpeg.len() > MAX_IMAGE_BYTES {
        return Err("Clipboard image is too large".to_owned());
    }
    Ok(("image/jpeg", jpeg))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            w,
            h,
            image::Rgba([10, 20, 30, 255]),
        ));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn picks_preferred_image_type() {
        assert_eq!(
            pick_image_type("text/plain\nimage/jpeg\nimage/png\n").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            pick_image_type("image/bmp\nTARGETS").as_deref(),
            Some("image/bmp")
        );
        assert_eq!(pick_image_type("text/plain\nUTF8_STRING"), None);
        assert_eq!(pick_image_type("image/"), None);
    }

    #[test]
    fn small_png_passes_through_unchanged() {
        let bytes = png(40, 30);
        let out = normalize("image/png", &bytes).unwrap();
        assert_eq!(out.attachment.mime_type, "image/png");
        assert_eq!(out.attachment.data, encode_base64(&bytes));
        assert_eq!((out.width, out.height), (40, 30));
    }

    #[test]
    fn large_image_is_downscaled() {
        let bytes = png(4000, 1000);
        let out = normalize("image/png", &bytes).unwrap();
        assert_eq!((out.width, out.height), (2000, 500));
        assert_eq!(out.attachment.mime_type, "image/png");
    }

    #[test]
    fn saves_original_bytes_with_matching_extension() {
        let dir = std::env::temp_dir().join(format!("hux-paste-test-{}", uuid::Uuid::new_v4()));
        let bytes = png(5, 5);
        let a = save_paste(&dir, "image/png", &bytes).unwrap();
        let b = save_paste(&dir, "image/jpeg", b"x").unwrap();
        assert_ne!(a, b);
        assert_eq!(a.extension().unwrap(), "png");
        assert_eq!(b.extension().unwrap(), "jpg");
        assert_eq!(std::fs::read(&a).unwrap(), bytes);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_garbage() {
        assert!(normalize("image/png", b"not an image").is_err());
        assert!(normalize("image/png", b"").is_err());
    }
}
