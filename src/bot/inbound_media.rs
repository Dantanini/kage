//! Which files on an inbound message kage fetches, and what it says about
//! the ones it cannot.
//!
//! Photos, documents and videos (video, video note, animation, or a document
//! whose MIME type is `video/*`) are fetched and handed to the agent as paths.
//! A file above the size a bot may download is never fetched: the sender is
//! told at once, so a message is never dropped without a word.
//!
//! Nothing here is written into the message text when it arrives. That text
//! is edited, merged and parsed for commands on its way to a turn; what the
//! agent needs to know about its files is added once, when the turn is built.

use teloxide::types::Message;

/// Largest file the cloud Bot API lets a bot download (`getFile`).
pub const DOWNLOAD_LIMIT_BYTES: u64 = 20 * 1024 * 1024;

/// What Telegram answers from `getFile` for a file above the limit.
const TOO_BIG_MARK: &str = "file is too big";

/// What kind of file an inbound message carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// The largest variant of a photo.
    Photo,
    /// A file sent as a document, other than a video.
    Document,
    /// A video, video note, animation, or a document whose MIME type is
    /// `video/*`.
    Video {
        /// Length the sender's client declared; a video sent as a plain
        /// document carries none.
        duration_secs: Option<u32>,
    },
}

/// One file on an inbound message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundFile {
    /// Telegram's id for downloading the file.
    pub file_id: String,
    /// Declared size in bytes; `0` when Telegram did not say.
    pub size: u64,
    /// What the file is.
    pub kind: Kind,
}

impl InboundFile {
    /// Within the size a bot may download. An undeclared size passes: the
    /// download itself reports a refusal.
    pub fn fetchable(&self) -> bool {
        self.size <= DOWNLOAD_LIMIT_BYTES
    }

    fn is_video(&self) -> bool {
        matches!(self.kind, Kind::Video { .. })
    }

    fn noun(&self) -> &'static str {
        if self.is_video() { "影片" } else { "檔案" }
    }
}

/// Every file on one message that kage hands to an agent: the largest photo
/// variant, a document, and any of the video kinds. Voice and audio are not
/// listed here; they are transcribed into the message text.
pub fn files_on(msg: &Message) -> Vec<InboundFile> {
    let mut files = Vec::new();
    if let Some(biggest) = msg.photo().and_then(|p| p.iter().max_by_key(|p| p.file.size)) {
        files.push(file(&biggest.file, Kind::Photo));
    }
    if let Some(doc) = msg.document() {
        let video = doc
            .mime_type
            .as_ref()
            .is_some_and(|mime| mime.type_() == "video");
        let kind = if video { Kind::Video { duration_secs: None } } else { Kind::Document };
        files.push(file(&doc.file, kind));
    }
    if let Some(video) = msg.video() {
        files.push(file(&video.file, Kind::Video { duration_secs: Some(video.duration) }));
    }
    if let Some(note) = msg.video_note() {
        files.push(file(&note.file, Kind::Video { duration_secs: Some(note.duration) }));
    }
    if let Some(animation) = msg.animation() {
        files.push(file(&animation.file, Kind::Video { duration_secs: Some(animation.duration) }));
    }
    files
}

fn file(meta: &teloxide::types::FileMeta, kind: Kind) -> InboundFile {
    // The Telegram types fill in `u32::MAX` when a message carries no size.
    let size = if meta.size == u32::MAX { 0 } else { u64::from(meta.size) };
    InboundFile { file_id: meta.id.clone(), size, kind }
}

/// The `file_id`s to download for this message: everything on it that is
/// within the download limit.
pub fn fetchable_file_ids(msg: &Message) -> Vec<String> {
    files_on(msg)
        .into_iter()
        .filter(InboundFile::fetchable)
        .map(|f| f.file_id)
        .collect()
}

/// What to tell the sender, the moment the message arrives, about files that
/// are too large to download. `None` when every file is within the limit.
pub fn oversize_notice(msg: &Message) -> Option<String> {
    let lines: Vec<String> = files_on(msg)
        .iter()
        .filter(|f| !f.fetchable())
        .map(|f| {
            format!(
                "⚠ 這個{}有 {}，超過 Telegram 機器人可下載的 {} 上限，檔案沒有收到。",
                f.noun(),
                megabytes(f.size),
                megabytes(DOWNLOAD_LIMIT_BYTES),
            )
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "{}\n請裁短或壓縮到 {} 以內再傳一次，或改用其他方式把檔案放到主機。",
        lines.join("\n"),
        megabytes(DOWNLOAD_LIMIT_BYTES),
    ))
}

/// One album as a single inbound: every caption in arrival order, separated
/// by a blank line, and every `file_id` within the download limit.
pub fn album(batch: &[Message]) -> (String, Vec<String>) {
    let captions: Vec<&str> = batch
        .iter()
        .map(|m| m.text().or_else(|| m.caption()).unwrap_or(""))
        .filter(|caption| !caption.is_empty())
        .collect();
    (captions.join("\n\n"), batch.iter().flat_map(fetchable_file_ids).collect())
}

