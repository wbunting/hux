//! Bounded image previews for the native chat view, persisted on the message row they belong
//! to (so session deletion cascades and no other file or table is involved).
//!
//! Only already-encoded thumbnails and metadata are stored, never source images. Ordinary
//! readers ([`SessionStore::get_messages`]: CLI JSON, ACP replay, handoffs) never see them; only
//! [`SessionStore::chat_messages`] does, and its callers must validate every field.

use super::{Result, SessionMessage, SessionStore, params};
use crate::chat::ChatImageRef;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Largest `meta` any reader accepts; larger values read as `NULL`.
pub(super) const MAX_META_BYTES: usize = 768 * 1024;
/// Most image refs kept per message.
pub const MAX_STORED_IMAGE_REFS: usize = 16;
const KEY: &str = "chat_images_v1";
/// Leaves room for a tool row's own fields within [`MAX_META_BYTES`].
const MAX_PREVIEW_BYTES: usize = MAX_META_BYTES - 32 * 1024;
/// Most preview metadata one restore loads, newest rows first (a chat snapshot reply holds at
/// most 2 MiB of items, so this covers more than a full page).
pub const MAX_TOTAL_PREVIEW_BYTES: usize = 4 * 1024 * 1024;
/// Most rows with previews one restore loads.
pub const MAX_PREVIEW_ROWS: usize = 512;

/// Row a preview belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewTarget {
    /// The opening user part of a journaled turn, identified by its exact text.
    User {
        session_id: String,
        turn_id: String,
        content: String,
    },
    /// A tool row of a journaled turn, identified by its tool call id.
    Tool {
        session_id: String,
        turn_id: String,
        tool_id: String,
    },
}

