//! Images for the native chat API: validating `submit_images` uploads and building the small,
//! bounded thumbnails that snapshots embed for user and tool images.
//!
//! Uploads are untrusted bytes. They are sniffed against their declared type, bounded in
//! dimensions and decoder allocation before any full decode, saved under Hux's own paste
//! directory (never a client-chosen path) and normalized with the same rules as a TUI paste.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;

use image::{DynamicImage, GenericImageView, ImageFormat, ImageReader, Limits};
use hux_core::ImageAttachment;
use hux_core::chat::{
    ChatImageInput, ChatImageRef, ChatThumbnail, ChatThumbnailOmitted, MAX_SUBMIT_IMAGE_BYTES,
    MAX_THUMBNAILS_PER_ITEM, THUMBNAIL_MAX_BYTES, THUMBNAIL_MAX_EDGE,
};

use crate::clipboard;
use crate::images::decode_base64;
use crate::selection::encode_base64;

/// Longest accepted source edge.
pub const MAX_SOURCE_EDGE: u32 = 16_384;
/// Most source pixels decoded (a 4 MiB file can claim far more).
pub const MAX_SOURCE_PIXELS: u64 = 40_000_000;
/// Decoded image bytes behind tool-result images considered for thumbnails.
const MAX_THUMBNAIL_SOURCE_BYTES: usize = 16 * 1024 * 1024;
/// Thumbnail cache entries kept per process.
const THUMBNAIL_CACHE_CAPACITY: usize = 256;

#[cfg(test)]
thread_local! {
    /// Tests keep uploads out of the real cache directory.
    pub static TEST_UPLOAD_DIR: std::cell::RefCell<Option<std::path::PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Where accepted uploads are saved: Hux's own paste directory, never a client path.
#[must_use]
pub fn upload_dir() -> std::path::PathBuf {
    #[cfg(test)]
    if let Some(dir) = TEST_UPLOAD_DIR.with(|d| d.borrow().clone()) {
        return dir;
    }
    clipboard::paste_dir()
}

/// An accepted upload: the attachment sent to the provider plus what the snapshot shows.
#[derive(Debug, Clone)]
pub struct AcceptedImage {
    pub attachment: ImageAttachment,
    pub name: Option<String>,
}

fn format_for(mime: &str) -> Option<ImageFormat> {
    match mime {
        "image/png" => Some(ImageFormat::Png),
        "image/jpeg" => Some(ImageFormat::Jpeg),
        "image/webp" => Some(ImageFormat::WebP),
        "image/gif" => Some(ImageFormat::Gif),
        _ => None,
    }
}

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_EDGE);
    limits.max_image_height = Some(MAX_SOURCE_EDGE);
    // RGBA8 for the largest permitted image, plus decoder slack.
    limits.max_alloc = Some(MAX_SOURCE_PIXELS * 4 + 64 * 1024 * 1024);
    limits
}

/// Decode `bytes` as `format` only after its header passes the dimension bounds.
fn bounded_decode(bytes: &[u8], format: ImageFormat) -> Result<DynamicImage, String> {
    let header = ImageReader::with_format(Cursor::new(bytes), format);
    let (w, h) = header
        .into_dimensions()
        .map_err(|_| "is not a decodable image".to_owned())?;
    if w == 0 || h == 0 || w > MAX_SOURCE_EDGE || h > MAX_SOURCE_EDGE {
        return Err(format!("dimensions {w}x{h} exceed {MAX_SOURCE_EDGE} px"));
    }
    if u64::from(w) * u64::from(h) > MAX_SOURCE_PIXELS {
        return Err(format!("{w}x{h} exceeds {MAX_SOURCE_PIXELS} pixels"));
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits());
    reader
        .decode()
        .map_err(|_| "is not a decodable image".to_owned())
}

