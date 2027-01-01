//! Move active topics to the archive area.
//!
//! Archive = `$DATA_DIR/topics-archive/<name>/` — preserved as historical
//! record. Not loaded into router, not in active.yaml. Queryable via
//! `/admin → 📋 Topics → 📦 看 archive` button drill (R18.6).
//!
//! Promote (separate path) goes to `agents/<name>/` instead — see
//! [`crate::topics::promote`] (R18.5).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{ARCHIVE_DIR, NOTES_FILE, TOPICS_DIR};

/// Errors from archive operations.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    /// Source topic folder missing.
    #[error("active topic folder not found: {0}")]
    SourceMissing(PathBuf),
    /// Destination already exists in archive — refuse to overwrite.
    #[error("archive entry already exists: {0}")]
    AlreadyArchived(PathBuf),
    /// Underlying IO.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
}

/// Move `topics/<name>/` to `topics-archive/<name>/`. Caller is expected to
/// have already removed the topic from the [`super::active::Registry`].
/// Returns the destination path.
pub fn archive_topic(data_dir: &Path, name: &str) -> Result<PathBuf, ArchiveError> {
    let src = data_dir.join(TOPICS_DIR).join(name);
    if !src.exists() {
        return Err(ArchiveError::SourceMissing(src));
    }
    let archive_root = data_dir.join(ARCHIVE_DIR);
    fs::create_dir_all(&archive_root)?;
    let dst = archive_root.join(name);
    if dst.exists() {
        return Err(ArchiveError::AlreadyArchived(dst));
    }
    fs::rename(&src, &dst)?;
    Ok(dst)
}

/// List archived topic names (folder names under `topics-archive/`).
pub fn list_archived(data_dir: &Path) -> Result<Vec<String>, ArchiveError> {
    let root = data_dir.join(ARCHIVE_DIR);
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Read notes.md from an archived topic.
pub fn read_archived_notes(data_dir: &Path, name: &str) -> Result<String, ArchiveError> {
    let path = data_dir.join(ARCHIVE_DIR).join(name).join(NOTES_FILE);
    if !path.exists() {
        return Ok(String::new());
    }
    Ok(fs::read_to_string(&path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topics::active::Registry;
    use crate::topics::notes::append_note;
    use tempfile::TempDir;

    #[test]
    fn archive_moves_folder_and_preserves_notes() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        reg.add("alpha", 100).unwrap();
        let topic_dir = reg.topic_dir("alpha");
        append_note(&topic_dir, "owner", "history kept").unwrap();

        // Caller is responsible for removing from registry first.
        reg.remove("alpha").unwrap();

        let dst = archive_topic(dir.path(), "alpha").unwrap();
        assert!(dst.is_dir());
        assert!(!topic_dir.exists());

        let body = read_archived_notes(dir.path(), "alpha").unwrap();
        assert!(body.contains("history kept"));
    }

    #[test]
    fn archive_missing_source_errors() {
        let dir = TempDir::new().unwrap();
        let err = archive_topic(dir.path(), "ghost").unwrap_err();
        assert!(matches!(err, ArchiveError::SourceMissing(_)));
    }

    #[test]
    fn archive_duplicate_destination_errors() {
        let dir = TempDir::new().unwrap();
        // Pre-create archive entry.
        fs::create_dir_all(dir.path().join(ARCHIVE_DIR).join("dup")).unwrap();
        // Pre-create source folder.
        fs::create_dir_all(dir.path().join(TOPICS_DIR).join("dup")).unwrap();
        let err = archive_topic(dir.path(), "dup").unwrap_err();
        assert!(matches!(err, ArchiveError::AlreadyArchived(_)));
    }

    #[test]
    fn list_archived_returns_sorted_names() {
        let dir = TempDir::new().unwrap();
        let arch = dir.path().join(ARCHIVE_DIR);
        fs::create_dir_all(arch.join("zebra")).unwrap();
        fs::create_dir_all(arch.join("alpha")).unwrap();
        fs::create_dir_all(arch.join("middle")).unwrap();
        let names = list_archived(dir.path()).unwrap();
        assert_eq!(names, vec!["alpha", "middle", "zebra"]);
    }

    #[test]
    fn list_archived_missing_dir_returns_empty() {
        let dir = TempDir::new().unwrap();
        assert!(list_archived(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn read_archived_notes_missing_returns_empty() {
        let dir = TempDir::new().unwrap();
        assert_eq!(read_archived_notes(dir.path(), "nope").unwrap(), "");
    }
}
