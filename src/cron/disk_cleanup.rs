//! Bounded system-level cache cleanup; the deployed binary embeds its helper.
//! Never asks an LLM which files to remove and never runs the kage executable.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

const HELPER: &str = include_str!("../../scripts/cleanup_build_cache.py");

#[derive(Debug, Default, Serialize, Deserialize)]
/// Per-run audit receipt from the embedded conservative cleanup helper.
pub struct CleanupReport {
    /// Allocated bytes removed (excludes files with surviving hardlinks).
    pub removed_bytes: u64,
    /// One aggregate row per cache directory (counts, reasons, bytes, entries
    /// it set out to remove but could not, with their causes), plus one row
    /// per target or cache directory that could not be inspected.
    pub entries: Vec<serde_json::Value>,
}

/// At most this many could-not-remove entries are spelled out in the report.
const MAX_PROBLEM_LINES: usize = 5;
/// Characters kept of a problem's path and of its reason, so five problem
/// lines stay a small part of one Telegram message however long the paths.
const MAX_PATH_CHARS: usize = 100;
const MAX_REASON_CHARS: usize = 200;

/// At most `max` characters of `s`, keeping its end (a path's end names the
/// file); a shortened value starts with "…".
fn keep_end(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n - (max - 1)).collect();
    format!("…{tail}")
}

/// At most `max` characters of `s`, keeping its start (a reason starts with
/// its cause); a shortened value ends with "…".
fn keep_start(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max - 1).collect();
    format!("{head}…")
}

impl CleanupReport {
    /// Entries the cleanup set out to remove that are still there: deletion
    /// failed, or the entry changed or was opened after the final check.
    pub fn failed(&self) -> u64 {
        self.entries
            .iter()
            .filter_map(|e| e["failed"].as_u64())
            .sum()
    }

    /// Compact outcome placed alongside the nightly memory summary; entries
    /// that should have gone but did not are listed with their cause.
    pub fn summary(&self) -> String {
        let removed: u64 = self
            .entries
            .iter()
            .filter_map(|e| e["removed"].as_u64())
            .sum();
        let preserved: u64 = self
            .entries
            .iter()
            .filter_map(|e| e["preserved"].as_u64())
            .sum::<u64>()
            + self
                .entries
                .iter()
                .filter(|e| e["status"] == "preserved")
                .count() as u64;
        let mut out = format!(
            "🧹 磁碟清理：移除 {removed} 項快取，約 {:.2} GiB；保留 {preserved} 項（仍使用／未滿七天／無法確認，詳 audit）",
            self.removed_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
        );
        let failed = self.failed();
        if failed > 0 {
            out.push_str(&format!("\n⚠️ 磁碟清理有 {failed} 項該刪沒刪："));
            let lines: Vec<String> = self
                .entries
                .iter()
                .filter_map(|e| e["problems"].as_array())
                .flatten()
                .filter_map(|p| {
                    Some(format!(
                        "\n・{}：{}",
                        keep_end(p["path"].as_str()?, MAX_PATH_CHARS),
                        keep_start(p["reason"].as_str()?, MAX_REASON_CHARS)
                    ))
                })
                .take(MAX_PROBLEM_LINES)
                .collect();
            let shown = lines.len() as u64;
            out.extend(lines);
            if failed > shown {
                out.push_str(&format!("\n（另有 {} 項沒列出）", failed - shown));
            }
        }
        out
    }
}

const GIB: u64 = 1024 * 1024 * 1024;

/// Free-space warning threshold in bytes. `Some(0)` override disables the
/// warning; no override uses the smaller of 30 GiB and a tenth of the
/// filesystem, so a small disk does not warn every night.
pub fn warn_threshold_bytes(total_bytes: u64, override_gib: Option<u64>) -> Option<u64> {
    match override_gib {
        Some(0) => None,
        Some(n) => Some(n.saturating_mul(GIB)),
        None => Some((30 * GIB).min(total_bytes / 10)),
    }
}

/// Warning line when free space is below the threshold, otherwise `None`.
pub fn low_space_line(
    free_bytes: u64,
    total_bytes: u64,
    override_gib: Option<u64>,
) -> Option<String> {
    let threshold = warn_threshold_bytes(total_bytes, override_gib)?;
    if free_bytes >= threshold {
        return None;
    }
    Some(format!(
        "⚠️ 磁碟剩 {:.1} GiB，低於警告門檻 {:.1} GiB，請清理空間",
        free_bytes as f64 / GIB as f64,
        threshold as f64 / GIB as f64,
    ))
}

