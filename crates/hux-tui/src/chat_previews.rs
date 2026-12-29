//! Persisted image previews for the native chat view, so user and tool images keep their
//! thumbnails after a resume (the live image side table only lives in memory).
//!
//! Writes: thumbnails are built from the in-memory images on a blocking thread (never the TUI
//! loop), only after the provider confirmed a user prompt was sent, and saved on the row they
//! belong to by the event loop. Reads: every restored field is validated and bounded; saved
//! paths are display-only and never opened.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Component, Path};

use image::{ImageFormat, ImageReader};
use hux_core::ImageAttachment;
use hux_core::SessionStore;
use hux_core::chat::{
    ChatImageRef, ChatThumbnail, ChatThumbnailOmitted, MAX_THUMBNAILS_PER_ITEM,
    THUMBNAIL_MAX_BYTES, THUMBNAIL_MAX_EDGE,
};
use hux_core::store::previews::{MAX_STORED_IMAGE_REFS, PreviewTarget};
use tokio::sync::mpsc;

use crate::chat_images::{MAX_SOURCE_EDGE, ThumbnailCache, upload_dir};
use crate::images::decode_base64;
use crate::selection::encode_base64;

/// Largest source size a restored ref may claim.
const MAX_CLAIMED_BYTES: u64 = 1 << 30;
const MAX_PATH_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 128;
const MAX_MIME_BYTES: usize = 64;
/// Tool previews being built at once; later tool images are not persisted (still shown live).
const MAX_TOOL_JOBS: usize = 16;

/// Finished previews for one row.
#[derive(Debug)]
pub struct Done {
    target: PreviewTarget,
    refs: Vec<ChatImageRef>,
}

/// Cloneable handle that builds user previews after a confirmed send.
#[derive(Debug, Clone)]
pub struct Sender(mpsc::UnboundedSender<Done>);

/// The opening user part of a turn whose images are being sent.
#[derive(Debug)]
pub struct UserPreview {
    pub target: PreviewTarget,
    pub images: Vec<ImageAttachment>,
    pub names: Vec<Option<String>>,
}

impl Sender {
    /// Build and queue previews for a prompt the provider accepted.
    pub fn sent(&self, preview: UserPreview) {
        build(
            self.0.clone(),
            preview.target,
            preview.images,
            preview.names,
        );
    }
}

fn build(
    tx: mpsc::UnboundedSender<Done>,
    target: PreviewTarget,
    images: Vec<ImageAttachment>,
    names: Vec<Option<String>>,
) {
    let job = move || {
        let mut refs = ThumbnailCache::default().refs(&images, &names);
        refs.truncate(MAX_STORED_IMAGE_REFS);
        let _ = tx.send(Done { target, refs });
    };
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn_blocking(job);
        }
        Err(_) => job(),
    }
}

/// Pending preview work, owned by the event loop.
#[derive(Debug)]
pub struct Queue {
    tx: mpsc::UnboundedSender<Done>,
    pub rx: mpsc::UnboundedReceiver<Done>,
    /// Tool rows with a build in flight, and the newest images that arrived meanwhile.
    tools: HashMap<(String, String, String), Option<Vec<ImageAttachment>>>,
}

impl Default for Queue {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx,
            tools: HashMap::new(),
        }
    }
}

fn tool_key(target: &PreviewTarget) -> Option<(String, String, String)> {
    match target {
        PreviewTarget::Tool {
            session_id,
            turn_id,
            tool_id,
        } => Some((session_id.clone(), turn_id.clone(), tool_id.clone())),
        PreviewTarget::User { .. } => None,
    }
}

impl Queue {
    #[must_use]
    pub fn sender(&self) -> Sender {
        Sender(self.tx.clone())
    }

    /// Tool images changed: build their previews, at most one build per tool row at a time
    /// (only the newest images are kept while one runs).
    pub fn tool(
        &mut self,
        session_id: &str,
        turn_id: &str,
        tool_id: &str,
        images: &[ImageAttachment],
    ) {
        if images.is_empty() {
            return;
        }
        let key = (
            session_id.to_owned(),
            turn_id.to_owned(),
            tool_id.to_owned(),
        );
        if let Some(next) = self.tools.get_mut(&key) {
            *next = Some(images.to_vec());
            return;
        }
        if self.tools.len() >= MAX_TOOL_JOBS {
            return;
        }
        self.tools.insert(key, None);
        let target = PreviewTarget::Tool {
            session_id: session_id.to_owned(),
            turn_id: turn_id.to_owned(),
            tool_id: tool_id.to_owned(),
        };
        build(self.tx.clone(), target, images.to_vec(), Vec::new());
    }

