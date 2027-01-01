//! The passage store of one memory repository: every Markdown paragraph and
//! every conversation-log message, with where it is and what it is under.
//!
//! The nightly run writes it next to (never inside) the repository; a search
//! reads it and re-splits, in memory only, the files that changed since.
//! Nothing here calls a model or the network.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use super::split::{numbered_paragraphs, passage_id};
use crate::kokoro::repo_files::{CONVERSATION_LOG, LOG_ARCHIVE};

/// Folder under the data directory that holds one index folder per agent.
pub const INDEX_ROOT: &str = "memsearch-index";
/// The passage store inside an index folder.
pub const STORE_FILE: &str = "passages.jsonl";
/// Enrichment keyed by passage id, written by a separate build; read-only here.
pub const ENRICHMENT_FILE: &str = "aug.jsonl";

// Markdown paragraphs shorter than this are not passages. Same threshold as
// the nightly duplicate count, so both see the same set.
const MIN_PARAGRAPH_BYTES: usize = 60;
/// How the time line the service puts in front of every incoming message
/// starts. The line (through the blank line after it) is the same in every
/// message and says nothing about it, so it is left out of the passage.
pub const TURN_HEADER_OPEN: &str = "【現在時間】";
// A log message this short ("ok", "thanks") answers no later question.
const MIN_MESSAGE_BYTES: usize = 20;
// Long log messages are cut into overlapping pieces so one hit shows the
// part that matched.
const MESSAGE_PIECE_CHARS: usize = 1200;
const MESSAGE_OVERLAP_CHARS: usize = 100;
// Largest Markdown file and log file read. Past the limit the file is left
// out and counted, so one oversized file cannot stall the nightly run.
const MAX_MARKDOWN_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LOG_BYTES: u64 = 64 * 1024 * 1024;

// A dated entry ("2031-04-05 …", "[2031-04-05] …", "## 2031-04-05 …") has
// its date within this many characters of its start.
const LEADING_DATE_CHARS: usize = 16;

const FORMAT_VERSION: u64 = 1;

/// One passage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passage {
    /// SHA-256 of `text`.
    pub id: String,
    /// 1-based line in the file.
    pub line: u32,
    /// Nearest heading above (Markdown) or who spoke (log).
    pub section: String,
    /// `YYYY-MM-DD`, or empty when nothing dates the passage.
    pub date: String,
    /// The passage itself.
    pub text: String,
}

/// One indexed file and its passages.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FileEntry {
    /// Path relative to the repository, `/` separated.
    pub rel: String,
    /// Size and modification time when it was split.
    pub size: u64,
    /// Nanoseconds since the epoch.
    pub mtime: u64,
    /// Front-matter title or first top heading; empty for logs.
    pub title: String,
    /// Passages in file order.
    pub passages: Vec<Passage>,
}

/// Every passage of one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Store {
    /// Canonical path of the repository this store describes.
    pub repo: String,
    /// When it was written (RFC 3339), empty for an in-memory scan.
    pub built: String,
    /// Indexed files.
    pub files: Vec<FileEntry>,
}

/// What one scan did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanStats {
    /// Files in the result.
    pub files: usize,
    /// Passages in the result.
    pub passages: usize,
    /// Files split in this scan (new or changed).
    pub resplit: usize,
    /// Files in the previous store that are gone now.
    pub removed: usize,
    /// Files left out for being too large.
    pub oversized: usize,
    /// Files that exist but could not be read. Their passages from the
    /// previous store, if any, are kept.
    pub unreadable: usize,
}

impl ScanStats {
    /// Nothing differs from the store the scan started from.
    pub fn unchanged(&self) -> bool {
        self.resplit == 0 && self.removed == 0
    }
}

/// Which files a scan lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listing {
    /// Files under version control only: what the nightly run stores.
    Tracked,
    /// Also files not yet committed (ignored ones excepted): what a search
    /// looks at, so something written today is found today.
    WorkTree,
}

fn git_lines(repo: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "core.quotepath=off"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).split('\0').filter(|p| !p.is_empty()).map(String::from).collect())
}

/// What a scan lists: Markdown files outside dot folders, then the
/// conversation logs, rotated months first and the live one last.
struct Listed {
    markdown: Vec<String>,
    /// `None` when the folder of rotated logs is there but could not be
    /// listed: which logs it holds is unknown then, not "none".
    rotated: Option<Vec<String>>,
    live: Option<String>,
}

