
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset, NaiveDate};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// An active one-time pause: skip the next firing of `job_id` on `date`
/// (interpreted as an Asia/Taipei calendar date).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseEntry {
    /// Target [`super::CronJob::id`].
    pub job_id: u32,
    /// Taipei-local calendar date the skip applies to.
    pub date: NaiveDate,
    /// Free-text reason (e.g. 颱風假, 手動跳過). Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who created the pause (role name / display name). Optional.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
}

/// A pause that has been spent — carried over verbatim from [`PauseEntry`]
/// plus the wall-clock instant the skip actually happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumedPause {
    /// Target [`super::CronJob::id`].
    pub job_id: u32,
    /// Taipei-local calendar date the skip applied to.
    pub date: NaiveDate,
    /// Reason carried from the original pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Creator carried from the original pause.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    /// The actual instant (Asia/Taipei) the firing was skipped.
    pub skipped_at: DateTime<FixedOffset>,
}

fn default_version() -> u32 {
    1
}

/// On-disk shape of `pauses.yaml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PauseFile {
    /// Schema version. Only `1` is understood today.
    #[serde(default = "default_version")]
    pub version: u32,
    /// Active pauses awaiting their firing.
    #[serde(default)]
    pub pauses: Vec<PauseEntry>,
    /// Spent pauses, kept as an audit trail.
    #[serde(default)]
    pub consumed: Vec<ConsumedPause>,
}

impl Default for PauseFile {
    fn default() -> Self {
        Self {
            version: 1,
            pauses: Vec::new(),
            consumed: Vec::new(),
        }
    }
}

/// Errors from loading or persisting `pauses.yaml`.
#[derive(Debug, Error)]
pub enum PauseError {
    /// I/O failure reading or writing the file.
    #[error("io on {path}: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// YAML parse / serialize failure.
    #[error("parsing {path}: {source}")]
    Parse {
        /// Path that failed.
        path: PathBuf,
        /// Underlying serde_yaml error.
        #[source]
        source: serde_yaml::Error,
    },
}

/// In-memory view of `pauses.yaml` plus its resolved path.
#[derive(Debug, Clone)]
pub struct PauseStore {
    /// `<data_dir>/cron/pauses.yaml`.
    pub path: PathBuf,
    /// Parsed contents (empty when the file is absent).
    pub file: PauseFile,
}

impl PauseStore {
    /// The pauses.yaml path derived from the cron root (`<data_dir>/cron`).
    pub fn path_for(cron_root: &Path) -> PathBuf {
        cron_root.join("pauses.yaml")
    }

    /// Load `pauses.yaml` from the cron root. A missing file yields an empty
    /// store (no error, no file created).
    pub fn load(cron_root: &Path) -> Result<Self, PauseError> {
        let path = Self::path_for(cron_root);
        let file = if path.exists() {
            let raw = std::fs::read_to_string(&path).map_err(|e| PauseError::Io {
                path: path.clone(),
                source: e,
            })?;
            serde_yaml::from_str(&raw).map_err(|e| PauseError::Parse {
                path: path.clone(),
                source: e,
            })?
        } else {
            PauseFile::default()
        };
        Ok(Self { path, file })
    }