/// Keel already saved these uploads. Only read explicitly supplied attachments,
/// never paths found in prompt text. Leave unreadable markers visible as text.
pub(crate) fn compose_images(paths: &[std::path::PathBuf]) -> Vec<ImageAttachment> {
    use hux_core::chat::{MAX_SUBMIT_IMAGES, MAX_SUBMIT_TOTAL_IMAGE_BYTES};
    use std::io::Read;

    let mut remaining = MAX_SUBMIT_TOTAL_IMAGE_BYTES;
    paths.iter().take(MAX_SUBMIT_IMAGES).filter_map(|path| {
        let file = std::fs::File::open(path).ok()?;
        let mut bytes = Vec::new();
        let limit = remaining.min(MAX_SUBMIT_IMAGE_BYTES);
        file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > limit {
            return None;
        }
        remaining -= bytes.len();
        // A clipboard screenshot's extension need not match its encoded bytes.
        let format = image::guess_format(&bytes).ok()?;
        let mime = format.to_mime_type();
        let img = bounded_decode(&bytes, format_for(mime)?).ok()?;
        let mut att = clipboard::normalize_decoded(mime, &bytes, img).ok()?.attachment;
        att.path = Some(path.to_str()?.to_owned());
        Some(att)
    }).collect()
}

/// Validate one upload. Errors are short and name no host paths.
pub fn accept(input: &ChatImageInput) -> Result<(Vec<u8>, DynamicImage), String> {
    let declared =
        format_for(&input.mime_type).ok_or_else(|| "unsupported image type".to_owned())?;
    let bytes = decode_base64(&input.data_base64).ok_or_else(|| "invalid base64".to_owned())?;
    if bytes.is_empty() || bytes.len() > MAX_SUBMIT_IMAGE_BYTES {
        return Err(format!("image exceeds {MAX_SUBMIT_IMAGE_BYTES} bytes"));
    }
    let sniffed = image::guess_format(&bytes).map_err(|_| "is not an image".to_owned())?;
    if sniffed != declared {
        return Err(format!(
            "content is not {} (looks like {})",
            input.mime_type,
            sniffed.to_mime_type()
        ));
    }
    let img = bounded_decode(&bytes, declared)?;
    Ok((bytes, img))
}

/// Validate every upload, save each original in `paste_dir` and normalize it for the provider.
/// All-or-nothing: any invalid image rejects the whole submit.
pub fn accept_all(
    inputs: &[ChatImageInput],
    paste_dir: &Path,
) -> Result<Vec<AcceptedImage>, String> {
    let mut decoded = Vec::with_capacity(inputs.len());
    for (i, input) in inputs.iter().enumerate() {
        let (bytes, img) = accept(input).map_err(|e| format!("images[{i}]: {e}"))?;
        decoded.push((bytes, img));
    }
    let mut out = Vec::with_capacity(inputs.len());
    for (i, ((bytes, img), input)) in decoded.into_iter().zip(inputs).enumerate() {
        let mut attachment = clipboard::normalize_decoded(&input.mime_type, &bytes, img)
            .map_err(|e| format!("images[{i}]: {e}"))?
            .attachment;
        attachment.path = clipboard::save_paste(paste_dir, &input.mime_type, &bytes)
            .map(|p| p.display().to_string())
            .ok();
        out.push(AcceptedImage {
            attachment,
            name: input.name.clone(),
        });
    }
    Ok(out)
}

/// The provider prompt for an image submit: the text, then one marker per image (its saved
/// path, as for a TUI paste, so later turns and handoffs can reopen it).
#[must_use]
pub fn prompt_with_markers(text: &str, images: &[AcceptedImage]) -> String {
    let markers: Vec<String> = images
        .iter()
        .enumerate()
        .map(|(i, img)| {
            img.attachment
                .path
                .clone()
                .unwrap_or_else(|| format!("[image #{}]", i + 1))
        })
        .collect();
    let text = text.trim();
    if text.is_empty() {
        markers.join("\n")
    } else {
        format!("{text}\n\n{}", markers.join("\n"))
    }
}

/// Thumbnail and source facts for one image, cached per transcript item revision.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Preview {
    width: Option<u32>,
    height: Option<u32>,
    bytes: Option<u64>,
    thumbnail: Result<ChatThumbnail, ChatThumbnailOmitted>,
}