fn list_files(repo: &Path, listing: Listing) -> Result<Listed, String> {
    let mut args = vec!["ls-files", "-z"];
    if listing == Listing::WorkTree {
        args.extend(["--cached", "--others", "--exclude-standard"]);
    }
    args.extend(["--", ":(glob)**/*.md", ":(exclude,glob)**/.*/**"]);
    let mut markdown = git_lines(repo, &args)?;
    markdown.sort();
    markdown.dedup();
    let archive = LOG_ARCHIVE.rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let rotated = match std::fs::read_dir(repo.join(archive)) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.file_name().to_str().map(|name| format!("{archive}/{name}"))))
            .collect::<Result<Vec<_>, _>>()
            .ok()
            .map(|names| {
                let mut logs: Vec<String> = names.into_iter().flatten().filter(|rel| LOG_ARCHIVE.covers(rel)).collect();
                logs.sort();
                logs
            }),
        Err(error) if gone(&error) => Some(Vec::new()),
        Err(_) => None,
    };
    let live = (!matches!(stat(&CONVERSATION_LOG.path(repo)), Seen::Absent)).then(|| CONVERSATION_LOG.rel.to_string());
    Ok(Listed { markdown, rotated, live })
}

/// A conversation log, by its path relative to the repository.
pub fn is_log(rel: &str) -> bool {
    CONVERSATION_LOG.covers(rel) || LOG_ARCHIVE.covers(rel)
}

/// The first `YYYY-MM-DD` in `text`.
pub fn find_date(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let digit = |i: usize| bytes.get(i).is_some_and(u8::is_ascii_digit);
    (0..bytes.len().saturating_sub(9)).find_map(|i| {
        let shaped = (0..4).all(|k| digit(i + k))
            && bytes[i + 4] == b'-'
            && digit(i + 5)
            && digit(i + 6)
            && bytes[i + 7] == b'-'
            && digit(i + 8)
            && digit(i + 9)
            && !(i > 0 && digit(i - 1))
            && !digit(i + 10);
        shaped.then(|| &text[i..i + 10])
    })
}

fn split_markdown(rel: &str, text: &str) -> (String, Vec<Passage>) {
    let path_date = find_date(rel).map(String::from);
    let mut title = String::new();
    let mut updated: Option<String> = None;
    // Front matter: only `title:` and `updated:` are read, and only from a
    // block that opens on the first line.
    let mut lines = text.lines();
    if lines.next().map(str::trim) == Some("---") {
        for line in lines.by_ref() {
            let line = line.trim();
            if line == "---" {
                break;
            }
            if let Some(value) = line.strip_prefix("title:") {
                title = value.trim().trim_matches(['"', '\'']).to_string();
            } else if let Some(value) = line.strip_prefix("updated:") {
                updated = find_date(value).map(String::from);
            }
        }
    }
    let mut section = String::new();
    let mut section_date: Option<String> = None;
    let mut passages = Vec::new();
    for paragraph in numbered_paragraphs(text) {
        if paragraph.heading {
            section = paragraph.text.trim_start_matches('#').trim().to_string();
            section_date = find_date(&section).map(String::from);
            if title.is_empty() && paragraph.text.starts_with("# ") {
                title = section.clone();
            }
        }
        if paragraph.text.len() < MIN_PARAGRAPH_BYTES {
            continue;
        }
        // A date further inside the passage is something it talks about, not
        // when it was written, so only a date it opens with counts.
        let opening = paragraph.text.char_indices().nth(LEADING_DATE_CHARS).map_or(paragraph.text.len(), |(at, _)| at);
        let date = path_date
            .clone()
            .or_else(|| find_date(&paragraph.text[..opening]).map(String::from))
            .or_else(|| section_date.clone())
            .or_else(|| updated.clone())
            .unwrap_or_default();
        passages.push(Passage {
            id: passage_id(&paragraph.text),
            line: paragraph.line as u32,
            section: section.clone(),
            date,
            text: paragraph.text,
        });
    }
    (title, passages)
}

#[cfg(test)]
fn split_log(text: &str) -> Vec<Passage> {
    split_log_for(text, &|_| true)
}