/// An album with nothing to act on because every file on it was too large
/// and nobody wrote anything: the notices sent on arrival already answered it.
pub fn only_oversized(batch: &[Message]) -> bool {
    let (text, file_ids) = album(batch);
    text.is_empty() && file_ids.is_empty() && batch.iter().any(|m| oversize_notice(m).is_some())
}

/// What to tell the sender when downloads failed for this turn. `errors` are
/// the download errors, one per file that did not arrive.
pub fn failed_download_notice(errors: &[String]) -> Option<String> {
    if errors.is_empty() {
        return None;
    }
    let too_big = errors.iter().filter(|e| e.contains(TOO_BIG_MARK)).count();
    let other = errors.len() - too_big;
    let mut lines = Vec::new();
    if too_big > 0 {
        lines.push(format!(
            "⚠ 有 {too_big} 個附件超過 Telegram 機器人可下載的 {} 上限，檔案沒有收到。請裁短或壓縮後再傳一次，或改用其他方式把檔案放到主機。",
            megabytes(DOWNLOAD_LIMIT_BYTES),
        ));
    }
    if other > 0 {
        lines.push(format!("⚠ 有 {other} 個附件下載失敗，檔案沒有收到。請再傳一次。"));
    }
    Some(lines.join("\n"))
}

/// The turn text with a line telling the agent how many attachments did not
/// arrive. Unchanged when none failed.
pub fn with_failed_downloads(text: String, failed: usize) -> String {
    if failed == 0 {
        return text;
    }
    let note = format!("[有 {failed} 個附件下載失敗，沒有收到檔案。]");
    if text.trim().is_empty() {
        note
    } else {
        format!("{text}\n\n{note}")
    }
}