    /// Save finished previews, unless newer tool images superseded them.
    pub fn apply(&mut self, done: Done, store: &SessionStore) {
        if let Some(key) = tool_key(&done.target) {
            match self.tools.remove(&key) {
                Some(Some(newer)) => {
                    self.tools.insert(key, None);
                    build(self.tx.clone(), done.target, newer, Vec::new());
                    return;
                }
                Some(None) => {}
                None => return,
            }
        }
        if let Err(err) = store.save_chat_images(&done.target, &done.refs) {
            tracing::debug!(%err, "could not save chat image previews");
        }
    }

    /// Apply everything already finished (tests and shutdown).
    pub fn apply_ready(&mut self, store: &SessionStore) {
        while let Ok(done) = self.rx.try_recv() {
            self.apply(done, store);
        }
    }
}

fn valid_text(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)
}

fn valid_mime(s: &str) -> bool {
    s.len() <= MAX_MIME_BYTES
        && s.strip_prefix("image/").is_some_and(|sub| {
            !sub.is_empty()
                && sub
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
        })
}

/// A saved path is shown only when it is a plain file name in Hux's own upload directory.
fn display_path(path: Option<String>) -> Option<String> {
    let path = path.filter(|p| valid_text(p, MAX_PATH_BYTES))?;
    let p = Path::new(&path);
    let in_uploads = p.is_absolute()
        && p.parent() == Some(upload_dir().as_path())
        && p.components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    in_uploads.then_some(path)
}

/// A stored thumbnail, re-encoded canonically, if its bytes match its type and size.
fn thumbnail(t: ChatThumbnail) -> Option<ChatThumbnail> {
    let format = match t.mime_type.as_str() {
        "image/png" => ImageFormat::Png,
        "image/jpeg" => ImageFormat::Jpeg,
        _ => return None,
    };
    let edge = 1..=THUMBNAIL_MAX_EDGE;
    if !edge.contains(&t.width)
        || !edge.contains(&t.height)
        || t.data_base64.len() > THUMBNAIL_MAX_BYTES / 3 * 4 + 8
    {
        return None;
    }
    let bytes = decode_base64(&t.data_base64)?;
    if bytes.is_empty()
        || bytes.len() > THUMBNAIL_MAX_BYTES
        || image::guess_format(&bytes).ok()? != format
    {
        return None;
    }
    let dims = ImageReader::with_format(Cursor::new(&bytes), format)
        .into_dimensions()
        .ok()?;
    (dims == (t.width, t.height)).then(|| ChatThumbnail {
        mime_type: t.mime_type,
        data_base64: encode_base64(&bytes),
        width: t.width,
        height: t.height,
    })
}