    /// Persist the current contents atomically (temp file + rename).
    pub fn save(&self) -> Result<(), PauseError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| PauseError::Io {
                path: parent.to_path_buf(),
                source: e,
            })?;
        }
        let tmp_path = self.path.with_extension("yaml.tmp");
        let body = serde_yaml::to_string(&self.file).map_err(|e| PauseError::Parse {
            path: self.path.clone(),
            source: e,
        })?;
        std::fs::write(&tmp_path, body).map_err(|e| PauseError::Io {
            path: tmp_path.clone(),
            source: e,
        })?;
        std::fs::rename(&tmp_path, &self.path).map_err(|e| PauseError::Io {
            path: self.path.clone(),
            source: e,
        })?;
        Ok(())
    }

    /// If a pause matches `(job_id, today)` — where `today` is the Asia/Taipei
    /// calendar date of `now_taipei` — remove the first such entry, move it to
    /// `consumed` stamped with `skipped_at = now_taipei`, persist, and return
    /// the consumed [`PauseEntry`]. No match returns `Ok(None)` and never
    /// writes (so a missing file stays missing).
    pub fn check_and_consume(
        &mut self,
        job_id: u32,
        now_taipei: DateTime<FixedOffset>,
    ) -> Result<Option<PauseEntry>, PauseError> {
        self.check_and_consume_on(job_id, now_taipei.date_naive(), now_taipei)
    }

    /// [`Self::check_and_consume`] for a pause on `day` (the Taipei day the
    /// job came due), stamped `skipped_at = now_taipei` (when it actually
    /// ran). A job that waited past midnight still spends the earlier day's
    /// pause.
    pub fn check_and_consume_on(
        &mut self,
        job_id: u32,
        day: NaiveDate,
        now_taipei: DateTime<FixedOffset>,
    ) -> Result<Option<PauseEntry>, PauseError> {
        let today = day;
        let Some(pos) = self
            .file
            .pauses
            .iter()
            .position(|p| p.job_id == job_id && p.date == today)
        else {
            return Ok(None);
        };
        let entry = self.file.pauses.remove(pos);
        self.file.consumed.push(ConsumedPause {
            job_id: entry.job_id,
            date: entry.date,
            reason: entry.reason.clone(),
            created_by: entry.created_by.clone(),
            skipped_at: now_taipei,
        });
        self.save()?;
        Ok(Some(entry))
    }

    /// Add a one-time pause, persisting the file. If a pause with the same
    /// `(job_id, date)` already exists, no write happens and `Ok(false)` is
    /// returned. `Ok(true)` means it was newly added.
    pub fn add_pause(&mut self, entry: PauseEntry) -> Result<bool, PauseError> {
        if self
            .file
            .pauses
            .iter()
            .any(|p| p.job_id == entry.job_id && p.date == entry.date)
        {
            return Ok(false);
        }
        self.file.pauses.push(entry);
        self.save()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn tw(s: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(s).unwrap()
    }

    fn date(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn seed(cron_root: &Path, pauses: Vec<PauseEntry>) -> PauseStore {
        std::fs::create_dir_all(cron_root).unwrap();
        let mut store = PauseStore::load(cron_root).unwrap();
        store.file.pauses = pauses;
        store.save().unwrap();
        store
    }

    #[test]
    fn missing_file_loads_empty_and_creates_nothing() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        std::fs::create_dir_all(&root).unwrap();
        let mut store = PauseStore::load(&root).unwrap();
        assert!(store.file.pauses.is_empty());
        assert!(store.file.consumed.is_empty());
        // A miss must not create the file.
        let hit = store
            .check_and_consume(1, tw("2026-07-16T09:10:00+08:00"))
            .unwrap();
        assert!(hit.is_none());
        assert!(!PauseStore::path_for(&root).exists(), "no file on a miss");
    }

    #[test]
    fn hit_moves_entry_to_consumed_with_timestamp() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        let mut store = seed(
            &root,
            vec![PauseEntry {
                job_id: 2,
                date: date("2026-07-16"),
                reason: Some("颱風假".into()),
                created_by: Some("owner".into()),
            }],
        );
        let skipped_at = tw("2026-07-16T09:10:03+08:00");
        let hit = store.check_and_consume(2, skipped_at).unwrap();
        assert_eq!(hit.as_ref().unwrap().job_id, 2);
        assert_eq!(hit.as_ref().unwrap().reason.as_deref(), Some("颱風假"));
        // Moved, not copied.
        assert!(store.file.pauses.is_empty());
        assert_eq!(store.file.consumed.len(), 1);
        let c = &store.file.consumed[0];
        assert_eq!(c.job_id, 2);
        assert_eq!(c.date, date("2026-07-16"));
        assert_eq!(c.reason.as_deref(), Some("颱風假"));
        assert_eq!(c.created_by.as_deref(), Some("owner"));
        assert_eq!(c.skipped_at, skipped_at);
        // Persisted.
        let reloaded = PauseStore::load(&root).unwrap();
        assert!(reloaded.file.pauses.is_empty());
        assert_eq!(reloaded.file.consumed.len(), 1);
        assert_eq!(reloaded.file.consumed[0].skipped_at, skipped_at);
    }

    #[test]
    fn miss_on_wrong_job_id() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        let mut store = seed(
            &root,
            vec![PauseEntry {
                job_id: 2,
                date: date("2026-07-16"),
                reason: None,
                created_by: None,
            }],
        );
        assert!(store
            .check_and_consume(9, tw("2026-07-16T09:10:00+08:00"))
            .unwrap()
            .is_none());
        // Nothing consumed.
        assert_eq!(store.file.pauses.len(), 1);
        assert!(store.file.consumed.is_empty());
    }

    #[test]
    fn cross_day_does_not_hit() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        let mut store = seed(
            &root,
            vec![PauseEntry {
                job_id: 2,
                date: date("2026-07-16"),
                reason: None,
                created_by: None,
            }],
        );
        // Same job, next Taipei day → no hit.
        assert!(store
            .check_and_consume(2, tw("2026-07-17T09:10:00+08:00"))
            .unwrap()
            .is_none());
        assert_eq!(store.file.pauses.len(), 1);
    }

    #[test]
    fn utc_instant_maps_to_taipei_calendar_day() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        let mut store = seed(
            &root,
            vec![PauseEntry {
                job_id: 4,
                date: date("2026-07-16"),
                reason: None,
                created_by: None,
            }],
        );
        let now_tw = tw("2026-07-15T23:30:00Z").with_timezone(&super::super::taipei_offset());
        assert!(store.check_and_consume(4, now_tw).unwrap().is_some());
    }

    #[test]
    fn same_job_same_day_consumes_only_one() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        let mut store = seed(
            &root,
            vec![
                PauseEntry {
                    job_id: 2,
                    date: date("2026-07-16"),
                    reason: Some("第一筆".into()),
                    created_by: None,
                },
                PauseEntry {
                    job_id: 2,
                    date: date("2026-07-16"),
                    reason: Some("第二筆".into()),
                    created_by: None,
                },
            ],
        );
        let hit = store
            .check_and_consume(2, tw("2026-07-16T09:10:00+08:00"))
            .unwrap();
        assert_eq!(hit.unwrap().reason.as_deref(), Some("第一筆"));
        // One left, one consumed.
        assert_eq!(store.file.pauses.len(), 1);
        assert_eq!(store.file.pauses[0].reason.as_deref(), Some("第二筆"));
        assert_eq!(store.file.consumed.len(), 1);
    }

    #[test]
    fn round_trip_preserves_all_fields() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        let store = seed(
            &root,
            vec![PauseEntry {
                job_id: 7,
                date: date("2026-08-01"),
                reason: Some("手動跳過".into()),
                created_by: Some("owner".into()),
            }],
        );
        let reloaded = PauseStore::load(&root).unwrap();
        assert_eq!(reloaded.file.version, 1);
        assert_eq!(reloaded.file.pauses, store.file.pauses);
    }

    #[test]
    fn add_pause_dedups_same_job_and_date() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("cron");
        std::fs::create_dir_all(&root).unwrap();
        let mut store = PauseStore::load(&root).unwrap();
        let entry = PauseEntry {
            job_id: 3,
            date: date("2026-07-20"),
            reason: Some("手動跳過".into()),
            created_by: Some("owner".into()),
        };
        assert!(store.add_pause(entry.clone()).unwrap(), "first add writes");
        // Second identical (job_id, date) → no-op.
        assert!(
            !store
                .add_pause(PauseEntry {
                    reason: Some("其他原因".into()),
                    ..entry.clone()
                })
                .unwrap(),
            "duplicate (job_id, date) rejected"
        );
        assert_eq!(store.file.pauses.len(), 1);
        // A different date for the same job is allowed.
        assert!(store
            .add_pause(PauseEntry {
                date: date("2026-07-21"),
                ..entry
            })
            .unwrap());
        assert_eq!(store.file.pauses.len(), 2);
    }
}
