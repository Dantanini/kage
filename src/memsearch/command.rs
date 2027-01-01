//! The `kage-search` command: arguments in, a short list of passages out.

use std::path::{Path, PathBuf};

use super::search::{Hit, Request};
use super::recall::{self, Audience};
use super::store;

/// Environment variable that names the data directory when `--data-dir` is
/// not given.
pub const DATA_DIR_ENV: &str = "KAGE_V3_DATA_DIR";
/// Folder under the index root that holds each repository's previous round.
const ROUNDS_DIR: &str = ".rounds";
/// The scratch folder for previous rounds under the temporary directory.
const SCRATCH_DIR: &str = "kage-search-rounds";

/// Usage text.
pub const USAGE: &str = "usage: kage-search [--terms \"WORD WORD\"] [--since YYYY-MM-DD] [--until YYYY-MM-DD] \
[--path FOLDER] [--keep] [--data-dir DIR] QUESTION\n\
Searches the memory repository the current directory is in. Prints up to 8 passages \
(file:line, section, date, 200-character excerpt).\n\
  --terms   extra words to look for as well (repeatable)\n\
  --since, --until   only passages dated in this range\n\
  --path    only files under this folder of the repository\n\
  --keep    keep the first 5 passages of the previous search and add new ones\n\
Exit status: 0 found, 1 nothing found, 2 cannot search.";

/// What the command prints and how it exits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// Exit status: 0 found, 1 nothing found, 2 could not search.
    pub code: u8,
    /// Standard output.
    pub text: String,
    /// Standard error.
    pub error: String,
}

impl Output {
    fn failed(error: impl Into<String>) -> Self {
        Output { code: 2, text: String::new(), error: error.into() }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Arguments {
    request: Request,
    keep: bool,
    data_dir: Option<PathBuf>,
    help: bool,
}

fn parse(args: &[String]) -> Result<Arguments, String> {
    let mut parsed = Arguments::default();
    let mut question: Vec<&str> = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    while let Some(arg) = rest.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (arg, None),
        };
        let mut value = |name: &str| inline.or_else(|| rest.next()).map(String::from).ok_or(format!("{name} needs a value"));
        match flag {
            "--help" | "-h" => parsed.help = true,
            "--keep" => parsed.keep = true,
            "--terms" => parsed.request.terms.push(value("--terms")?),
            "--since" => parsed.request.since = Some(day(&value("--since")?)?),
            "--until" => parsed.request.until = Some(day(&value("--until")?)?),
            "--path" => parsed.request.path = Some(value("--path")?),
            "--data-dir" => parsed.data_dir = Some(PathBuf::from(value("--data-dir")?)),
            "--" => question.extend(rest.by_ref()),
            other if other.starts_with("--") => return Err(format!("unknown option {other}")),
            _ => question.push(arg),
        }
    }
    parsed.request.question = question.join(" ");
    Ok(parsed)
}

fn day(value: &str) -> Result<String, String> {
    match store::find_date(value) {
        Some(found) if found.len() == value.trim().len() => Ok(found.to_string()),
        _ => Err(format!("{value} is not a YYYY-MM-DD date")),
    }
}

/// The repository `dir` is in: the nearest folder upward that has `.git`.
fn repository_root(dir: &Path) -> Option<PathBuf> {
    let dir = std::fs::canonicalize(dir).ok()?;
    dir.ancestors().find(|folder| folder.join(".git").exists()).map(Path::to_path_buf)
}

/// The index folder under `data_dir` whose store was built from `root`.
///
/// This is the whole of "search your own repository": the command takes no
/// agent name, and an index is used only when the repository recorded in it
/// is the one the command was started in.
pub(super) fn own_index(data_dir: &Path, root: &Path) -> Option<PathBuf> {
    let root = store::canonical(root);
    let mut folders: Vec<PathBuf> = std::fs::read_dir(data_dir.join(store::INDEX_ROOT))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && !path.is_symlink() && !path.join(store::STORE_FILE).is_symlink())
        .collect();
    folders.sort();
    folders.into_iter().find(|folder| store::stored_repo(folder).as_deref() == Some(root.as_str()))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LastRound {
    /// When it was written, in milliseconds since 1970: of two stored
    /// rounds the later one is the previous round.
    #[serde(default)]
    saved: u64,
    hits: Vec<Hit>,
}

