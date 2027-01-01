//! Nightly mirror of the assistant's top-level Markdown files.
//!
//! A destination copy matching the last mirror write can be replaced. A
//! changed copy is left for review. Before a file has a baseline, the mirror
//! falls back to comparing line sets. Destination-only files are kept.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::NaiveDate;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

/// What one night's mirror did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SyncReport {
    /// Files that did not exist in the destination.
    pub added: Vec<String>,
    /// Files replaced after checking the destination copy.
    pub updated: Vec<String>,
    /// Files whose destination copies need review before replacement.
    pub needs_review: Vec<String>,
    /// How many nights in a row each of them has been waiting, tonight
    /// included. Filled in by [`count_review_nights`].
    pub review_nights: BTreeMap<String, u32>,
    /// Whether the mirror got as far as comparing the files.
    pub checked: bool,
    /// A failure to read or save the baseline or the night counts.
    pub state_error: Option<String>,
}

impl SyncReport {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.updated.is_empty()
            && self.needs_review.is_empty()
            && self.state_error.is_none()
    }

    fn add_error(&mut self, error: String) {
        self.state_error = Some(match self.state_error.take() {
            Some(earlier) => format!("{earlier}；{error}"),
            None => error,
        });
    }

    /// One line for the nightly report, or `None` when nothing happened.
    pub fn note(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut s = format!("記憶同步 +{} ~{}", self.added.len(), self.updated.len());
        if !self.needs_review.is_empty() {
            let names: Vec<String> = self
                .needs_review
                .iter()
                .map(|name| match self.review_nights.get(name) {
                    Some(nights) if *nights > 1 => format!("{name}（連續 {nights} 晚）"),
                    _ => name.clone(),
                })
                .collect();
            s.push_str(&format!("｜⚠ {} 個要人判斷：{}", names.len(), names.join("、")));
        }
        if let Some(error) = &self.state_error {
            s.push_str(&format!("｜⚠ 鏡像紀錄{error}"));
        }
        Some(s)
    }
}

type LastWritten = BTreeMap<String, String>;

fn sha256(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn state_path(data_dir: &Path, repo: &Path) -> PathBuf {
    let repo = fs::canonicalize(repo).unwrap_or_else(|_| repo.to_path_buf());
    let key = sha256(repo.as_os_str().as_encoded_bytes());
    data_dir
        .join("cron")
        .join("memory-mirror")
        .join(format!("{key}.json"))
}

fn load_state<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e),
    }
}

fn save_state<T: Serialize>(path: &Path, state: &T) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer_pretty(&mut tmp, state)?;
    tmp.persist(path)?;
    Ok(())
}

/// Replace the directory entry so a failed write or a hard link cannot
/// modify the previous file in place.
fn write_copy(
    dest: &Path,
    name: &str,
    body: &str,
    permissions: Option<fs::Permissions>,
) -> io::Result<()> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if permissions.is_none() {
            builder.permissions(fs::Permissions::from_mode(0o666));
        }
    }
    let mut tmp = builder.tempfile_in(dest)?;
    tmp.write_all(body.as_bytes())?;
    if let Some(permissions) = permissions {
        tmp.as_file().set_permissions(permissions)?;
    }
    tmp.persist(dest.join(name))?;
    Ok(())
}

/// Check the nearest existing ancestor before creating any folders.
fn path_is_within(path: &Path, root: &Path) -> bool {
    path.ancestors()
        .find_map(|ancestor| {
            let candidate = if ancestor.as_os_str().is_empty() {
                Path::new(".")
            } else {
                ancestor
            };
            fs::canonicalize(candidate).ok()
        })
        .is_some_and(|ancestor| ancestor.starts_with(root))
}