/// Keep only well-formed, bounded refs. Invalid thumbnails are dropped (marked undecodable);
/// refs with an invalid type are dropped entirely.
#[must_use]
pub fn validate(refs: Vec<ChatImageRef>) -> Vec<ChatImageRef> {
    refs.into_iter()
        .take(MAX_STORED_IMAGE_REFS)
        .filter(|r| valid_mime(&r.mime_type))
        .enumerate()
        .map(|(i, r)| {
            let edge = |v: Option<u32>| v.filter(|v| (1..=MAX_SOURCE_EDGE).contains(v));
            let (thumb, omitted) = if i >= MAX_THUMBNAILS_PER_ITEM {
                (None, Some(ChatThumbnailOmitted::TooMany))
            } else {
                match r.thumbnail.map(thumbnail) {
                    Some(Some(t)) => (Some(t), None),
                    Some(None) => (None, Some(ChatThumbnailOmitted::Undecodable)),
                    None => (None, r.thumbnail_omitted),
                }
            };
            ChatImageRef {
                mime_type: r.mime_type,
                path: display_path(r.path),
                name: r
                    .name
                    .filter(|n| valid_text(n, MAX_NAME_BYTES) && !n.contains(['/', '\\'])),
                width: edge(r.width),
                height: edge(r.height),
                bytes: r.bytes.filter(|b| (1..=MAX_CLAIMED_BYTES).contains(b)),
                thumbnail: thumb,
                thumbnail_omitted: omitted,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::ImageRgb8(image::RgbImage::new(w, h))
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .unwrap();
        out
    }

    fn good(name: &str) -> ChatImageRef {
        ChatImageRef {
            mime_type: "image/png".into(),
            path: None,
            name: Some(name.into()),
            width: Some(40),
            height: Some(30),
            bytes: Some(100),
            thumbnail: Some(ChatThumbnail {
                mime_type: "image/png".into(),
                data_base64: encode_base64(&png(40, 30)),
                width: 40,
                height: 30,
            }),
            thumbnail_omitted: None,
        }
    }

    #[test]
    fn restored_refs_are_validated_and_bounded() {
        let dir = std::env::temp_dir().join(format!("hux-prev-{}", uuid::Uuid::new_v4()));
        crate::chat_images::TEST_UPLOAD_DIR.with(|d| *d.borrow_mut() = Some(dir.clone()));
        let mut ok = good("a.png");
        ok.path = Some(dir.join("paste-1.png").display().to_string());
        let mut lying = good("b.png");
        lying.thumbnail.as_mut().unwrap().width = 41; // header says 40
        let mut wrong_type = good("c.png");
        wrong_type.thumbnail.as_mut().unwrap().mime_type = "image/jpeg".into();
        let mut huge = good("d.png");
        huge.thumbnail.as_mut().unwrap().data_base64 = "A".repeat(THUMBNAIL_MAX_BYTES * 2);
        let mut foreign = good("../../etc/passwd");
        foreign.path = Some("/etc/passwd".into());
        foreign.width = Some(u32::MAX);
        foreign.bytes = Some(u64::MAX);
        let mut traversal = good("e.png");
        traversal.path = Some(dir.join("..").join("x.png").display().to_string());
        let mut svg = good("f");
        svg.mime_type = "text/html".into();
        let mut garbage = good("g");
        garbage.thumbnail.as_mut().unwrap().data_base64 = "!!!!".into();

        let out = validate(vec![
            ok, lying, wrong_type, huge, foreign, traversal, svg, garbage,
        ]);
        assert_eq!(out.len(), 7, "non-image types dropped");
        assert!(out[0].thumbnail.is_some() && out[0].path.is_some());
        for r in &out[1..4] {
            assert!(r.thumbnail.is_none());
            assert_eq!(r.thumbnail_omitted, Some(ChatThumbnailOmitted::Undecodable));
        }
        assert_eq!(
            out[4].path, None,
            "paths outside Hux's upload dir are not shown"
        );
        assert_eq!(out[4].name, None);
        assert_eq!((out[4].width, out[4].bytes), (None, None));
        assert_eq!(out[5].path, None);
        assert!(out[6].thumbnail.is_none());

        let many = validate(vec![good("x"); MAX_STORED_IMAGE_REFS + 4]);
        assert_eq!(many.len(), MAX_STORED_IMAGE_REFS);
        assert!(many[MAX_THUMBNAILS_PER_ITEM].thumbnail.is_none());
        assert_eq!(
            many[MAX_THUMBNAILS_PER_ITEM].thumbnail_omitted,
            Some(ChatThumbnailOmitted::TooMany)
        );
        crate::chat_images::TEST_UPLOAD_DIR.with(|d| *d.borrow_mut() = None);
    }

    #[tokio::test]
    async fn tool_previews_coalesce_and_superseded_builds_are_discarded() {
        let store = SessionStore::open_in_memory().unwrap();
        let sid = store
            .create_session("T", "fake", None, "/tmp", None)
            .unwrap()
            .id;
        let turn = store.begin_turn(&sid, "user", 1).unwrap();
        let meta = r#"{"id":"t1","title":"shot","status":"completed"}"#;
        store
            .write_turn_parts(
                &sid,
                &turn,
                &[hux_core::store::TurnPart {
                    part_no: 0,
                    role: "tool",
                    kind: "tool",
                    content: "shot",
                    meta: Some(meta),
                }],
                "fake",
                None,
                None,
            )
            .unwrap();
        let img = |w| ImageAttachment {
            data: encode_base64(&png(w, 10)),
            mime_type: "image/png".into(),
            path: None,
        };
        let mut q = Queue::default();
        q.tool(&sid, &turn, "t1", &[img(20)]);
        q.tool(&sid, &turn, "t1", &[img(30)]); // arrives while the first build runs
        let first = q.rx.recv().await.unwrap();
        q.apply(first, &store); // superseded: rebuilds with the newest images
        assert!(
            store.chat_messages(&sid).unwrap()[0]
                .unvalidated_chat_images()
                .is_none()
        );
        let second = q.rx.recv().await.unwrap();
        q.apply(second, &store);
        let saved = store.chat_messages(&sid).unwrap()[0]
            .unvalidated_chat_images()
            .unwrap();
        assert_eq!(saved[0].width, Some(30));
        assert!(q.tools.is_empty());
    }
}
