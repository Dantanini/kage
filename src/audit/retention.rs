//! Audit log wipe — explicit, gated, manual.
//!
//! **5/12 directive**: the audit dir has NO automatic retention. Logs accumulate
//! forever (forever = until the user runs out of disk). The framework provides
//! exactly one delete path: [`wipe_raw`], which requires a confirmation token
//! the caller must construct from the wipe target itself. The intended caller
//! is `/admin → 清理 audit` (R14), which gathers a double confirmation in TG
//! before assembling the token.
//!
//! No gzip. No quarter rotation. No "keep last N days". If the operator wants
//! that, they write a separate cron — the framework will not silently delete.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Confirmation token. Construct via [`WipeConfirm::for_path`] passing the
/// exact directory the caller intends to wipe. Mismatch = `Err` from `wipe_raw`.
#[derive(Debug, Clone)]
pub struct WipeConfirm {
    target: PathBuf,
}

impl WipeConfirm {
    /// Build a confirmation tied to `target`. The caller is asserting that
    /// they have already gathered explicit consent from the user.
    pub fn for_path(target: impl Into<PathBuf>) -> Self {
        Self {
            target: target.into(),
        }
    }
}

/// Errors from a wipe attempt.
#[derive(Debug, thiserror::Error)]
pub enum WipeError {
    /// Confirmation token's target does not match the requested wipe path.
    #[error("wipe confirmation mismatch: expected {expected}, got {got}")]
    ConfirmationMismatch {
        /// Path the caller asked to wipe.
        expected: PathBuf,
        /// Path baked into the confirmation token.
        got: PathBuf,
    },
    /// Underlying IO error.
    #[error("IO error during wipe: {0}")]
    Io(#[from] io::Error),
}

/// Wipe every JSONL file under `<audit_dir>/raw/`. The directory itself is kept
/// (so the next write does not need to recreate it). Confirmation token's
/// target MUST equal `audit_dir`.
///
/// Returns the number of files deleted.
pub fn wipe_raw(audit_dir: &Path, confirm: &WipeConfirm) -> Result<usize, WipeError> {
    if confirm.target != audit_dir {
        return Err(WipeError::ConfirmationMismatch {
            expected: audit_dir.to_path_buf(),
            got: confirm.target.clone(),
        });
    }
    let raw_dir = audit_dir.join("raw");
    if !raw_dir.exists() {
        return Ok(0);
    }
    let mut deleted = 0;
    for entry in fs::read_dir(&raw_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            fs::remove_file(&path)?;
            deleted += 1;
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn wipe_removes_all_jsonl_files() {
        let dir = TempDir::new().unwrap();
        let raw = dir.path().join("raw");
        fs::create_dir_all(&raw).unwrap();
        for d in ["2026-05-10", "2026-05-11", "2026-05-12"] {
            fs::write(raw.join(format!("{d}.jsonl")), "{}\n").unwrap();
        }
        let confirm = WipeConfirm::for_path(dir.path());
        let n = wipe_raw(dir.path(), &confirm).unwrap();
        assert_eq!(n, 3);
        assert!(raw.exists()); // dir preserved
        assert_eq!(fs::read_dir(&raw).unwrap().count(), 0);
    }

    #[test]
    fn wrong_confirmation_target_errors() {
        let dir = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("raw")).unwrap();
        let confirm = WipeConfirm::for_path(other.path());
        let err = wipe_raw(dir.path(), &confirm).unwrap_err();
        assert!(matches!(err, WipeError::ConfirmationMismatch { .. }));
    }

    #[test]
    fn missing_raw_dir_yields_zero() {
        let dir = TempDir::new().unwrap();
        let confirm = WipeConfirm::for_path(dir.path());
        assert_eq!(wipe_raw(dir.path(), &confirm).unwrap(), 0);
    }

    #[test]
    fn non_jsonl_files_are_kept() {
        let dir = TempDir::new().unwrap();
        let raw = dir.path().join("raw");
        fs::create_dir_all(&raw).unwrap();
        fs::write(raw.join("2026-05-12.jsonl"), "{}\n").unwrap();
        fs::write(raw.join("README.md"), "not an audit file").unwrap();
        let confirm = WipeConfirm::for_path(dir.path());
        let n = wipe_raw(dir.path(), &confirm).unwrap();
        assert_eq!(n, 1);
        assert!(raw.join("README.md").exists());
    }
}