/// Mirror top-level `*.md` files from `src` into `dest`.
///
/// The caller supplies a baseline path outside both the source and the
/// destination repository.
pub fn sync(src: &Path, dest: &Path, state: &Path) -> SyncReport {
    let mut report = SyncReport::default();
    let Ok(entries) = fs::read_dir(src) else {
        return report;
    };
    let Ok(source_root) = fs::canonicalize(src) else {
        return report;
    };
    if path_is_within(dest, &source_root) {
        return report;
    }
    if path_is_within(state, &source_root) {
        report.state_error = Some("位於來源目錄".into());
        return report;
    }
    let mut last_written: LastWritten = match load_state(state) {
        Ok(state) => state,
        Err(e) => {
            report.state_error = Some(format!("讀取失敗：{e}"));
            return report;
        }
    };
    if fs::create_dir_all(dest).is_err() {
        return report;
    }
    report.checked = true;

    let mut names: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "md"))
        .collect();
    names.sort();
    let mut state_changed = false;

    for from in names {
        let Some(file_name) = from.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(source_body) = fs::read_to_string(&from) else {
            continue;
        };
        let to = dest.join(file_name);
        let source_hash = sha256(source_body.as_bytes());
        let permissions = match fs::symlink_metadata(&to) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Ok(meta) if meta.is_file() => {
                let Ok(dest_body) = fs::read_to_string(&to) else {
                    report.needs_review.push(file_name.to_string());
                    continue;
                };
                if dest_body == source_body {
                    // Also covers a review resolved by hand: the copy now
                    // matches the source, so that is the new baseline.
                    if last_written.get(file_name) != Some(&source_hash) {
                        last_written.insert(file_name.to_string(), source_hash);
                        state_changed = true;
                    }
                    continue;
                }
                let may_replace = match last_written.get(file_name) {
                    Some(previous) => *previous == sha256(dest_body.as_bytes()),
                    None => !has_unique_lines(&dest_body, &source_body),
                };
                if !may_replace {
                    report.needs_review.push(file_name.to_string());
                    continue;
                }
                Some(meta.permissions())
            }
            _ => {
                report.needs_review.push(file_name.to_string());
                continue;
            }
        };

        let existed = permissions.is_some();
        if write_copy(dest, file_name, &source_body, permissions).is_ok() {
            let written = if existed {
                &mut report.updated
            } else {
                &mut report.added
            };
            written.push(file_name.to_string());
            last_written.insert(file_name.to_string(), source_hash);
            state_changed = true;
        }
    }
    if state_changed && let Err(e) = save_state(state, &last_written) {
        report.state_error = Some(format!("寫入失敗：{e}"));
    }
    report
}

/// A file waiting for review: for how many nights, and the last one counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Waiting {
    nights: u32,
    last: NaiveDate,
}

/// Count how many nights in a row each file in `report.needs_review` has been
/// waiting, and forget the ones that no longer are.
///
/// The counts live next to the baseline, so they survive restarts and the
/// clearing of logs. A second run on the same date does not count twice; a
/// date without a run neither counts nor starts over. On a night the mirror
/// could not compare the files, the counts stay and the waiting files are
/// named as still unresolved.
pub fn count_review_nights(report: &mut SyncReport, state: &Path, tonight: NaiveDate) {
    let path = state.with_extension("review.json");
    if !report.checked {
        match load_state::<BTreeMap<String, Waiting>>(&path) {
            Ok(before) if before.is_empty() => {}
            Ok(before) => {
                let names: Vec<_> = before.keys().map(String::as_str).collect();
                report.add_error(format!("今晚沒能比對，之前待檢的還沒確認：{}", names.join("、")));
            }
            Err(e) => report.add_error(format!("待檢晚數讀不到：{e}")),
        }
        return;
    }
    let result = load_state(&path).and_then(|before: BTreeMap<String, Waiting>| {
        let waiting: BTreeMap<String, Waiting> = report
            .needs_review
            .iter()
            .map(|name| {
                let nights = match before.get(name) {
                    Some(w) if w.last == tonight => w.nights,
                    Some(w) => w.nights.saturating_add(1),
                    None => 1,
                };
                (name.clone(), Waiting { nights, last: tonight })
            })
            .collect();
        report.review_nights = waiting.iter().map(|(name, w)| (name.clone(), w.nights)).collect();
        if waiting == before { Ok(()) } else { save_state(&path, &waiting) }
    });
    if let Err(e) = result {
        report.add_error(format!("待檢晚數無法更新：{e}"));
    }
}

/// Whether `a` contains any non-blank line that `b` does not.
fn has_unique_lines(a: &str, b: &str) -> bool {
    let b_lines: std::collections::HashSet<&str> = b
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    a.lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .any(|l| !b_lines.contains(l))
}