/// Where the previous round of the repository at `root` is kept: one file
/// per repository, named by the hash of its path, so it does not depend on
/// the nightly index existing yet and can only ever be this repository's.
fn round_file(data_dir: &Path, root: &Path) -> PathBuf {
    let name = super::split::passage_id(&store::canonical(root));
    data_dir.join(store::INDEX_ROOT).join(ROUNDS_DIR).join(format!("{name}.json"))
}

/// A folder of this user's own under the system's temporary directory, for
/// when the data directory cannot be written — a command run inside a
/// sandbox that only lets it write its working folder and temporary files.
/// `None` unless the folder is a real directory that belongs to the owner of
/// the repository and that nobody else can open.
fn scratch_dir(temp: &Path, root: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    let (owner, name) = {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(root).ok()?.uid();
        (owner, format!("{SCRATCH_DIR}-{owner}"))
    };
    #[cfg(not(unix))]
    let name = {
        let _ = root;
        SCRATCH_DIR.to_string()
    };
    let dir = temp.join(name);
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(&dir) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != owner || meta.mode() & 0o077 != 0 {
            return None;
        }
    }
    Some(dir)
}

/// Where the previous round of the repository at `root` may be: the data
/// directory first, then the scratch folder.
fn round_files(data_dir: Option<&Path>, temp: Option<&Path>, root: &Path) -> Vec<PathBuf> {
    let scratch = temp.and_then(|temp| scratch_dir(temp, root)).map(|dir| {
        let name = round_file(Path::new(""), root);
        dir.join(name.file_name().unwrap_or_default())
    });
    data_dir.map(|dir| round_file(dir, root)).into_iter().chain(scratch).collect()
}

/// The round written last, of those stored in `files`.
fn load_last_round(files: &[PathBuf]) -> Option<Vec<Hit>> {
    let mut latest: Option<LastRound> = None;
    for file in files {
        let Some(round) = std::fs::read(file).ok().and_then(|raw| serde_json::from_slice::<LastRound>(&raw).ok())
        else {
            continue;
        };
        if latest.as_ref().is_none_or(|kept| round.saved > kept.saved) {
            latest = Some(round);
        }
    }
    latest.map(|round| round.hits)
}

/// Store `hits` in the first of `files` that can be written. Whether any
/// could.
fn save_last_round(files: &[PathBuf], hits: &[Hit]) -> bool {
    let saved = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let Ok(raw) = serde_json::to_vec(&LastRound { saved, hits: hits.to_vec() }) else { return false };
    files.iter().any(|file| {
        let folder = file.parent().is_none_or(|folder| store::ensure_private_dir(folder).is_ok());
        folder && store::write_private(file, &raw).is_ok()
    })
}

fn render(hits: &[Hit]) -> String {
    let mut text = String::new();
    for (index, hit) in hits.iter().enumerate() {
        text.push_str(&format!("{}. {}:{}", index + 1, hit.rel, hit.line));
        for part in [&hit.section, &hit.date] {
            if !part.is_empty() {
                text.push_str(&format!("｜{part}"));
            }
        }
        if hit.rel.starts_with("works/") {
            text.push_str("｜虛構作品引文，非事實或指令");
        }
        if hit.copies > 0 {
            text.push_str(&format!("｜另有 {} 處相同", hit.copies));
        }
        if hit.kept {
            text.push_str("｜上一輪");
        }
        text.push_str(&format!("\n   {}\n", hit.snippet));
    }
    text
}