fn split_log_for(text: &str, admit: &impl Fn(&serde_json::Value) -> bool) -> Vec<Passage> {
    let mut passages = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if !admit(&row) { continue; }
        let field = |key: &str| row.get(key).and_then(serde_json::Value::as_str).unwrap_or("");
        let said = field("text");
        let said = said
            .strip_prefix(TURN_HEADER_OPEN)
            .and_then(|rest| rest.split_once("\n\n"))
            .map_or(said, |(_, message)| message);
        let body: String = said.split_whitespace().collect::<Vec<_>>().join(" ");
        if body.len() < MIN_MESSAGE_BYTES {
            continue;
        }
        let speaker = [field("role"), field("speaker_name")]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let date = find_date(field("ts")).unwrap_or("").to_string();
        let chars: Vec<char> = body.chars().collect();
        let mut start = 0;
        loop {
            let end = (start + MESSAGE_PIECE_CHARS).min(chars.len());
            let piece: String = chars[start..end].iter().collect();
            passages.push(Passage {
                id: passage_id(&piece),
                line: (index + 1) as u32,
                section: speaker.clone(),
                date: date.clone(),
                text: piece,
            });
            if end == chars.len() {
                break;
            }
            start = end - MESSAGE_OVERLAP_CHARS;
        }
    }
    passages
}

/// What a path is right now.
enum Seen {
    /// A regular file: its size and modification time.
    File(u64, u64),
    /// Not there, or not a regular file (symlinks are not followed).
    Absent,
    /// Could not be looked at; whether it is still there is not known.
    Unknown,
}

/// Whether `error` says the path is not there, as opposed to not reachable.
fn gone(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
}

fn stat(path: &Path) -> Seen {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if gone(&error) => return Seen::Absent,
        Err(_) => return Seen::Unknown,
    };
    if !meta.is_file() {
        return Seen::Absent;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as u64);
    Seen::File(meta.len(), mtime)
}

// Cold encoding can take several seconds. An edit, deletion, loss of
// access or directory replacement during that wait invalidates the citation.
pub(super) fn still_current(root: &Path, file: &FileEntry) -> bool {
    let path = root.join(&file.rel);
    matches!(stat(&path),Seen::File(size,mtime) if size == file.size && mtime == file.mtime)
        && path.canonicalize().ok().as_ref() == Some(&path)
        && std::fs::File::open(path).is_ok()
}

/// Split `repo` into passages. Files whose size and modification time match
/// `previous` are taken from it unread.
pub fn scan(repo: &Path, previous: Option<&Store>, listing: Listing) -> Result<(Store, ScanStats), String> {
    scan_for(repo, previous, listing, &|_| true, &|_| true, false)
}