fn encode_thumbnail(img: &DynamicImage) -> Option<ChatThumbnail> {
    for edge in [THUMBNAIL_MAX_EDGE, 384, 256] {
        let small = if img.width().max(img.height()) > edge {
            img.resize(edge, edge, image::imageops::FilterType::Lanczos3)
        } else {
            img.clone()
        };
        let (width, height) = small.dimensions();
        let mut png = Vec::new();
        if small
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .is_ok()
            && png.len() <= THUMBNAIL_MAX_BYTES
        {
            return Some(ChatThumbnail {
                mime_type: "image/png".into(),
                data_base64: encode_base64(&png),
                width,
                height,
            });
        }
        let rgb = DynamicImage::ImageRgb8(small.to_rgb8());
        for quality in [85, 72] {
            let mut jpeg = Vec::new();
            if image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut Cursor::new(&mut jpeg),
                quality,
            )
            .encode_image(&rgb)
            .is_ok()
                && jpeg.len() <= THUMBNAIL_MAX_BYTES
            {
                return Some(ChatThumbnail {
                    mime_type: "image/jpeg".into(),
                    data_base64: encode_base64(&jpeg),
                    width,
                    height,
                });
            }
        }
    }
    None
}

fn preview(att: &ImageAttachment) -> Preview {
    let empty = |why| Preview {
        width: None,
        height: None,
        bytes: None,
        thumbnail: Err(why),
    };
    if att.data.len() > MAX_THUMBNAIL_SOURCE_BYTES / 3 * 4 + 4 {
        return empty(ChatThumbnailOmitted::TooLarge);
    }
    let Some(bytes) = decode_base64(&att.data) else {
        return empty(ChatThumbnailOmitted::Undecodable);
    };
    let Ok(format) = image::guess_format(&bytes) else {
        return empty(ChatThumbnailOmitted::Undecodable);
    };
    let size = Some(bytes.len() as u64);
    match bounded_decode(&bytes, format) {
        Ok(img) => {
            let (w, h) = img.dimensions();
            Preview {
                width: Some(w),
                height: Some(h),
                bytes: size,
                thumbnail: encode_thumbnail(&img).ok_or(ChatThumbnailOmitted::TooLarge),
            }
        }
        Err(_) => Preview {
            bytes: size,
            ..empty(ChatThumbnailOmitted::Undecodable)
        },
    }
}

/// Content key: FNV-1a over the MIME type and base64 data, plus the data length. Hashing is
/// far cheaper than decoding, and survives tool items changing revision while they stream.
fn content_key(att: &ImageAttachment) -> (u64, usize) {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in att.mime_type.bytes().chain([0]).chain(att.data.bytes()) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    (h, att.data.len())
}

/// Bounded cache of previews keyed by image content.
#[derive(Debug, Default)]
pub struct ThumbnailCache {
    entries: HashMap<(u64, usize), Preview>,
}