/// `12.3 MB`. Rounded up at one decimal so a file just above the limit never
/// reads as being exactly at it.
pub(crate) fn megabytes(bytes: u64) -> String {
    let tenths = bytes.saturating_mul(10).div_ceil(1024 * 1024);
    if tenths % 10 == 0 {
        format!("{} MB", tenths / 10)
    } else {
        format!("{}.{} MB", tenths / 10, tenths % 10)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;

    /// A message from a registered test identity (chat 22, user 22) carrying
    /// the given media fields.
    pub(crate) fn message(id: i32, media: serde_json::Value) -> Message {
        serde_json::from_value(message_json(id, media)).unwrap()
    }

    pub(crate) fn message_json(id: i32, media: serde_json::Value) -> serde_json::Value {
        let mut value = serde_json::json!({
            "message_id": id,
            "date": 0,
            "chat": {"id": 22, "type": "private", "first_name": "sample"},
            "from": {"id": 22, "is_bot": false, "first_name": "sample"},
        });
        for (key, field) in media.as_object().unwrap() {
            value[key] = field.clone();
        }
        value
    }

    pub(crate) fn video(size: u64) -> serde_json::Value {
        serde_json::json!({"video": {
            "file_id": "vid-1", "file_unique_id": "u1", "file_size": size,
            "width": 640, "height": 360, "duration": 42, "mime_type": "video/mp4"
        }})
    }

    fn video_note(size: u64) -> serde_json::Value {
        serde_json::json!({"video_note": {
            "file_id": "note-1", "file_unique_id": "u2", "file_size": size,
            "length": 240, "duration": 7
        }})
    }

    fn animation(size: u64) -> serde_json::Value {
        // Telegram repeats an animation in `document` for older clients.
        serde_json::json!({
            "animation": {
                "file_id": "anim-1", "file_unique_id": "u3", "file_size": size,
                "width": 320, "height": 240, "duration": 3, "mime_type": "video/mp4"
            },
            "document": {
                "file_id": "anim-1", "file_unique_id": "u3", "file_size": size,
                "mime_type": "video/mp4"
            }
        })
    }

    pub(crate) fn document(size: u64, mime: &str) -> serde_json::Value {
        serde_json::json!({"document": {
            "file_id": "doc-1", "file_unique_id": "u4", "file_size": size,
            "file_name": "sample.bin", "mime_type": mime
        }})
    }

    fn photo() -> serde_json::Value {
        serde_json::json!({"photo": [
            {"file_id": "small", "file_unique_id": "p1", "file_size": 900, "width": 90, "height": 60},
            {"file_id": "large", "file_unique_id": "p2", "file_size": 90_000, "width": 1280, "height": 853}
        ]})
    }

    #[test]
    fn every_video_kind_is_collected_once() {
        for (media, id, secs) in [
            (video(3 * MB), "vid-1", Some(42)),
            (video_note(MB), "note-1", Some(7)),
            (animation(MB), "anim-1", Some(3)),
            (document(5 * MB, "video/quicktime"), "doc-1", None),
        ] {
            let msg = message(1, media);
            let files = files_on(&msg);
            assert_eq!(files.len(), 1, "{files:?}");
            assert_eq!(files[0].file_id, id);
            assert_eq!(files[0].kind, Kind::Video { duration_secs: secs });
            assert_eq!(fetchable_file_ids(&msg), vec![id.to_string()]);
        }
    }

    #[test]
    fn photos_and_plain_documents_are_collected_as_before() {
        let msg = message(1, photo());
        assert_eq!(fetchable_file_ids(&msg), vec!["large".to_string()]);
        assert_eq!(files_on(&msg)[0].kind, Kind::Photo);
        let msg = message(1, document(4096, "application/pdf"));
        assert_eq!(fetchable_file_ids(&msg), vec!["doc-1".to_string()]);
        assert_eq!(files_on(&msg)[0].kind, Kind::Document);
        assert_eq!(oversize_notice(&msg), None);
    }

    #[test]
    fn a_file_above_the_limit_is_not_fetched_and_the_sender_is_told_its_size() {
        let at_limit = message(1, video(DOWNLOAD_LIMIT_BYTES));
        assert_eq!(fetchable_file_ids(&at_limit), vec!["vid-1".to_string()]);
        assert_eq!(oversize_notice(&at_limit), None);

        let over = message(1, video(DOWNLOAD_LIMIT_BYTES + 1));
        assert!(fetchable_file_ids(&over).is_empty());
        let notice = oversize_notice(&over).expect("the sender is told");
        assert!(notice.contains("這個影片有 20.1 MB"), "{notice}");
        assert!(notice.contains("20 MB 上限"), "{notice}");
        assert!(notice.contains("再傳一次"), "{notice}");

        let big_doc = message(1, document(45 * MB + MB / 5, "application/zip"));
        assert!(fetchable_file_ids(&big_doc).is_empty());
        let notice = oversize_notice(&big_doc).expect("documents too");
        assert!(notice.contains("這個檔案有 45.2 MB"), "{notice}");
    }

    #[test]
    fn a_file_with_no_declared_size_is_fetched_and_not_called_oversized() {
        let mut media = video(MB);
        media["video"].as_object_mut().unwrap().remove("file_size");
        let msg = message(1, media);
        assert_eq!(files_on(&msg)[0].size, 0, "unknown, not the largest number there is");
        assert_eq!(fetchable_file_ids(&msg), vec!["vid-1".to_string()]);
        assert_eq!(oversize_notice(&msg), None);
    }

    #[test]
    fn an_album_merges_captions_and_fetchable_files_in_order() {
        let mut first = video(3 * MB);
        first["caption"] = "第一段".into();
        let mut third = video(30 * MB);
        third["caption"] = "第三段".into();
        let batch = [message(1, first), message(2, photo()), message(3, third)];
        let (text, ids) = album(&batch);
        assert_eq!(ids, vec!["vid-1".to_string(), "large".to_string()], "the oversized one is left out");
        assert_eq!(text, "第一段\n\n第三段");
        assert!(!only_oversized(&batch));
    }

    #[test]
    fn an_album_of_only_oversized_files_has_nothing_left_to_dispatch() {
        let batch = [message(1, video(30 * MB)), message(2, video(40 * MB))];
        assert_eq!(album(&batch), (String::new(), Vec::new()));
        assert!(only_oversized(&batch));
        let mut captioned = video(30 * MB);
        captioned["caption"] = "這兩段".into();
        assert!(!only_oversized(&[message(1, captioned)]), "a caption still gets a turn");
        let nothing_fetched_or_refused = [message(1, serde_json::json!({"text": ""}))];
        assert!(!only_oversized(&nothing_fetched_or_refused), "only when a notice was sent");
    }

    #[test]
    fn failed_downloads_are_reported_by_cause() {
        assert_eq!(failed_download_notice(&[]), None);
        let refused = "getFile refused: Bad Request: file is too big".to_string();
        let notice = failed_download_notice(std::slice::from_ref(&refused)).unwrap();
        assert!(notice.contains("有 1 個附件超過 Telegram 機器人可下載的 20 MB 上限"), "{notice}");
        let mixed = failed_download_notice(&[refused, "download network: reset".into()]).unwrap();
        assert_eq!(mixed.lines().count(), 2, "{mixed}");
        assert!(mixed.contains("有 1 個附件下載失敗"), "{mixed}");
    }

    #[test]
    fn the_turn_text_says_how_many_attachments_did_not_arrive() {
        assert_eq!(with_failed_downloads("原文".into(), 0), "原文");
        assert_eq!(
            with_failed_downloads("原文".into(), 2),
            "原文\n\n[有 2 個附件下載失敗，沒有收到檔案。]"
        );
        assert!(with_failed_downloads(String::new(), 1).starts_with("[有 1 個附件"));
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(megabytes(20 * MB), "20 MB");
        assert_eq!(megabytes(20 * MB + 1), "20.1 MB");
        assert_eq!(megabytes(MB / 2), "0.5 MB");
    }
}