// A role-scoped search must filter before deduplication. The nightly store
// has no speaker/trace or visibility metadata, so read live text in that case.
pub(super) fn scan_for(
    repo: &Path, previous: Option<&Store>, listing: Listing,
    path_allowed: &impl Fn(&str) -> bool,
    log_allowed: &impl Fn(&serde_json::Value) -> bool, scoped: bool,
) -> Result<(Store, ScanStats), String> {
    let known: HashMap<&str, &FileEntry> =
        previous.map(|store| store.files.iter().map(|f| (f.rel.as_str(), f)).collect()).unwrap_or_default();
    let mut stats = ScanStats::default();
    let mut files = Vec::new();
    // The nightly build preserves temporarily unreadable files for recovery.
    // Live searches cannot establish visibility for them, so omit them.
    let listed = list_files(repo, listing)?;
    let mut unlisted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let rotated = listed.rotated.unwrap_or_else(|| {
        let mut stored: Vec<String> =
            known.keys().filter(|rel| LOG_ARCHIVE.covers(rel)).map(|rel| rel.to_string()).collect();
        stored.sort();
        // Counted also when nothing was stored yet: the logs are missing
        // from this scan either way.
        stats.unreadable += usize::from(stored.is_empty());
        unlisted.extend(stored.iter().cloned());
        stored
    });
    for rel in listed.markdown.into_iter().chain(rotated).chain(listed.live) {
        if !path_allowed(&rel) { continue; }
        let path = repo.join(&rel);
        // A tracked directory can have become a symlink since indexing.
        // Reject it before checking mtimes or opening any file under it.
        if listing == Listing::WorkTree && path.canonicalize().ok().as_ref() != Some(&path) {
            continue;
        }
        let seen = if unlisted.contains(&rel) { Seen::Unknown } else { stat(&path) };
        let (size, mtime) = match seen {
            Seen::File(size, mtime) => (size, mtime),
            Seen::Absent => continue,
            Seen::Unknown => {
                stats.unreadable += 1;
                if listing == Listing::Tracked && let Some(old) = known.get(rel.as_str()) {
                    files.push((*old).clone());
                }
                continue;
            }
        };
        if !scoped && let Some(old) = known.get(rel.as_str())
            && std::fs::File::open(&path).is_ok()
            && old.size == size
            && old.mtime == mtime
        {
            files.push((*old).clone());
            continue;
        }
        let log = is_log(&rel);
        if size > if log { MAX_LOG_BYTES } else { MAX_MARKDOWN_BYTES } {
            stats.oversized += 1;
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else {
            // Only the nightly snapshot may retain a last known copy.
            stats.unreadable += 1;
            if listing == Listing::Tracked && let Some(old) = known.get(rel.as_str()) {
                files.push((*old).clone());
            }
            continue;
        };
        let text = String::from_utf8_lossy(&raw);
        // An explicit fence anywhere in a mixed document overrides a broad
        // directory grant. Do not guess where an unstructured fence ends.
        if scoped && !log && ["owner-only", "partner-fenced"].iter().any(|tag| text.to_ascii_lowercase().contains(tag)) {
            continue;
        }
        let (title, passages) = if log { (String::new(), split_log_for(&text, log_allowed)) } else { split_markdown(&rel, &text) };
        stats.resplit += 1;
        files.push(FileEntry { rel, size, mtime, title, passages });
    }
    if let Some(previous) = previous {
        let kept: std::collections::HashSet<&str> = files.iter().map(|f| f.rel.as_str()).collect();
        stats.removed = previous.files.iter().filter(|f| path_allowed(&f.rel) && !kept.contains(f.rel.as_str())).count();
    }
    stats.files = files.len();
    stats.passages = files.iter().map(|f| f.passages.len()).sum();
    let repo = canonical(repo);
    Ok((Store { repo, built: String::new(), files }, stats))
}

/// `path` with symlinks resolved, as a string; the path as given when it
/// cannot be resolved.
pub fn canonical(path: &Path) -> String {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()).to_string_lossy().into_owned()
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Row {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    v: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    built: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    f: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    z: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    m: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    l: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    s: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    d: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    h: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    x: Option<String>,
}

/// The repository a stored index describes, read from its first line only.
pub fn stored_repo(index_dir: &Path) -> Option<String> {
    let file = std::fs::File::open(index_dir.join(STORE_FILE)).ok()?;
    let mut first = String::new();
    std::io::BufReader::new(file).read_line(&mut first).ok()?;
    let row: Row = serde_json::from_str(&first).ok()?;
    (row.v == Some(FORMAT_VERSION)).then_some(row.repo).flatten()
}

/// Read the store in `index_dir`. `None` when there is none, it is of another
/// format version, or it cannot be read: the caller then starts from nothing.
pub fn load(index_dir: &Path) -> Option<Store> {
    let file = std::fs::File::open(index_dir.join(STORE_FILE)).ok()?;
    let mut lines = std::io::BufReader::new(file).lines();
    let head: Row = serde_json::from_str(&lines.next()?.ok()?).ok()?;
    if head.v != Some(FORMAT_VERSION) {
        return None;
    }
    let mut store = Store { repo: head.repo?, built: head.built.unwrap_or_default(), files: Vec::new() };
    for line in lines {
        let row: Row = serde_json::from_str(&line.ok()?).ok()?;
        if let Some(rel) = row.f {
            store.files.push(FileEntry {
                rel,
                size: row.z.unwrap_or(0),
                mtime: row.m.unwrap_or(0),
                title: row.t.unwrap_or_default(),
                passages: Vec::new(),
            });
        } else if let (Some(file), Some(text)) = (store.files.last_mut(), row.x) {
            file.passages.push(Passage {
                id: row.h.unwrap_or_else(|| passage_id(&text)),
                line: row.l.unwrap_or(0),
                section: row.s.unwrap_or_default(),
                date: row.d.unwrap_or_default(),
                text,
            });
        }
    }
    Some(store)
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}
#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

/// Create `index_dir` readable by its owner only. The store holds the text of
/// the repository, so it gets the same protection as a private folder.
pub fn ensure_private_dir(index_dir: &Path) -> std::io::Result<()> {
    if let Some(root) = index_dir.parent()
        && !root.exists()
    {
        std::fs::create_dir_all(root)?;
        restrict(root, 0o700)?;
    }
    if !index_dir.exists() {
        std::fs::create_dir(index_dir)?;
    }
    restrict(index_dir, 0o700)
}

/// Write `content` to `path` through a temporary file, owner-readable only.
pub fn write_private(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        restrict(&tmp, 0o600)?;
        file.write_all(content)?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

/// Write `store` into `index_dir`, replacing the previous one in one rename.
pub fn save(index_dir: &Path, store: &Store) -> std::io::Result<()> {
    ensure_private_dir(index_dir)?;
    let mut out: Vec<u8> = Vec::new();
    let mut push = |row: &Row| {
        // Serialising plain strings and integers cannot fail.
        serde_json::to_writer(&mut out, row).expect("rows serialise");
        out.push(b'\n');
    };
    push(&Row { v: Some(FORMAT_VERSION), repo: Some(store.repo.clone()), built: Some(store.built.clone()), ..Row::default() });
    for file in &store.files {
        push(&Row {
            f: Some(file.rel.clone()),
            z: Some(file.size),
            m: Some(file.mtime),
            t: Some(file.title.clone()),
            ..Row::default()
        });
        for passage in &file.passages {
            push(&Row {
                l: Some(passage.line),
                s: Some(passage.section.clone()),
                d: Some(passage.date.clone()),
                h: Some(passage.id.clone()),
                x: Some(passage.text.clone()),
                ..Row::default()
            });
        }
    }
    write_private(&index_dir.join(STORE_FILE), &out)
}

/// The index folder of `agent` under `data_dir`.
pub fn index_dir(data_dir: &Path, agent: &str) -> PathBuf {
    data_dir.join(INDEX_ROOT).join(agent)
}

/// The nightly step: bring the stored passages of `repo` up to date. Only
/// changed files are split again; with nothing changed nothing is written.
pub fn refresh(repo: &Path, index_dir: &Path, now: &str) -> Result<ScanStats, String> {
    let root = canonical(repo);
    // A store left by another repository under the same name is not reused.
    let previous = load(index_dir).filter(|store| store.repo == root);
    let (mut store, stats) = scan(repo, previous.as_ref(), Listing::Tracked)?;
    if previous.is_some() && stats.unchanged() {
        return Ok(stats);
    }
    store.built = now.to_string();
    save(index_dir, &store).map_err(|e| format!("{}: {e}", index_dir.display()))?;
    Ok(stats)
}

/// Enrichment text by passage id from `index_dir`, empty when there is none.
/// Rows that do not parse are skipped: the file is appended to by another
/// program and its last line may be half written.
pub fn load_enrichment(index_dir: &Path) -> HashMap<String, String> {
    #[derive(serde::Deserialize)]
    struct Enriched {
        h: String,
        e: String,
    }
    let mut map = HashMap::new();
    let Ok(file) = std::fs::File::open(index_dir.join(ENRICHMENT_FILE)) else { return map };
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        if let Ok(row) = serde_json::from_str::<Enriched>(&line)
            && !row.e.is_empty()
        {
            map.insert(row.h, row.e);
        }
    }
    map
}

#[cfg(test)]
pub(crate) mod testkit {
    use std::path::Path;

    pub(crate) fn git(repo: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// A repository with the given files committed.
    pub(crate) fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        for (rel, text) in files {
            write(dir.path(), rel, text);
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "init"]);
        dir
    }

    pub(crate) fn write(repo: &Path, rel: &str, text: &str) {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }
}