/// Ties a preview to the row it was written for, so metadata copied into another session,
/// turn or message (or a user row whose text changed) is ignored. Not authentication: the
/// reader still validates every field.
fn binding(session: &str, turn: &str, role: &str, discriminator: &str) -> String {
    let mut hash = Sha256::new();
    for field in [KEY, session, turn, role, discriminator] {
        hash.update((field.len() as u64).to_le_bytes());
        hash.update(field.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

impl PreviewTarget {
    fn binding(&self) -> String {
        match self {
            Self::User {
                session_id,
                turn_id,
                content,
            } => binding(session_id, turn_id, "user", content),
            Self::Tool {
                session_id,
                turn_id,
                tool_id,
            } => binding(session_id, turn_id, "tool", tool_id),
        }
    }
}

impl SessionStore {
    /// Attach `images` to the target row. Returns whether a row was updated; nothing is
    /// written when the row is missing, no longer matches, or the previews are too large.
    pub fn save_chat_images(
        &self,
        target: &PreviewTarget,
        images: &[ChatImageRef],
    ) -> Result<bool> {
        if images.is_empty() || images.len() > MAX_STORED_IMAGE_REFS {
            return Ok(false);
        }
        let saved = json!({ "binding": target.binding(), "images": images }).to_string();
        if saved.len() > MAX_PREVIEW_BYTES {
            return Ok(false);
        }
        let n = match target {
            PreviewTarget::User {
                session_id,
                turn_id,
                content,
            } => self.conn.execute(
                "UPDATE messages SET meta = json_object('chat_images_v1', json(?1))
                 WHERE session_id = ?2 AND turn_id = ?3 AND part_no = 0 AND role = 'user'
                   AND kind = 'text' AND content = ?4 AND meta IS NULL",
                params![saved, session_id, turn_id, content],
            )?,
            PreviewTarget::Tool {
                session_id,
                turn_id,
                tool_id,
            } => self.conn.execute(
                "UPDATE messages SET meta = json_set(meta, '$.chat_images_v1', json(?1))
                 WHERE session_id = ?2 AND turn_id = ?3 AND role = 'tool' AND kind = 'tool'
                   AND json_valid(meta) AND json_extract(meta, '$.id') = ?4",
                params![saved, session_id, turn_id, tool_id],
            )?,
        };
        Ok(n > 0)
    }

    /// Messages including persisted image previews. Only the native chat restorer should call
    /// this; the previews are untrusted until validated.
    /// Previews are kept for the newest rows within [`MAX_TOTAL_PREVIEW_BYTES`] and
    /// [`MAX_PREVIEW_ROWS`]; older rows come back as for [`SessionStore::get_messages`].
    pub fn chat_messages(&self, session_id: &str) -> Result<Vec<SessionMessage>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, length(CAST(meta AS BLOB)) FROM messages
             WHERE session_id = ?1 AND typeof(meta) = 'text' AND instr(meta, 'chat_images_v1') > 0
             ORDER BY id DESC",
        )?;
        let mut rows = stmt.query(params![session_id])?;
        let (mut from, mut budget, mut kept) = (i64::MAX, MAX_TOTAL_PREVIEW_BYTES, 0);
        while let Some(row) = rows.next()? {
            let (id, len): (i64, i64) = (row.get(0)?, row.get(1)?);
            let len = usize::try_from(len).unwrap_or(usize::MAX);
            if len > MAX_META_BYTES {
                continue; // read as NULL regardless
            }
            if kept >= MAX_PREVIEW_ROWS || len > budget {
                break;
            }
            budget -= len;
            kept += 1;
            from = id;
        }
        drop(rows);
        drop(stmt);
        self.read_messages(session_id, from)
    }
}

impl SessionMessage {
    /// Image refs saved for this exact row, structurally parsed but NOT validated.
    #[must_use]
    pub fn unvalidated_chat_images(&self) -> Option<Vec<ChatImageRef>> {
        let raw = self.meta.as_deref()?;
        if raw.len() > MAX_META_BYTES || !raw.contains(KEY) {
            return None;
        }
        let mut meta: Value = serde_json::from_str(raw).ok()?;
        let turn = self.turn_id.as_deref()?;
        let expected = match (self.role.as_str(), self.kind.as_str()) {
            ("user", "text") => binding(&self.session_id, turn, "user", &self.content),
            ("tool", "tool") => binding(&self.session_id, turn, "tool", meta.get("id")?.as_str()?),
            _ => return None,
        };
        let saved = meta.get_mut(KEY)?;
        if saved.get("binding")?.as_str()? != expected {
            return None;
        }
        let images = saved.get_mut("images")?;
        let n = images.as_array()?.len();
        if n == 0 || n > MAX_STORED_IMAGE_REFS {
            return None;
        }
        serde_json::from_value(images.take()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{TurnPart, TurnStatus};

    fn image(name: &str) -> ChatImageRef {
        ChatImageRef {
            mime_type: "image/png".into(),
            path: None,
            name: Some(name.into()),
            width: Some(4),
            height: Some(3),
            bytes: Some(10),
            thumbnail: None,
            thumbnail_omitted: None,
        }
    }

    #[test]
    fn previews_stay_on_their_row_and_out_of_ordinary_readers() {
        let store = SessionStore::open_in_memory().unwrap();
        let sid = store
            .create_session("T", "fake", None, "/tmp", None)
            .unwrap()
            .id;
        let other = store
            .create_session("U", "fake", None, "/tmp", None)
            .unwrap()
            .id;
        let turn = store.begin_turn(&sid, "user", 1).unwrap();
        let part = |part_no, role, kind, content, meta| TurnPart {
            part_no,
            role,
            kind,
            content,
            meta,
        };
        let tool_meta = r#"{"id":"t1","title":"shot","status":"completed"}"#;
        store
            .write_turn_parts(
                &sid,
                &turn,
                &[
                    part(0, "user", "text", "look", None),
                    part(1, "tool", "tool", "shot", Some(tool_meta)),
                ],
                "fake",
                None,
                None,
            )
            .unwrap();
        let user = PreviewTarget::User {
            session_id: sid.clone(),
            turn_id: turn.clone(),
            content: "look".into(),
        };
        let tool = PreviewTarget::Tool {
            session_id: sid.clone(),
            turn_id: turn.clone(),
            tool_id: "t1".into(),
        };
        // A different session, text or tool id never matches.
        for wrong in [
            PreviewTarget::User {
                session_id: other.clone(),
                turn_id: turn.clone(),
                content: "look".into(),
            },
            PreviewTarget::User {
                session_id: sid.clone(),
                turn_id: turn.clone(),
                content: "other".into(),
            },
            PreviewTarget::Tool {
                session_id: sid.clone(),
                turn_id: turn.clone(),
                tool_id: "t2".into(),
            },
        ] {
            assert!(!store.save_chat_images(&wrong, &[image("x")]).unwrap());
        }
        assert!(!store.save_chat_images(&user, &[]).unwrap());
        assert!(store.save_chat_images(&user, &[image("a")]).unwrap());
        assert!(
            !store.save_chat_images(&user, &[image("b")]).unwrap(),
            "written once"
        );
        assert!(store.save_chat_images(&tool, &[image("t")]).unwrap());

        // A later checkpoint of the same tool keeps its previews.
        let done = r#"{"id":"t1","title":"shot","status":"completed","output":"ok"}"#;
        store
            .write_turn_parts(
                &sid,
                &turn,
                &[part(1, "tool", "tool", "shot ok", Some(done))],
                "fake",
                None,
                Some((TurnStatus::Completed, None)),
            )
            .unwrap();

        let plain = store.get_messages(&sid).unwrap();
        assert!(
            plain[0].meta.is_none(),
            "user previews hidden from ordinary readers"
        );
        let tool_plain: Value = serde_json::from_str(plain[1].meta.as_deref().unwrap()).unwrap();
        assert_eq!(tool_plain["output"], "ok");
        assert!(tool_plain.get(KEY).is_none());
        assert!(plain.iter().all(|m| m.unvalidated_chat_images().is_none()));

        let rich = store.chat_messages(&sid).unwrap();
        assert_eq!(
            rich[0].unvalidated_chat_images().unwrap()[0]
                .name
                .as_deref(),
            Some("a")
        );
        assert_eq!(
            rich[1].unvalidated_chat_images().unwrap()[0]
                .name
                .as_deref(),
            Some("t")
        );

        // Metadata copied to another session's row is ignored.
        let copy = SessionMessage {
            session_id: other.clone(),
            ..rich[0].clone()
        };
        assert!(copy.unvalidated_chat_images().is_none());
        let edited = SessionMessage {
            content: "look!".into(),
            ..rich[0].clone()
        };
        assert!(edited.unvalidated_chat_images().is_none());

        // Malformed or wrongly shaped preview metadata is ignored, and never reaches ordinary readers.
        for bad in [
            r#"{"chat_images_v1": "#.to_owned(),
            format!(
                r#"{{"chat_images_v1":{{"binding":"{}","images":"x"}}}}"#,
                user.binding()
            ),
            format!(
                r#"{{"chat_images_v1":{{"binding":"{}","images":[]}}}}"#,
                user.binding()
            ),
            format!(
                r#"{{"chat_images_v1":{{"binding":"{}","images":[{{"mime_type":1}}]}}}}"#,
                user.binding()
            ),
        ] {
            store
                .conn
                .execute(
                    "UPDATE messages SET meta = ?1 WHERE role = 'user'",
                    params![bad],
                )
                .unwrap();
            assert!(
                store.chat_messages(&sid).unwrap()[0]
                    .unvalidated_chat_images()
                    .is_none(),
                "{bad}"
            );
            assert!(store.get_messages(&sid).unwrap()[0].meta.is_none(), "{bad}");
        }
        // Legacy metadata without previews is returned unchanged.
        assert_eq!(
            store.get_messages(&sid).unwrap()[1]
                .meta
                .as_deref()
                .map(|m| m.contains("\"output\":\"ok\"")),
            Some(true)
        );

        // Oversized preview meta reads as NULL everywhere.
        let huge = format!(
            r#"{{"id":"t1","chat_images_v1":{{}},"pad":"{}"}}"#,
            "x".repeat(MAX_META_BYTES)
        );
        store
            .conn
            .execute(
                "UPDATE messages SET meta = ?1 WHERE kind = 'tool'",
                params![huge],
            )
            .unwrap();
        assert!(store.chat_messages(&sid).unwrap()[1].meta.is_none());
        assert!(store.get_messages(&sid).unwrap()[1].meta.is_none());
        // Legacy metadata without previews is never altered, whatever its size or shape.
        for legacy in [
            format!(r#"{{"id":"t1","pad":"{}"}}"#, "x".repeat(MAX_META_BYTES)),
            "not json".to_owned(),
        ] {
            store
                .conn
                .execute(
                    "UPDATE messages SET meta = ?1 WHERE kind = 'tool'",
                    params![legacy],
                )
                .unwrap();
            assert_eq!(
                store.get_messages(&sid).unwrap()[1].meta.as_deref(),
                Some(legacy.as_str())
            );
        }
        assert!(store.delete_session(&sid).unwrap());
        assert!(
            store.chat_messages(&sid).unwrap().is_empty(),
            "deleted with the session"
        );
    }

    #[test]
    fn a_large_history_loads_previews_for_the_newest_rows_within_the_total_budget() {
        let store = SessionStore::open_in_memory().unwrap();
        let sid = store
            .create_session("T", "fake", None, "/tmp", None)
            .unwrap()
            .id;
        let mut big = image("big");
        big.thumbnail = Some(crate::chat::ChatThumbnail {
            mime_type: "image/png".into(),
            data_base64: "A".repeat(600_000),
            width: 1,
            height: 1,
        });
        let turns = 12;
        for i in 0..turns {
            let turn = store.begin_turn(&sid, "user", 1).unwrap();
            let text = format!("turn {i}");
            let part = TurnPart {
                part_no: 0,
                role: "user",
                kind: "text",
                content: &text,
                meta: None,
            };
            store
                .write_turn_parts(&sid, &turn, &[part], "fake", None, None)
                .unwrap();
            let target = PreviewTarget::User {
                session_id: sid.clone(),
                turn_id: turn,
                content: text,
            };
            assert!(store.save_chat_images(&target, &[big.clone()]).unwrap());
        }
        let rows = store.chat_messages(&sid).unwrap();
        assert_eq!(rows.len(), turns);
        let loaded: usize = rows
            .iter()
            .filter_map(|m| m.meta.as_deref())
            .map(str::len)
            .sum();
        assert!(loaded <= MAX_TOTAL_PREVIEW_BYTES, "{loaded}");
        let with: Vec<bool> = rows
            .iter()
            .map(|m| m.unvalidated_chat_images().is_some())
            .collect();
        let kept = with.iter().filter(|w| **w).count();
        assert_eq!(kept, MAX_TOTAL_PREVIEW_BYTES / 600_100, "{with:?}");
        assert!(
            with[turns - kept..].iter().all(|w| *w),
            "the newest rows keep theirs"
        );
        assert!(
            rows[..turns - kept].iter().all(|m| m.meta.is_none()),
            "older ones are not loaded"
        );
        assert!(
            store
                .get_messages(&sid)
                .unwrap()
                .iter()
                .all(|m| m.meta.is_none())
        );
    }
}