impl ThumbnailCache {
    /// Project an item's `images` into snapshot refs.
    pub fn refs(
        &mut self,
        images: &[ImageAttachment],
        names: &[Option<String>],
    ) -> Vec<ChatImageRef> {
        images
            .iter()
            .enumerate()
            .map(|(i, att)| {
                let name = names.get(i).cloned().flatten();
                if i >= MAX_THUMBNAILS_PER_ITEM {
                    return ChatImageRef {
                        mime_type: att.mime_type.clone(),
                        path: att.path.clone(),
                        name,
                        width: None,
                        height: None,
                        bytes: None,
                        thumbnail: None,
                        thumbnail_omitted: Some(ChatThumbnailOmitted::TooMany),
                    };
                }
                let key = content_key(att);
                if self.entries.len() >= THUMBNAIL_CACHE_CAPACITY
                    && !self.entries.contains_key(&key)
                {
                    self.entries.clear();
                }
                let p = self
                    .entries
                    .entry(key)
                    .or_insert_with(|| preview(att))
                    .clone();
                let (thumbnail, thumbnail_omitted) = match p.thumbnail {
                    Ok(t) => (Some(t), None),
                    Err(why) => (None, Some(why)),
                };
                ChatImageRef {
                    mime_type: att.mime_type.clone(),
                    path: att.path.clone(),
                    name,
                    width: p.width,
                    height: p.height,
                    bytes: p.bytes,
                    thumbnail,
                    thumbnail_omitted,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x ^ y) % 256) as u8])
        });
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn input(mime: &str, bytes: &[u8]) -> ChatImageInput {
        ChatImageInput {
            mime_type: mime.into(),
            data_base64: encode_base64(bytes),
            name: None,
        }
    }

    #[test]
    fn accepts_matching_images_and_rejects_mismatched_or_bombed_ones() {
        let ok = png(40, 30);
        let (_, img) = accept(&input("image/png", &ok)).unwrap();
        assert_eq!(img.dimensions(), (40, 30));
        let err = accept(&input("image/jpeg", &ok)).unwrap_err();
        assert!(err.contains("looks like image/png"), "{err}");
        assert!(accept(&input("image/png", b"not an image at all")).is_err());
        assert!(
            accept(&ChatImageInput {
                mime_type: "image/png".into(),
                data_base64: "!!!!".into(),
                name: None
            })
            .is_err()
        );
        // A tiny file claiming huge dimensions is refused before decoding.
        let mut bomb = ok.clone();
        bomb[16..20].copy_from_slice(&20_000u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&20_000u32.to_be_bytes());
        let crc = crc32(&bomb[12..29]);
        bomb[29..33].copy_from_slice(&crc.to_be_bytes());
        let err = accept(&input("image/png", &bomb)).unwrap_err();
        assert!(err.contains("exceed"), "{err}");
    }

    #[test]
    fn accept_all_is_all_or_nothing_and_saves_under_hux_dir() {
        let dir = std::env::temp_dir().join(format!("hux-chat-img-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = input("image/png", &png(10, 10));
        let bad = input("image/gif", &png(10, 10));
        let err = accept_all(&[good.clone(), bad], &dir).unwrap_err();
        assert!(err.starts_with("images[1]:"), "{err}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let mut named = good.clone();
        named.name = Some("../../etc/passwd".into());
        let out = accept_all(&[named, good], &dir).unwrap();
        assert_eq!(out.len(), 2);
        for img in &out {
            let path = Path::new(img.attachment.path.as_deref().unwrap());
            assert_eq!(
                path.parent(),
                Some(dir.as_path()),
                "name never picks the path"
            );
        }
        let prompt = prompt_with_markers("  look  ", &out);
        assert!(prompt.starts_with("look\n\n"));
        assert!(prompt.contains(out[1].attachment.path.as_deref().unwrap()));
        assert_eq!(
            prompt_with_markers("", &out[..1]),
            out[0].attachment.path.clone().unwrap()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn thumbnails_are_bounded_cached_and_capped_per_item() {
        let big = ImageAttachment {
            data: encode_base64(&png(1800, 1200)),
            mime_type: "image/png".into(),
            path: Some("/x/a.png".into()),
        };
        let mut cache = ThumbnailCache::default();
        let refs = cache.refs(std::slice::from_ref(&big), &[Some("a.png".into())]);
        let r = &refs[0];
        assert_eq!((r.width, r.height), (Some(1800), Some(1200)));
        assert_eq!(r.name.as_deref(), Some("a.png"));
        let t = r.thumbnail.as_ref().expect("thumbnail");
        assert!(t.width <= THUMBNAIL_MAX_EDGE && t.height <= THUMBNAIL_MAX_EDGE);
        assert!(decode_base64(&t.data_base64).unwrap().len() <= THUMBNAIL_MAX_BYTES);
        assert!(r.thumbnail_omitted.is_none());
        assert_eq!(cache.refs(std::slice::from_ref(&big), &[]).len(), 1);
        assert_eq!(cache.entries.len(), 1, "same content reuses the preview");

        let junk = ImageAttachment {
            data: "AAAA".into(),
            mime_type: "image/png".into(),
            path: None,
        };
        let refs = cache.refs(&vec![junk; MAX_THUMBNAILS_PER_ITEM + 1], &[]);
        assert_eq!(
            refs[0].thumbnail_omitted,
            Some(ChatThumbnailOmitted::Undecodable)
        );
        assert_eq!(
            refs[MAX_THUMBNAILS_PER_ITEM].thumbnail_omitted,
            Some(ChatThumbnailOmitted::TooMany)
        );
    }
}