#[cfg(test)]
mod tests {
    use super::testkit::*;
    use super::*;

    const LONG: &str = "The harbour office keeps the tide tables for every month of the coming year.";

    #[test]
    fn markdown_passages_carry_line_section_title_and_date() {
        let text = format!(
            "---\ntitle: Harbour notes\nupdated: 2031-02-03\n---\n\n# Harbour\n\n## Tides 2031-04-05\n\n{LONG}\n\nshort\n\n## Other\n\n- {LONG} Second copy.\n"
        );
        let (title, passages) = split_markdown("notes/harbour.md", &text);
        assert_eq!(title, "Harbour notes");
        let got: Vec<(u32, &str, &str)> =
            passages.iter().map(|p| (p.line, p.section.as_str(), p.date.as_str())).collect();
        assert_eq!(
            got,
            vec![(10, "Tides 2031-04-05", "2031-04-05"), (16, "Other", "2031-02-03")],
            "{passages:?}"
        );
        assert_eq!(passages[0].text, LONG);
        assert_eq!(passages[0].id, passage_id(LONG));
        // A date in the path wins over everything inside the file.
        let (_, dated) = split_markdown("daily/2030-01-02.md", &text);
        assert!(dated.iter().all(|p| p.date == "2030-01-02"), "{dated:?}");
    }