/// `(free, total)` bytes of the filesystem holding `path`; free is what an
/// unprivileged user may still allocate.
pub fn free_space(path: &Path) -> Result<(u64, u64), String> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: statvfs is plain old data, so all-zero is a valid value.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is a valid NUL-terminated string and `st` is a properly
    // sized, writable statvfs buffer which lives for the whole call.
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    let frsize = st.f_frsize as u64;
    Ok((
        (st.f_bavail as u64).saturating_mul(frsize),
        (st.f_blocks as u64).saturating_mul(frsize),
    ))
}

fn primary_target(exe: &Path) -> Option<&Path> {
    let profile = exe.parent()?;
    // Installed copies outside Cargo's release layout have no inferred cache.
    // Do not guess from HOME, cwd or an arbitrary environment variable.
    (profile.file_name()? == "release")
        .then(|| profile.parent())
        .flatten()
}

/// Linux helper preserves by default on unknown ownership, readers, locks or
/// filesystem semantics. Failures are reported alongside memory maintenance.
pub async fn run() -> Result<CleanupReport, String> {
    if !cfg!(target_os = "linux") {
        return Err("此平台未啟用安全快取清理".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = tokio::process::Command::new("/usr/bin/python3");
    command.args(["-I", "-c", HELPER, "--apply"]);
    if let Some(target) = primary_target(&exe) {
        command.arg("--primary-target").arg(target);
    }
    command.kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(120), command.output())
        .await
        .map_err(|_| "清理逾時，未處理部分保留".to_string())?
        .map_err(|e| format!("無法執行清理：{e}"))?;
    if !output.status.success() {
        return Err(format!("清理程序失敗：{}", output.status));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("清理回報無法解析：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nightly_maintenance_calls_the_cleaner_and_reports_its_result() {
        let body = include_str!("maintenance.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let call = ["disk_cleanup", "::run().await"].concat();
        assert!(
            body.contains(&call),
            "nightly maintenance must execute cache cleanup"
        );
        let audit = ["disk_", "cleanup"].concat();
        assert!(
            body.contains(&format!("\"{audit}\"")),
            "cleanup outcomes must be audited"
        );
        assert!(
            body.contains("cleanup.summary()"),
            "cleanup must appear in the owner's report"
        );
    }

    #[test]
    fn only_release_layout_infers_a_primary_cache() {
        assert_eq!(
            primary_target(Path::new("/repo/target/release/kage")),
            Some(Path::new("/repo/target"))
        );
        assert_eq!(primary_target(Path::new("/usr/local/bin/kage")), None);
    }

    #[test]
    fn existing_maintenance_config_enables_cleanup_and_can_opt_out() {
        let legacy: super::super::MaintenanceSpec = serde_yaml::from_str("{}").unwrap();
        assert!(legacy.disk_cleanup);
        let disabled: super::super::MaintenanceSpec =
            serde_yaml::from_str("disk_cleanup: false").unwrap();
        assert!(!disabled.disk_cleanup);
    }

    #[test]
    fn summary_counts_actual_removals_and_preservations() {
        let r = CleanupReport {
            removed_bytes: 2 * 1024 * 1024 * 1024,
            entries: vec![
                serde_json::json!({"status":"scanned","removed":3,"preserved":2}),
                serde_json::json!({"status":"scanned","removed":1,"preserved":1}),
                serde_json::json!({"status":"preserved","reason":"x"}),
            ],
        };
        // Only rows that could not be inspected count as one preserved item;
        // scanned rows contribute their own counts.
        assert!(r.summary().contains("移除 4 項"), "{}", r.summary());
        assert!(r.summary().contains("2.00 GiB"));
        assert!(r.summary().contains("保留 4 項"), "{}", r.summary());
    }

    fn problem(i: usize) -> serde_json::Value {
        serde_json::json!({
            "path": format!("/repo/target/debug/deps/libx-{i}.rlib"),
            "reason": format!("沒刪，沒有權限（Permission denied）#{i}"),
        })
    }

    #[test]
    fn summary_lists_what_it_could_not_remove_with_the_cause() {
        let r = CleanupReport {
            removed_bytes: 0,
            entries: vec![
                serde_json::json!({"status":"scanned","removed":1,"preserved":0,
                    "failed":4,"problems":(0..4).map(problem).collect::<Vec<_>>()}),
                serde_json::json!({"status":"preserved","reason":"x"}),
                serde_json::json!({"status":"scanned","removed":0,"preserved":2,
                    "failed":3,"problems":(4..7).map(problem).collect::<Vec<_>>()}),
            ],
        };
        assert_eq!(r.failed(), 7);
        let s = r.summary();
        assert!(s.contains("⚠️ 磁碟清理有 7 項該刪沒刪"), "{s}");
        assert!(
            s.contains("\n・/repo/target/debug/deps/libx-0.rlib：沒刪，沒有權限（Permission denied）#0"),
            "{s}"
        );
        assert_eq!(s.matches("\n・").count(), 5, "at most five are spelled out:\n{s}");
        assert!(s.contains("另有 2 項沒列出"), "{s}");
    }

    #[test]
    fn a_problem_line_is_bounded_however_long_its_path() {
        let path = format!("/repo/{}/libx.rlib", "d".repeat(2000));
        let reason = format!(
            "刪除失敗：沒有權限（Permission denied）；沒刪掉的留在 {}",
            "r".repeat(2000)
        );
        let r = CleanupReport {
            removed_bytes: 0,
            entries: vec![serde_json::json!({"status":"scanned","failed":5,
                "problems": (0..5).map(|_| serde_json::json!({"path": path, "reason": reason}))
                    .collect::<Vec<_>>()})],
        };
        let s = r.summary();
        let lines: Vec<&str> = s.lines().filter(|l| l.starts_with('・')).collect();
        assert_eq!(lines.len(), 5, "{s}");
        for line in lines {
            // "・" + path + "：" + reason
            assert!(
                line.chars().count() <= 1 + MAX_PATH_CHARS + 1 + MAX_REASON_CHARS,
                "{} chars: {line}",
                line.chars().count()
            );
            assert!(line.contains("d/libx.rlib："), "the path keeps its end: {line}");
            assert!(line.contains("…"), "a shortened value is marked: {line}");
            assert!(
                line.contains("：刪除失敗：沒有權限（Permission denied）"),
                "the reason keeps its cause: {line}"
            );
        }
        // Short values are kept whole, unmarked.
        assert_eq!(keep_end("/a/b", 100), "/a/b");
        assert_eq!(keep_start("沒有權限", 200), "沒有權限");
        assert_eq!(keep_end("abcdef", 4), "…def");
        assert_eq!(keep_start("abcdef", 4), "abc…");
    }

    #[test]
    fn summary_without_failures_has_no_problem_lines() {
        let quiet = CleanupReport {
            removed_bytes: 0,
            entries: vec![serde_json::json!({"status":"scanned","removed":1,"failed":0,"problems":[]})],
        };
        assert_eq!(quiet.failed(), 0);
        assert!(!quiet.summary().contains("該刪沒刪"), "{}", quiet.summary());
        // A helper from before this field existed reports nothing failed.
        let legacy = CleanupReport {
            removed_bytes: 0,
            entries: vec![serde_json::json!({"status":"scanned","removed":1})],
        };
        assert_eq!(legacy.failed(), 0);
        let all_listed = CleanupReport {
            removed_bytes: 0,
            entries: vec![serde_json::json!({"status":"scanned","failed":2,
                "problems":[problem(0), problem(1)]})],
        };
        let s = all_listed.summary();
        assert!(s.contains("有 2 項該刪沒刪") && !s.contains("另有"), "{s}");
    }

    #[test]
    fn warn_threshold_scales_with_small_disks_and_honours_override() {
        let gib = 1024u64 * 1024 * 1024;
        assert_eq!(warn_threshold_bytes(29 * gib, None), Some(29 * gib / 10));
        assert_eq!(warn_threshold_bytes(439 * gib, None), Some(30 * gib));
        assert_eq!(warn_threshold_bytes(439 * gib, Some(0)), None);
        assert_eq!(warn_threshold_bytes(439 * gib, Some(50)), Some(50 * gib));
    }

    #[test]
    fn low_space_line_only_below_threshold() {
        let gib = 1024u64 * 1024 * 1024;
        let line = low_space_line(10 * gib, 439 * gib, None).expect("below 30 GiB warns");
        assert!(line.contains("10.0 GiB") && line.contains("30.0 GiB"));
        assert!(low_space_line(30 * gib, 439 * gib, None).is_none());
        assert!(low_space_line(31 * gib, 439 * gib, None).is_none());
        assert!(low_space_line(1, 439 * gib, Some(0)).is_none());
    }

    #[test]
    fn free_space_reads_the_root_filesystem() {
        let (free, total) = free_space(Path::new("/")).expect("statvfs /");
        // A real root filesystem is far larger than a GiB and never completely
        // full while tests run; a stubbed reading of zero or one byte fails.
        assert!(total > GIB, "total {total}");
        assert!(free > 0 && free <= total, "free {free} of {total}");
        assert!(free_space(Path::new("/nonexistent-kage-path")).is_err());
    }
}
