//! Append + read `notes.md` files inside topic folders.
//!
//! Format is intentionally simple: one append per turn, prefixed with a
//! UTC timestamp + role, blank line separator. Human-readable, easy to parse
//! later by promote.rs (which feeds it to claude for summarisation).

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use chrono::Utc;

use super::NOTES_FILE;

/// Errors from notes IO.
#[derive(Debug, thiserror::Error)]
pub enum NotesError {
    /// Topic folder missing — caller should ensure registry created it first.
    #[error("topic folder not found: {0}")]
    TopicMissing(std::path::PathBuf),
    /// Underlying IO error.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

pub fn append_note(
    topic_dir: &Path,
    role: &str,
    text: &str,
) -> Result<(), NotesError> {
    if !topic_dir.exists() {
        return Err(NotesError::TopicMissing(topic_dir.to_path_buf()));
    }
    let path = topic_dir.join(NOTES_FILE);
    let now = Utc::now().to_rfc3339();
    let mut f = OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "## {now} · {role}")?;
    writeln!(f, "{text}")?;
    writeln!(f)?;
    f.sync_data()?;
    Ok(())
}

/// Read the entire notes.md for a topic. Missing file = empty string.
pub fn read_notes(topic_dir: &Path) -> Result<String, NotesError> {
    let path = topic_dir.join(NOTES_FILE);
    if !path.exists() {
        return Ok(String::new());
    }
    Ok(fs::read_to_string(&path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn append_creates_and_grows_file() {
        let dir = TempDir::new().unwrap();
        append_note(dir.path(), "owner", "first message").unwrap();
        append_note(dir.path(), "owner", "second message").unwrap();
        let body = read_notes(dir.path()).unwrap();
        assert!(body.contains("first message"));
        assert!(body.contains("second message"));
        assert_eq!(body.matches("· owner").count(), 2);
    }

    #[test]
    fn append_includes_timestamp_and_role() {
        let dir = TempDir::new().unwrap();
        append_note(dir.path(), "partner", "hi").unwrap();
        let body = read_notes(dir.path()).unwrap();
        assert!(body.contains("· partner"));

        let header = body
            .lines()
            .find(|l| l.starts_with("## "))
            .expect("每則 note 應該有 `## <時間戳> · <角色>` 標頭");
        let (ts, role) = header
            .trim_start_matches("## ")
            .split_once(" · ")
            .expect("標頭應該是 `<時間戳> · <角色>`");
        assert_eq!(role, "partner");
        let parsed = chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap_or_else(|e| panic!("時間戳 {ts:?} 不是合法的 RFC 3339：{e}"));
        // 剛寫入的東西，時間應該就在此刻附近——這樣連「寫了一個固定的假時間」
        // 也擋得住。
        let age = chrono::Utc::now().signed_duration_since(parsed.with_timezone(&chrono::Utc));
        assert!(
            age.num_seconds().abs() < 300,
            "時間戳 {ts} 與現在差了 {} 秒，不像是這次寫入產生的",
            age.num_seconds()
        );
    }

    #[test]
    fn read_missing_file_returns_empty() {
        let dir = TempDir::new().unwrap();
        assert_eq!(read_notes(dir.path()).unwrap(), "");
    }

    #[test]
    fn append_to_missing_dir_errors() {
        let dir = TempDir::new().unwrap();
        let bogus = dir.path().join("nope");
        let err = append_note(&bogus, "owner", "hi").unwrap_err();
        assert!(matches!(err, NotesError::TopicMissing(_)));
    }

    #[test]
    fn unicode_text_preserved() {
        let dir = TempDir::new().unwrap();
        append_note(dir.path(), "owner", "今天討論專案代號 — 偏好兩個字的").unwrap();
        let body = read_notes(dir.path()).unwrap();
        assert!(body.contains("專案代號"));
        assert!(body.contains("兩個字的"));
    }
}