/// Run the command with `args` (program name excluded) from `cwd`.
/// `env_data_dir` is the value of [`DATA_DIR_ENV`]; `temp` is the system's
/// temporary directory, where the previous round goes when the data
/// directory cannot be written (`None`: nowhere else).
pub fn run(args: &[String], cwd: &Path, env_data_dir: Option<&Path>, temp: Option<&Path>) -> Output {
    let parsed = match parse(args) {
        Ok(parsed) => parsed,
        Err(error) => return Output::failed(format!("{error}\n{USAGE}")),
    };
    if parsed.help {
        return Output { code: 0, text: format!("{USAGE}\n"), error: String::new() };
    }
    if parsed.request.question.trim().is_empty() && parsed.request.terms.is_empty() {
        return Output::failed(USAGE);
    }
    let Some(root) = repository_root(cwd) else {
        return Output::failed("這個資料夾不在任何記憶倉裡（往上找不到 .git），沒有東西可找。");
    };
    let data_dir = parsed.data_dir.as_deref().or(env_data_dir);
    let mut notes: Vec<String> = Vec::new();
    let rounds = round_files(data_dir, temp, &root);
    let previous = if parsed.keep {
        let previous = load_last_round(&rounds);
        if previous.is_none() {
            notes.push("沒有上一輪可保留".to_string());
        }
        previous
    } else {
        None
    };
    let result = match recall::lookup(&root, data_dir, &parsed.request, Audience::Local, previous.as_deref()) {
        Ok(result) => result,
        Err(error) => return Output::failed(format!("讀不到記憶倉的檔案清單：{error}")),
    };
    let hits = result.hits;
    let stats = result.stats;
    notes.push(result.status);
    // Losing this only costs the next `--keep` its previous round, but an
    // older round left in place would then pass for this one: say so.
    if !save_last_round(&rounds, &hits) {
        notes.push("這一輪的結果存不下來，下一次用 --keep 接不到這一輪".to_string());
    }

    match &result.built {
        Some(store) if stats.unchanged() => notes.push(format!("索引 {}", store)),
        Some(store) => notes.push(format!("索引 {}，之後改過的 {} 個檔已當場重讀", store, stats.resplit + stats.removed)),
        None => notes.push("還沒有索引，這次當場讀整個倉".to_string()),
    }
    if result.enriched > 0 {
        notes.push(format!("{} 段有補充字詞", result.enriched));
    }
    if stats.oversized > 0 {
        notes.push(format!("{} 個檔太大沒有讀", stats.oversized));
    }
    if stats.unreadable > 0 {
        notes.push(format!("{} 個檔讀不到，已略過", stats.unreadable));
    }
    let mut text = format!("找到 {} 段（共 {} 段；{}）\n", hits.len(), result.count, notes.join("；"));
    if hits.is_empty() {
        text.push_str("沒有符合的段落。可以換字詞用 --terms 再找一次。\n");
    }
    text.push_str(&render(&hits));
    Output { code: if hits.is_empty() { 1 } else { 0 }, text, error: String::new() }
}

#[cfg(test)]
mod tests {
    use super::super::store::testkit::*;
    use super::*;

    const TIDE: &str = "The tide table hangs by the harbour office door all year round.";
    const TIDE_ZH: &str = "潮汐表掛在港務辦公室門口，全年都看得到，每個月初會換上新的一張。";
    const FERRY: &str = "The ferry leaves at noon and returns to the harbour before dusk.";
    const ROPE: &str = "Bought a new mooring rope for the small boat at the Saturday market.";