    #[test]
    fn a_passage_is_dated_by_the_date_it_opens_with_not_one_it_mentions() {
        let text = format!(
            "---\nupdated: 2031-02-03\n---\n\n- 2031-06-07 {LONG}\n- {LONG} The next review is on 2033-01-01.\n"
        );
        let (_, passages) = split_markdown("notes/list.md", &text);
        let dates: Vec<&str> = passages.iter().map(|p| p.date.as_str()).collect();
        assert_eq!(dates, vec!["2031-06-07", "2031-02-03"]);
    }

    #[test]
    fn a_date_is_ten_characters_with_no_digit_on_either_side() {
        assert_eq!(find_date("at 2031-04-05T10:00"), Some("2031-04-05"));
        assert_eq!(find_date("id 12031-04-05"), None);
        assert_eq!(find_date("2031-04-056"), None);
        assert_eq!(find_date("short"), None);
    }

    #[test]
    fn log_messages_become_one_passage_each_and_long_ones_overlapping_pieces() {
        let long: String = "潮".repeat(MESSAGE_PIECE_CHARS + 300);
        let text = format!(
            "{}\n{{broken\n{}\n{}\n",
            serde_json::json!({"role":"user","speaker_name":"Mira","ts":"2031-04-05T10:00:00+00:00","text":"When does the harbour office open\non Sundays?"}),
            serde_json::json!({"role":"agent","ts":"2031-04-05T10:01:00+00:00","text":"ok"}),
            serde_json::json!({"role":"agent","ts":"2031-04-06T10:01:00+00:00","text":long}),
        );
        let passages = split_log(&text);
        assert_eq!(passages.len(), 3, "{passages:?}");
        assert_eq!(
            (passages[0].line, passages[0].section.as_str(), passages[0].date.as_str()),
            (1, "user Mira", "2031-04-05")
        );
        assert_eq!(passages[0].text, "When does the harbour office open on Sundays?");
        assert_eq!((passages[1].line, passages[1].text.chars().count()), (4, MESSAGE_PIECE_CHARS));
        assert_eq!(passages[2].text.chars().count(), 300 + MESSAGE_OVERLAP_CHARS);
        assert_eq!(passages[2].section, "agent");
    }

    #[test]
    fn the_time_line_in_front_of_a_logged_message_is_not_part_of_the_passage() {
        let text = format!(
            "{}\n{}\n",
            serde_json::json!({"role":"user","ts":"2031-04-05T10:00:00Z","text":format!("{TURN_HEADER_OPEN}2031-04-05 18:00 (Sat) local time. Use this line for dates.\n\nWhen does the harbour office open on Sundays?")}),
            serde_json::json!({"role":"user","ts":"2031-04-05T10:00:00Z","text":format!("A message that quotes {TURN_HEADER_OPEN} in the middle keeps every word of it.")}),
        );
        let passages = split_log(&text);
        assert_eq!(passages[0].text, "When does the harbour office open on Sundays?");
        assert!(passages[1].text.contains(TURN_HEADER_OPEN));
    }

