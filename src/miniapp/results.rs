//! What pages sent back, one JSON line each, in
//! `<data dir>/miniapp/results.jsonl`.
//!
//! A result is written when it arrives ([`State::Received`]) and again once
//! it was handed to the agent or could not be ([`State::Delivered`],
//! [`State::Failed`]) — so something a member sent is on disk before
//! anything else is tried, and a restart in between leaves a trace. What
//! arrived counts as sent unless a failure was recorded for it.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum State {
    Received,
    Delivered,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Row {
    /// Ties the rows of one result together.
    pub(crate) rid: String,
    pub(crate) at: DateTime<Utc>,
    pub(crate) state: State,
    pub(crate) user_id: i64,
    pub(crate) role: String,
    /// Which page sent it.
    pub(crate) page: String,
    /// Checklist item ids, when the result is ticks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) items: Vec<String>,
    /// The text handed to the agent.
    pub(crate) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

pub(crate) fn path(data_dir: &Path) -> PathBuf {
    data_dir.join("miniapp").join("results.jsonl")
}

/// Append one row. The line goes out in a single write on an append-only
/// handle, so rows from concurrent requests do not interleave.
pub(crate) fn append(data_dir: &Path, row: &Row) -> std::io::Result<()> {
    let file = path(data_dir);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut line = serde_json::to_string(row).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut out = std::fs::OpenOptions::new().create(true).append(true).open(file)?;
    out.write_all(line.as_bytes())?;
    out.sync_data()
}

/// Every row on file. A missing file is no history; lines that do not
/// parse are skipped.
fn rows(data_dir: &Path) -> std::io::Result<Vec<Row>> {
    let raw = match std::fs::read_to_string(path(data_dir)) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    Ok(raw.lines().filter_map(|line| serde_json::from_str::<Row>(line).ok()).collect())
}

/// Checklist item ids `role` sent at or after `since`. A result counts from
/// the moment it is written down, unless it was then recorded as failed
/// (on file, or in `also_failed`, by result id) — so a send whose outcome
/// never reached the file is not offered again.
pub(crate) fn sent_items(
    data_dir: &Path,
    role: &str,
    since: DateTime<Utc>,
    also_failed: &HashSet<String>,
) -> std::io::Result<HashSet<String>> {
    let rows = rows(data_dir)?;
    let failed: HashSet<&str> = rows.iter().filter(|row| row.state == State::Failed).map(|row| row.rid.as_str()).collect();
    Ok(rows
        .iter()
        .filter(|row| row.state == State::Received && row.role == role && row.at >= since)
        .filter(|row| !failed.contains(row.rid.as_str()) && !also_failed.contains(&row.rid))
        .flat_map(|row| row.items.iter().cloned())
        .collect())
}

/// How many results from `user_id` arrived after `since`, delivered or not.
/// Read from the file, so the count is the same after a restart.
pub(crate) fn arrivals(data_dir: &Path, user_id: i64, since: DateTime<Utc>) -> std::io::Result<usize> {
    Ok(rows(data_dir)?
        .iter()
        .filter(|row| row.state == State::Received && row.user_id == user_id && row.at > since)
        .count())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(rid: &str, state: State, role: &str, items: &[&str], at: &str) -> Row {
        Row {
            rid: rid.into(),
            at: at.parse().unwrap(),
            state,
            user_id: 50,
            role: role.into(),
            page: "checklist".into(),
            items: items.iter().map(|s| s.to_string()).collect(),
            text: "ticked".into(),
            error: None,
        }
    }

    #[test]
    fn rows_append_one_line_each_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let first = row("a", State::Received, "owner", &["i1"], "2026-01-02T03:04:05Z");
        let second = Row { error: Some("no route".into()), ..row("a", State::Failed, "owner", &["i1"], "2026-01-02T03:04:06Z") };
        append(dir.path(), &first).unwrap();
        append(dir.path(), &second).unwrap();
        let raw = std::fs::read_to_string(path(dir.path())).unwrap();
        let back: Vec<Row> = raw.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(back, vec![first, second]);
        assert!(raw.ends_with('\n'));
        assert!(raw.lines().next().unwrap().contains(r#""state":"received""#));
    }

    #[test]
    fn what_arrived_counts_as_sent_unless_it_failed() {
        let dir = tempfile::tempdir().unwrap();
        let nobody = HashSet::new();
        assert!(sent_items(dir.path(), "owner", Utc::now(), &nobody).unwrap().is_empty(), "no file yet");
        for r in [
            row("a", State::Received, "owner", &["no-outcome"], "2026-01-02T00:00:00Z"),
            row("b", State::Received, "owner", &["failed"], "2026-01-02T00:00:00Z"),
            row("b", State::Failed, "owner", &["failed"], "2026-01-02T00:00:01Z"),
            row("c", State::Received, "owner", &["old"], "2026-01-01T00:00:00Z"),
            row("d", State::Received, "member", &["someone-else"], "2026-01-02T00:00:00Z"),
            row("e", State::Received, "owner", &["x", "y"], "2026-01-02T00:00:00Z"),
            row("e", State::Delivered, "owner", &["x", "y"], "2026-01-02T00:00:01Z"),
            row("f", State::Received, "owner", &["failed-unwritten"], "2026-01-02T00:00:00Z"),
        ] {
            append(dir.path(), &r).unwrap();
        }
        std::fs::OpenOptions::new().append(true).open(path(dir.path())).unwrap().write_all(b"not json\n").unwrap();
        let since = "2026-01-01T12:00:00Z".parse().unwrap();
        let got = sent_items(dir.path(), "owner", since, &HashSet::from(["f".to_string()])).unwrap();
        assert_eq!(got, HashSet::from(["no-outcome".to_string(), "x".to_string(), "y".to_string()]));
        let got = sent_items(dir.path(), "owner", since, &nobody).unwrap();
        assert!(got.contains("failed-unwritten") && !got.contains("failed"));
    }

    #[test]
    fn arrivals_count_one_per_result_of_that_member_after_the_cutoff() {
        let dir = tempfile::tempdir().unwrap();
        let since: DateTime<Utc> = "2026-01-02T00:00:00Z".parse().unwrap();
        assert_eq!(arrivals(dir.path(), 50, since).unwrap(), 0, "no file yet");
        for r in [
            row("a", State::Received, "owner", &[], "2026-01-02T00:00:00Z"),
            row("b", State::Received, "owner", &[], "2026-01-02T00:00:01Z"),
            row("b", State::Delivered, "owner", &[], "2026-01-02T00:00:02Z"),
            row("c", State::Received, "owner", &[], "2026-01-02T00:00:03Z"),
            row("c", State::Failed, "owner", &[], "2026-01-02T00:00:04Z"),
            Row { user_id: 60, ..row("d", State::Received, "member", &[], "2026-01-02T00:00:05Z") },
        ] {
            append(dir.path(), &r).unwrap();
        }
        assert_eq!(arrivals(dir.path(), 50, since).unwrap(), 2, "b and c; a is on the cutoff, d is someone else");
        assert_eq!(arrivals(dir.path(), 60, since).unwrap(), 1);
    }
}