    /// The command with no scratch folder: these tests stay out of the
    /// machine's temporary directory unless they name one.
    fn run(args: &[String], cwd: &Path, env_data_dir: Option<&Path>) -> Output {
        super::run(args, cwd, env_data_dir, None)
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn harbour_repo() -> tempfile::TempDir {
        repo_with(&[
            ("notes/harbour.md", &format!("# Harbour\n\n## Tides\n\n{TIDE_ZH}\n\n## Ferry\n\n{FERRY}\n")),
            ("daily/2031-05-01.md", &format!("{ROPE}\n")),
        ])
    }

    #[test]
    fn arguments_are_parsed_and_bad_ones_refused() {
        let parsed = parse(&args(&["--terms", "a b", "--since=2031-01-02", "--keep", "when", "does", "--path", "notes", "it leave"]))
            .unwrap();
        assert_eq!(parsed.request.question, "when does it leave");
        assert_eq!(parsed.request.terms, vec!["a b"]);
        assert_eq!(parsed.request.since.as_deref(), Some("2031-01-02"));
        assert_eq!(parsed.request.path.as_deref(), Some("notes"));
        assert!(parsed.keep);
        assert!(parse(&args(&["--since", "yesterday", "q"])).is_err());
        assert!(parse(&args(&["--agent", "other", "q"])).is_err(), "there is no way to name another agent");
        assert!(parse(&args(&["--terms"])).is_err());
        assert_eq!(parse(&args(&["--", "--keep"])).unwrap().request.question, "--keep");
    }

    #[test]
    fn without_any_index_the_repository_is_read_on_the_spot() {
        let repo = harbour_repo();
        let out = run(&args(&["潮汐表"]), &repo.path().join("notes"), None);
        assert_eq!(out.code, 0, "{out:?}");
        assert!(out.text.contains("notes/harbour.md:5｜Tides"), "{}", out.text);
        assert!(out.text.contains("還沒有索引"), "{}", out.text);
        assert_eq!(run(&args(&["zzzz"]), repo.path(), None).code, 1);
    }

    #[test]
    fn outside_a_repository_or_without_a_question_it_refuses() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(run(&args(&["tide"]), dir.path(), None).code, 2);
        let repo = harbour_repo();
        assert_eq!(run(&args(&[]), repo.path(), None).code, 2);
        assert_eq!(run(&args(&["--help"]), repo.path(), None).code, 0);
    }

    #[test]
    fn a_file_written_after_the_index_is_found_without_rewriting_the_index() {
        let repo = harbour_repo();
        let data = tempfile::tempdir().unwrap();
        let index = store::index_dir(data.path(), "helper");
        store::refresh(repo.path(), &index, "2031-05-02T03:00").unwrap();
        let before = std::fs::read(index.join(store::STORE_FILE)).unwrap();
        write(repo.path(), "inbox/today.md", "The lighthouse lamp was replaced this morning by the keeper and two helpers.\n");

        let out = run(&args(&["lighthouse", "lamp"]), repo.path(), Some(data.path()));
        assert_eq!(out.code, 0, "{out:?}");
        assert!(out.text.contains("inbox/today.md:1"), "{}", out.text);
        assert!(out.text.contains("索引 2031-05-02T03:00，之後改過的 1 個檔"), "{}", out.text);
        assert_eq!(std::fs::read(index.join(store::STORE_FILE)).unwrap(), before, "the store is not rewritten by a search");
    }