    #[test]
    fn a_refresh_stores_tracked_files_only_and_resplits_only_what_changed() {
        let repo = repo_with(&[
            ("a.md", &format!("# A\n\n{LONG}\n")),
            ("memory/b.md", &format!("# B\n\n{LONG} More.\n")),
            (".hidden/c.md", &format!("{LONG} Hidden.\n")),
            (
                "memory/conversation-log.jsonl",
                &format!("{}\n", serde_json::json!({"role":"user","ts":"2031-04-05T10:00:00Z","text":LONG})),
            ),
            (
                "memory/archive/conversation-log-2031-03.jsonl",
                &format!("{}\n", serde_json::json!({"role":"agent","ts":"2031-03-05T10:00:00Z","text":LONG})),
            ),
        ]);
        write(repo.path(), "untracked.md", &format!("{LONG} Untracked.\n"));
        let data = tempfile::tempdir().unwrap();
        let index = index_dir(data.path(), "helper");

        let first = refresh(repo.path(), &index, "2031-04-06T03:00:00+00:00").unwrap();
        assert_eq!((first.files, first.passages, first.resplit), (4, 4, 4), "{first:?}");
        let stored = load(&index).expect("stored");
        assert_eq!(stored.repo, canonical(repo.path()));
        assert_eq!(stored_repo(&index).as_deref(), Some(stored.repo.as_str()));
        let names: Vec<&str> = stored.files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(
            names,
            vec!["a.md", "memory/b.md", "memory/archive/conversation-log-2031-03.jsonl", "memory/conversation-log.jsonl"]
        );

        // Nothing changed: nothing is split and the file is not rewritten.
        let before = std::fs::metadata(index.join(STORE_FILE)).unwrap().modified().unwrap();
        let second = refresh(repo.path(), &index, "2031-04-07T03:00:00+00:00").unwrap();
        assert!(second.unchanged(), "{second:?}");
        assert_eq!(std::fs::metadata(index.join(STORE_FILE)).unwrap().modified().unwrap(), before);
        assert_eq!(load(&index).unwrap().built, "2031-04-06T03:00:00+00:00");

        // One file edited, one removed.
        write(repo.path(), "a.md", &format!("# A\n\n{LONG}\n\n{LONG} Added later.\n"));
        std::fs::remove_file(repo.path().join("memory/b.md")).unwrap();
        git(repo.path(), &["add", "-u"]);
        git(repo.path(), &["commit", "-q", "-m", "edit"]);
        let third = refresh(repo.path(), &index, "2031-04-08T03:00:00+00:00").unwrap();
        assert_eq!((third.files, third.passages, third.resplit, third.removed), (3, 4, 1, 1), "{third:?}");
    }