/// Default source: the assistant's project-scoped memory directory.
pub fn default_source() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let slug = home.to_string_lossy().replace(['/', '\\', ':'], "-");
    Some(crate::kokoro::repo_files::memory_dir(&home.join(".claude/projects").join(slug)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), body).unwrap();
    }

    fn sync_once(src: &Path, dest: &Path) -> SyncReport {
        let state = tempfile::tempdir().unwrap();
        sync(src, dest, &state.path().join("written.json"))
    }

    #[test]
    fn a_source_line_can_grow_after_an_identical_copy_establishes_a_baseline() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("written.json");
        let dest = d.path().join("mirror");
        write(s.path(), "index.md", "entry\n");
        write(&dest, "index.md", "entry\n");
        assert!(sync(s.path(), &dest, &state).is_empty());

        write(s.path(), "index.md", "entry with more detail\n");
        let report = sync(s.path(), &dest, &state);
        assert_eq!(report.updated, ["index.md"]);
        assert!(report.needs_review.is_empty());
        assert_eq!(
            std::fs::read_to_string(dest.join("index.md")).unwrap(),
            "entry with more detail\n"
        );
    }

    #[test]
    fn a_review_resolved_by_matching_the_source_refreshes_the_baseline() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("written.json");
        let dest = d.path().join("mirror");
        write(s.path(), "index.md", "first\n");
        assert_eq!(sync(s.path(), &dest, &state).added, ["index.md"]);

        write(&dest, "index.md", "local edit\n");
        write(s.path(), "index.md", "second\n");
        assert_eq!(sync(s.path(), &dest, &state).needs_review, ["index.md"]);

        // Resolved by hand: the copy now matches the source.
        write(&dest, "index.md", "second\n");
        assert!(sync(s.path(), &dest, &state).is_empty());

        write(s.path(), "index.md", "third\n");
        let report = sync(s.path(), &dest, &state);
        assert_eq!(report.updated, ["index.md"]);
        assert!(report.needs_review.is_empty());
    }

    #[test]
    fn a_waiting_file_is_counted_night_by_night_until_it_is_resolved() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("written.json");
        let dest = d.path().join("mirror");
        write(s.path(), "a.md", "source\n");
        write(&dest, "a.md", "local edit\n");
        write(s.path(), "b.md", "same\n");
        let night = |day| {
            let mut report = sync(s.path(), &dest, &state);
            count_review_nights(&mut report, &state, NaiveDate::from_ymd_opt(2030, 1, day).unwrap());
            report
        };

        let first = night(1).note().unwrap();
        assert!(first.contains("a.md") && !first.contains("連續"), "{first}");
        assert!(night(2).note().unwrap().contains("a.md（連續 2 晚）"));
        assert!(night(2).note().unwrap().contains("a.md（連續 2 晚）"), "one night, run twice");
        // No run on the 3rd; a second file starts its own count.
        write(&dest, "b.md", "another local edit\n");
        let later = night(4);
        assert_eq!(later.review_nights["a.md"], 3);
        assert_eq!(later.review_nights["b.md"], 1);

        // Resolved, then stuck again later: a new count, not the old one.
        write(&dest, "a.md", "source\n");
        assert_eq!(night(5).needs_review, ["b.md"]);
        write(&dest, "a.md", "local edit\n");
        assert_eq!(night(6).review_nights["a.md"], 1);

        // The same when nothing at all is left waiting in between.
        write(&dest, "a.md", "source\n");
        write(&dest, "b.md", "same\n");
        assert!(night(7).is_empty());
        write(&dest, "a.md", "local edit\n");
        assert_eq!(night(8).review_nights["a.md"], 1);
    }

    #[test]
    fn unreadable_night_counts_are_reported_and_the_files_are_still_listed() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("written.json");
        let dest = d.path().join("mirror");
        write(s.path(), "a.md", "source\n");
        write(&dest, "a.md", "local edit\n");
        std::fs::write(d.path().join("written.review.json"), "not json").unwrap();

        let mut report = sync(s.path(), &dest, &state);
        count_review_nights(&mut report, &state, NaiveDate::from_ymd_opt(2030, 1, 1).unwrap());

        let note = report.note().unwrap();
        assert!(note.contains("a.md") && note.contains("待檢晚數"), "{note}");
        assert_eq!(
            std::fs::read_to_string(d.path().join("written.review.json")).unwrap(),
            "not json",
            "an unreadable file is not overwritten"
        );
    }

    #[test]
    fn a_night_the_mirror_could_not_run_keeps_the_counts() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("written.json");
        let dest = d.path().join("mirror");
        write(s.path(), "a.md", "source\n");
        write(&dest, "a.md", "local edit\n");
        let night = |day| {
            let mut report = sync(s.path(), &dest, &state);
            count_review_nights(&mut report, &state, NaiveDate::from_ymd_opt(2030, 1, day).unwrap());
            report
        };
        night(1);
        std::fs::write(&state, "not json").unwrap();
        assert!(night(2).state_error.is_some());
        std::fs::write(&state, "{}").unwrap();
        assert_eq!(night(3).review_nights["a.md"], 2);
    }

    #[test]
    fn a_night_without_the_source_names_the_waiting_files_and_keeps_the_counts() {
        let tmp = tempfile::tempdir().unwrap();
        let (src, away) = (tmp.path().join("source"), tmp.path().join("away"));
        let state = tmp.path().join("written.json");
        let dest = tmp.path().join("mirror");
        write(&src, "a.md", "source\n");
        write(&dest, "a.md", "local edit\n");
        let night = |day| {
            let mut report = sync(&src, &dest, &state);
            count_review_nights(&mut report, &state, NaiveDate::from_ymd_opt(2030, 1, day).unwrap());
            report
        };
        assert_eq!(night(1).review_nights["a.md"], 1);

        std::fs::rename(&src, &away).unwrap();
        let note = night(2).note().expect("still unresolved, so still in the report");
        assert!(note.contains("沒能比對") && note.contains("a.md"), "{note}");

        std::fs::rename(&away, &src).unwrap();
        assert_eq!(night(3).review_nights["a.md"], 2);
    }

    #[test]
    fn a_missing_source_with_nothing_waiting_is_not_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("written.json");
        let mut report = sync(&tmp.path().join("none"), &tmp.path().join("mirror"), &state);
        count_review_nights(&mut report, &state, NaiveDate::from_ymd_opt(2030, 1, 1).unwrap());
        assert_eq!(report.note(), None);
    }

    #[test]
    fn a_destination_edit_is_reported_even_when_it_has_no_unique_lines() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("written.json");
        let dest = d.path().join("mirror");
        write(s.path(), "index.md", "one\ntwo\n");
        assert_eq!(sync(s.path(), &dest, &state).added, ["index.md"]);

        write(&dest, "index.md", "one\n");
        write(s.path(), "index.md", "one\ntwo\nthree\n");
        let report = sync(s.path(), &dest, &state);
        assert_eq!(report.needs_review, ["index.md"]);
        assert!(report.updated.is_empty());
        assert_eq!(
            std::fs::read_to_string(dest.join("index.md")).unwrap(),
            "one\n"
        );
    }

    #[test]
    fn successful_additions_and_updates_refresh_the_persisted_baseline() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        let state = d.path().join("written.json");
        let dest = d.path().join("mirror");
        write(s.path(), "index.md", "entry\n");
        assert_eq!(sync(s.path(), &dest, &state).added, ["index.md"]);
        let initial: LastWritten = load_state(&state).unwrap();
        assert_eq!(initial.get("index.md"), Some(&sha256(b"entry\n")));

        // The legacy rule permits this first update too. The next run needs
        // the updated baseline, since the source then rewrites an old line.
        write(s.path(), "index.md", "entry\nsecond entry\n");
        assert_eq!(sync(s.path(), &dest, &state).updated, ["index.md"]);
        let updated: LastWritten = load_state(&state).unwrap();
        assert_eq!(
            updated.get("index.md"),
            Some(&sha256(b"entry\nsecond entry\n"))
        );
        write(s.path(), "index.md", "entry\nsecond entry with details\n");
        assert_eq!(sync(s.path(), &dest, &state).updated, ["index.md"]);
    }

    #[test]
    fn an_unreadable_baseline_stops_the_mirror_without_overwriting_it() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source");
        let dest = root.path().join("dest");
        let state = root.path().join("written.json");
        write(&src, "index.md", "entry\nsecond entry\n");
        write(&dest, "index.md", "entry\n");
        std::fs::write(&state, "invalid JSON").unwrap();

        let report = sync(&src, &dest, &state);
        assert!(report.state_error.is_some());
        assert!(report.updated.is_empty());
        assert_eq!(
            std::fs::read_to_string(dest.join("index.md")).unwrap(),
            "entry\n"
        );
        assert_eq!(std::fs::read_to_string(state).unwrap(), "invalid JSON");
    }

    #[test]
    fn a_baseline_that_cannot_be_read_stops_the_mirror() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source");
        let dest = root.path().join("dest");
        let state = root.path().join("written.json");
        write(&src, "index.md", "entry\nsecond entry\n");
        write(&dest, "index.md", "entry\n");
        std::fs::create_dir_all(&state).unwrap();

        let report = sync(&src, &dest, &state);
        assert!(report.state_error.is_some());
        assert!(report.updated.is_empty());
        assert_eq!(
            std::fs::read_to_string(dest.join("index.md")).unwrap(),
            "entry\n"
        );
    }

    #[test]
    fn a_state_path_inside_the_source_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source");
        let dest = root.path().join("dest");
        let state = src.join("written.json");
        write(&src, "index.md", "entry\n");

        assert!(sync(&src, &dest, &state).state_error.is_some());
        assert!(!state.exists());
        assert!(!dest.exists());
    }

    #[test]
    fn replacing_a_hard_link_cannot_change_the_source() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source");
        let dest = root.path().join("dest");
        let state = root.path().join("written.json");
        write(&src, "index.md", "entry\nsecond entry\n");
        write(&src, "linked.md", "entry\n");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::hard_link(src.join("linked.md"), dest.join("index.md")).unwrap();

        assert_eq!(sync(&src, &dest, &state).updated, ["index.md"]);
        assert_eq!(
            std::fs::read_to_string(src.join("linked.md")).unwrap(),
            "entry\n"
        );
        assert_eq!(
            std::fs::read_to_string(dest.join("index.md")).unwrap(),
            "entry\nsecond entry\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_copy_is_reported_instead_of_replaced() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("source");
        let dest = root.path().join("dest");
        let elsewhere = root.path().join("elsewhere.md");
        write(&src, "index.md", "entry\nsecond entry\n");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(&elsewhere, "entry\n").unwrap();
        std::os::unix::fs::symlink(&elsewhere, dest.join("index.md")).unwrap();

        let report = sync_once(&src, &dest);
        assert_eq!(report.needs_review, ["index.md"]);
        assert!(
            std::fs::symlink_metadata(dest.join("index.md"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn a_new_memory_is_copied_over() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        write(s.path(), "a.md", "one\n");
        let r = sync_once(s.path(), d.path());
        assert_eq!(r.added, vec!["a.md"]);
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.md")).unwrap(),
            "one\n"
        );
    }

    #[test]
    fn an_identical_file_is_not_rewritten() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        write(s.path(), "a.md", "one\n");
        write(d.path(), "a.md", "one\n");
        assert!(sync_once(s.path(), d.path()).is_empty());
    }

    /// The safe half: the destination is a strict subset, so nothing is lost.
    #[test]
    fn an_outdated_copy_is_replaced_when_it_holds_nothing_extra() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        write(s.path(), "a.md", "one\ntwo\nthree\n");
        write(d.path(), "a.md", "one\ntwo\n");
        let r = sync_once(s.path(), d.path());
        assert_eq!(r.updated, vec!["a.md"]);
        assert!(r.needs_review.is_empty());
        assert!(
            std::fs::read_to_string(d.path().join("a.md"))
                .unwrap()
                .contains("three")
        );
    }

    #[test]
    fn a_copy_holding_lines_the_source_lacks_is_left_alone_and_reported() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        write(s.path(), "a.md", "one\nnew\n");
        write(d.path(), "a.md", "one\nonly-here\n");
        let r = sync_once(s.path(), d.path());
        assert_eq!(r.needs_review, vec!["a.md"]);
        assert!(r.updated.is_empty());
        assert_eq!(
            std::fs::read_to_string(d.path().join("a.md")).unwrap(),
            "one\nonly-here\n",
            "the destination must be byte-identical afterwards"
        );
    }

    #[test]
    fn a_file_only_in_the_destination_is_never_removed() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        write(s.path(), "a.md", "one\n");
        write(d.path(), "orphan.md", "只有這裡有\n");
        sync_once(s.path(), d.path());
        assert!(d.path().join("orphan.md").exists(), "never delete");
    }

    #[test]
    fn blank_lines_alone_do_not_make_a_file_need_review() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        write(s.path(), "a.md", "one\ntwo\n");
        write(d.path(), "a.md", "one\n\n\ntwo\n");
        assert_eq!(sync_once(s.path(), d.path()).updated, vec!["a.md"]);
    }

    #[test]
    fn only_markdown_at_the_top_level_is_mirrored() {
        let s = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        write(s.path(), "a.md", "x\n");
        write(s.path(), "notes.txt", "x\n");
        write(&s.path().join("sub"), "b.md", "x\n");
        let r = sync_once(s.path(), d.path());
        assert_eq!(r.added, vec!["a.md"]);
        assert!(!d.path().join("notes.txt").exists());
        assert!(!d.path().join("b.md").exists());
    }

    #[test]
    fn a_missing_source_is_not_a_panic() {
        let d = tempfile::tempdir().unwrap();
        assert!(sync_once(Path::new("/nonexistent"), d.path()).is_empty());
    }

    /// The note has to name the files needing a person, or it reads as "done".
    #[test]
    fn the_note_names_what_needs_a_human() {
        let mut r = SyncReport::default();
        assert_eq!(r.note(), None, "a quiet night says nothing");
        r.added.push("a.md".into());
        r.needs_review.push("review.md".into());
        let n = r.note().unwrap();
        assert!(n.contains("review.md"), "got: {n}");
        assert!(n.contains("要人判斷"), "got: {n}");
    }
}