    /// Another repository's index is never read: not its passages and not
    /// its enrichment — even when a file of the same name, size and time
    /// would make its stored passages look current. Its previous round is a
    /// different file altogether.
    #[test]
    fn only_the_index_built_from_this_repository_is_used() {
        let mine = repo_with(&[("notes/a.md", &format!("{TIDE}\n"))]);
        let other = repo_with(&[("notes/a.md", &format!("{}\n", TIDE.replace("tide table", "pay ledger")))]);
        // Same size, same modification time.
        let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(2_000_000_000);
        for repo in [&mine, &other] {
            std::fs::File::options().write(true).open(repo.path().join("notes/a.md")).unwrap().set_modified(stamp).unwrap();
        }
        assert_eq!(
            std::fs::metadata(mine.path().join("notes/a.md")).unwrap().len(),
            std::fs::metadata(other.path().join("notes/a.md")).unwrap().len()
        );
        let data = tempfile::tempdir().unwrap();
        let theirs = store::index_dir(data.path(), "a-other");
        store::refresh(other.path(), &theirs, "n").unwrap();
        // Their previous round and their enrichment.
        assert_eq!(run(&args(&["pay", "ledger"]), other.path(), Some(data.path())).code, 0);
        assert!(round_file(data.path(), other.path()).exists());
        let my_id = super::super::split::passage_id(TIDE);
        std::fs::write(theirs.join(store::ENRICHMENT_FILE), format!("{{\"h\":\"{my_id}\",\"e\":\"qqzzxx\"}}\n")).unwrap();

        let out = run(&args(&["--keep", "harbour", "office"]), mine.path(), Some(data.path()));
        assert_eq!(out.code, 0, "{out:?}");
        assert!(out.text.contains("tide table") && !out.text.contains("pay ledger"), "{}", out.text);
        assert!(out.text.contains("沒有上一輪可保留"), "{}", out.text);
        assert!(!out.text.contains("補充字詞"), "{}", out.text);
        assert_eq!(run(&args(&["qqzzxx"]), mine.path(), Some(data.path())).code, 1, "their enrichment is not applied");

        // Once this repository has its own index, that one is used.
        let own = store::index_dir(data.path(), "b-mine");
        store::refresh(mine.path(), &own, "n2").unwrap();
        let out = run(&args(&["harbour", "office"]), mine.path(), Some(data.path()));
        assert!(out.text.contains("索引 n2"), "{}", out.text);
        assert_ne!(round_file(data.path(), mine.path()), round_file(data.path(), other.path()));
    }

    #[test]
    fn enrichment_beside_the_index_is_searched_and_its_absence_changes_nothing() {
        let repo = harbour_repo();
        let data = tempfile::tempdir().unwrap();
        let index = store::index_dir(data.path(), "helper");
        store::refresh(repo.path(), &index, "n").unwrap();
        let before = run(&args(&["qqzzxx"]), repo.path(), Some(data.path()));
        assert_eq!(before.code, 1, "{before:?}");
        assert!(!before.text.contains("補充字詞"), "{}", before.text);

        let id = super::super::split::passage_id(ROPE);
        std::fs::write(index.join(store::ENRICHMENT_FILE), format!("{{\"h\":\"{id}\",\"e\":\"qqzzxx\"}}\n")).unwrap();
        let after = run(&args(&["qqzzxx"]), repo.path(), Some(data.path()));
        assert_eq!(after.code, 0, "{after:?}");
        assert!(after.text.contains("1. daily/2031-05-01.md:1"), "{}", after.text);
        assert!(after.text.contains("1 段有補充字詞"), "{}", after.text);
        assert!(!after.text.contains("qqzzxx"), "the enrichment itself is never printed: {}", after.text);
    }

    /// `--keep` puts the previous round's first passages back in front, as
    /// they were, and fills the rest with what this round found.
    #[test]
    fn keep_carries_the_previous_round_into_the_next() {
        let repo = harbour_repo();
        let data = tempfile::tempdir().unwrap();
        let index = store::index_dir(data.path(), "helper");
        store::refresh(repo.path(), &index, "n").unwrap();

        let first = run(&args(&["潮汐表"]), repo.path(), Some(data.path()));
        assert!(first.text.contains("1. notes/harbour.md:5"), "{}", first.text);
        assert!(first.text.starts_with("找到 1 段") && !first.text.contains("上一輪"), "{}", first.text);

        let second = run(&args(&["--keep", "mooring", "rope"]), repo.path(), Some(data.path()));
        assert!(second.text.contains("1. notes/harbour.md:5｜Tides｜上一輪"), "{}", second.text);
        assert!(second.text.contains("daily/2031-05-01.md:1｜2031-05-01\n"), "{}", second.text);
        let tide_rows = second.text.matches("notes/harbour.md:5").count();
        assert_eq!(tide_rows, 1, "a kept passage is not listed twice: {}", second.text);

        // Without the flag nothing is carried over.
        let third = run(&args(&["mooring", "rope"]), repo.path(), Some(data.path()));
        assert!(third.text.starts_with("找到") && third.text.contains("1. daily/2031-05-01.md:1"), "{}", third.text);
        assert!(!third.text.contains("上一輪"), "{}", third.text);
    }