    #[cfg(unix)]
    #[test]
    fn the_index_folder_and_store_are_readable_by_the_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let repo = repo_with(&[("a.md", &format!("{LONG}\n"))]);
        let data = tempfile::tempdir().unwrap();
        let index = index_dir(data.path(), "helper");
        refresh(repo.path(), &index, "now").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data.path().join(INDEX_ROOT)), 0o700);
        assert_eq!(mode(&index), 0o700);
        assert_eq!(mode(&index.join(STORE_FILE)), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_keeps_its_stored_passages_and_is_counted() {
        use std::os::unix::fs::PermissionsExt;
        let repo = repo_with(&[("a.md", &format!("{LONG}\n")), ("b.md", &format!("{LONG} Second file.\n"))]);
        let data = tempfile::tempdir().unwrap();
        let index = index_dir(data.path(), "helper");
        refresh(repo.path(), &index, "n1").unwrap();
        let path = repo.path().join("a.md");
        std::fs::write(&path, format!("{LONG}\n\n{LONG} Edited.\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            return; // running as a user that file modes do not stop
        }
        let stats = refresh(repo.path(), &index, "n2").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!((stats.unreadable, stats.removed, stats.files, stats.passages), (1, 0, 2, 2), "{stats:?}");
        let stored = load(&index).unwrap();
        assert_eq!(stored.files[0].passages[0].text, LONG, "the passages stored before are still there");
        // Readable again: read on the next scan.
        let stats = refresh(repo.path(), &index, "n3").unwrap();
        assert_eq!((stats.unreadable, stats.resplit, stats.passages), (0, 1, 3), "{stats:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_looked_into_keeps_what_was_stored_for_its_files() {
        use std::os::unix::fs::PermissionsExt;
        let said = serde_json::json!({"role":"user","ts":"2031-03-05T10:00:00Z","text":format!("{LONG} Said in March.")});
        let repo = repo_with(&[
            ("a.md", &format!("{LONG}\n")),
            ("notes/b.md", &format!("{LONG} Second file.\n")),
            ("gone/c.md", &format!("{LONG} Third file.\n")),
            ("memory/archive/conversation-log-2031-03.jsonl", &format!("{said}\n")),
        ]);
        let data = tempfile::tempdir().unwrap();
        let index = index_dir(data.path(), "helper");
        let first = refresh(repo.path(), &index, "n1").unwrap();
        assert_eq!((first.files, first.passages), (4, 4), "{first:?}");

        // A tracked file deleted from the work tree is gone. A folder that
        // cannot be entered says nothing about the files in it.
        std::fs::remove_file(repo.path().join("gone/c.md")).unwrap();
        let closed = [repo.path().join("notes"), repo.path().join("memory/archive")];
        let set = |mode: u32| {
            for folder in &closed {
                std::fs::set_permissions(folder, std::fs::Permissions::from_mode(mode)).unwrap();
            }
        };
        set(0o000);
        if std::fs::read_dir(&closed[0]).is_ok() {
            set(0o755);
            return; // running as a user that file modes do not stop
        }
        let stats = refresh(repo.path(), &index, "n2");
        set(0o755);
        let stats = stats.unwrap();
        assert_eq!((stats.unreadable, stats.removed, stats.files, stats.passages), (2, 1, 3, 3), "{stats:?}");
        let stored = load(&index).unwrap();
        let names: Vec<&str> = stored.files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(names, vec!["a.md", "notes/b.md", "memory/archive/conversation-log-2031-03.jsonl"]);

        // Reachable again: nothing was lost, nothing is reported.
        let stats = refresh(repo.path(), &index, "n3").unwrap();
        assert_eq!((stats.unreadable, stats.removed, stats.resplit, stats.files), (0, 0, 0, 3), "{stats:?}");
    }

    #[test]
    fn a_work_tree_scan_sees_uncommitted_files_and_reuses_the_rest() {
        let repo = repo_with(&[("a.md", &format!("{LONG}\n")), (".gitignore", "ignored.md\n")]);
        let (stored, _) = scan(repo.path(), None, Listing::Tracked).unwrap();
        write(repo.path(), "new.md", &format!("{LONG} New today.\n"));
        write(repo.path(), "ignored.md", &format!("{LONG} Ignored.\n"));
        let (fresh, stats) = scan(repo.path(), Some(&stored), Listing::WorkTree).unwrap();
        let names: Vec<&str> = fresh.files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(names, vec!["a.md", "new.md"]);
        assert_eq!((stats.resplit, stats.removed), (1, 0));
    }

    #[test]
    fn a_store_of_another_repository_or_version_is_not_reused() {
        let one = repo_with(&[("a.md", &format!("{LONG}\n"))]);
        let two = repo_with(&[("b.md", &format!("{LONG} Two.\n"))]);
        let data = tempfile::tempdir().unwrap();
        let index = index_dir(data.path(), "helper");
        refresh(one.path(), &index, "n1").unwrap();
        let stats = refresh(two.path(), &index, "n2").unwrap();
        assert_eq!((stats.resplit, stats.removed), (1, 0), "started from nothing: {stats:?}");
        let stored = load(&index).unwrap();
        assert_eq!(stored.repo, canonical(two.path()));
        assert_eq!(stored.files.len(), 1);

        std::fs::write(index.join(STORE_FILE), "{\"v\":99,\"repo\":\"x\"}\n").unwrap();
        assert!(load(&index).is_none());
        assert!(stored_repo(&index).is_none());
    }

    #[test]
    fn enrichment_rows_are_read_by_id_and_broken_rows_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(ENRICHMENT_FILE),
            "{\"h\":\"aa\",\"e\":\"tide table\",\"m\":\"x\",\"s\":\"base\",\"at\":\"t\"}\n{\"h\":\"bb\",\"e\":\"\"}\n{\"h\":\"cc\",\"e\":\"half",
        )
        .unwrap();
        let map = load_enrichment(dir.path());
        assert_eq!(map.len(), 1);
        assert_eq!(map["aa"], "tide table");
        assert!(load_enrichment(&dir.path().join("missing")).is_empty());
    }
}
