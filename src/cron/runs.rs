//! Bounded execution history, keyed by the job's stable numeric id.

use std::io::{self, Write};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::bot::dispatcher::DispatchError;

const RETAIN: usize = 20;
const DISPLAY: usize = 5;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
/// What initiated an execution.
pub enum RunTrigger {
    /// The schedule became due.
    Scheduled,
    Manual,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
/// Outcome of a completed execution.
pub enum RunStatus {
    /// The job completed successfully.
    Succeeded,
    /// The job encountered an error.
    Failed,
    /// The job reached its time limit.
    TimedOut,
    /// The execution was stopped on request.
    Cancelled,
}

impl From<&DispatchError> for RunStatus {
    fn from(error: &DispatchError) -> Self {
        match error {
            DispatchError::Timeout(_) => Self::TimedOut,
            DispatchError::Cancelled(_) => Self::Cancelled,
            // An unconfirmed stop leaves the outcome unknown.
            _ => Self::Failed,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
/// One execution of a job.
pub struct RunRecord {
    /// When the job began after acquiring its lane.
    pub started_at: DateTime<Utc>,
    /// When execution ended.
    pub finished_at: DateTime<Utc>,
    /// How execution was requested.
    pub trigger: RunTrigger,
    /// How execution ended.
    pub status: RunStatus,
}

fn read(path: &Path) -> io::Result<Vec<RunRecord>> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    raw.lines()
        .map(|line| serde_json::from_str(line).map_err(io::Error::from))
        .collect()
}

/// Call while holding the scheduler's store lock to serialize writers.
pub(super) fn append(root: &Path, id: u32, record: RunRecord) -> io::Result<()> {
    let dir = root.join("runs");
    let path = dir.join(format!("{id}.jsonl"));
    let mut records = read(&path)?;
    // A worklist can resume to retry its report after the execution ended.
    // Keep one record for the execution even if the report is retried.
    if let Some(existing) = records.iter_mut().find(|existing| {
        existing.started_at == record.started_at && existing.trigger == record.trigger
    }) {
        *existing = record;
    } else {
        records.push(record);
    }

    std::fs::create_dir_all(&dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    for record in &records[records.len().saturating_sub(RETAIN)..] {
        serde_json::to_writer(&mut temp, record)?;
        temp.write_all(b"\n")?;
    }
    temp.persist(path)?;
    Ok(())
}

/// The five latest records, newest first.
pub fn recent(root: &Path, id: u32) -> io::Result<Vec<RunRecord>> {
    let records = read(&root.join("runs").join(format!("{id}.jsonl")))?;
    Ok(records.into_iter().rev().take(DISPLAY).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_run_now_history_retains_twenty_and_shows_latest_five() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(recent(root, 7).unwrap().is_empty());
        let start = "2030-01-01T08:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let records = (0..25)
            .map(|n| RunRecord {
                started_at: start + chrono::Duration::minutes(n),
                finished_at: start + chrono::Duration::minutes(n) + chrono::Duration::seconds(3),
                trigger: if n % 2 == 0 {
                    RunTrigger::Manual
                } else {
                    RunTrigger::Scheduled
                },
                status: RunStatus::Succeeded,
            })
            .collect::<Vec<_>>();
        for record in &records {
            append(root, 7, record.clone()).unwrap();
        }
        assert_eq!(read(&root.join("runs/7.jsonl")).unwrap(), records[5..]);
        assert_eq!(
            recent(root, 7).unwrap(),
            records[20..].iter().rev().cloned().collect::<Vec<_>>()
        );
        assert!(recent(root, 8).unwrap().is_empty());

        let amended = RunRecord {
            status: RunStatus::Failed,
            ..records[24].clone()
        };
        append(root, 7, amended.clone()).unwrap();
        assert_eq!(recent(root, 7).unwrap()[0], amended);
        assert_eq!(read(&root.join("runs/7.jsonl")).unwrap().len(), 20);
    }
}