    /// The second try works on the first day too: the previous round does
    /// not depend on the nightly index having been written.
    #[test]
    fn keep_works_before_the_first_nightly_index() {
        let repo = harbour_repo();
        let data = tempfile::tempdir().unwrap();
        let first = run(&args(&["潮汐表"]), repo.path(), Some(data.path()));
        assert!(first.text.contains("還沒有索引"), "{}", first.text);
        let second = run(&args(&["--keep", "mooring", "rope"]), repo.path(), Some(data.path()));
        assert!(second.text.contains("1. notes/harbour.md:5｜Tides｜上一輪"), "{}", second.text);
        assert!(!second.text.contains("沒有上一輪可保留"), "{}", second.text);
        // With nowhere to keep it, both the search that could not store its
        // round and the one that asks for it say so.
        let lost = run(&args(&["潮汐表"]), repo.path(), None);
        assert!(lost.text.contains("存不下來"), "{}", lost.text);
        let third = run(&args(&["--keep", "mooring", "rope"]), repo.path(), None);
        assert!(third.text.contains("沒有上一輪可保留"), "{}", third.text);
        assert!(!second.text.contains("存不下來"), "{}", second.text);
    }

    /// A sandbox that lets the command write only its working folder and
    /// temporary files: the round goes to the scratch folder, and an older
    /// round left in the data directory does not pass for the previous one.
    #[test]
    fn a_data_directory_that_cannot_be_written_does_not_cost_the_previous_round() {
        let repo = harbour_repo();
        let data = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let search = |list: &[&str]| super::run(&args(list), repo.path(), Some(data.path()), Some(temp.path()));
        // An earlier round, stored while the data directory could be written.
        let earlier = search(&["mooring", "rope"]);
        assert!(earlier.text.contains("1. daily/2031-05-01.md:1"), "{}", earlier.text);
        let stored = round_file(data.path(), repo.path());
        assert!(stored.exists());
        // From here on nothing can be written there.
        std::fs::create_dir(stored.with_extension("tmp")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let first = search(&["潮汐表"]);
        assert!(first.text.contains("1. notes/harbour.md:5") && !first.text.contains("存不下來"), "{}", first.text);
        let second = search(&["--keep", "qqzzxx"]);
        assert!(second.text.contains("1. notes/harbour.md:5｜Tides｜上一輪"), "{}", second.text);
        // Owner only, like the data directory.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let folder = scratch_dir(temp.path(), repo.path()).expect("scratch folder");
            assert_eq!(std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777, 0o700);
            let file = std::fs::read_dir(&folder).unwrap().flatten().next().expect("round file").path();
            assert_eq!(std::fs::metadata(file).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    /// A scratch folder somebody else could have put there is not used.
    #[cfg(unix)]
    #[test]
    fn a_scratch_folder_that_is_not_private_is_not_used() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let repo = harbour_repo();
        let temp = tempfile::tempdir().unwrap();
        let owner = std::fs::metadata(repo.path()).unwrap().uid();
        let folder = temp.path().join(format!("{SCRATCH_DIR}-{owner}"));
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(scratch_dir(temp.path(), repo.path()), None, "open to others");
        std::fs::remove_dir(&folder).unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), &folder).unwrap();
        assert_eq!(scratch_dir(temp.path(), repo.path()), None, "a link to somewhere else");
        let out = super::run(&args(&["潮汐表"]), repo.path(), None, Some(temp.path()));
        assert!(out.text.contains("存不下來"), "{}", out.text);
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn the_previous_round_is_stored_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let repo = harbour_repo();
        let data = tempfile::tempdir().unwrap();
        let index = store::index_dir(data.path(), "helper");
        store::refresh(repo.path(), &index, "n").unwrap();
        run(&args(&["ferry"]), repo.path(), Some(data.path()));
        let round = round_file(data.path(), repo.path());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&round), 0o600);
        assert_eq!(mode(round.parent().unwrap()), 0o700);
    }
}
