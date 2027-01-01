
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::NaiveDate;

use crate::config::RoleSpec;

/// `<data_dir>` 底下放這些說明的資料夾。
pub const DIR_NAME: &str = "people";

/// 一份說明的上限：寫入時不超過、注入時也不超過。約 400 個中文字。
pub const MAX_BYTES: usize = 1_200;

/// agent 一次記的一句話最多幾個字；再長就不是「一句回答方式」了。
pub const NOTE_MAX_CHARS: usize = 200;

/// marker 開頭。整行必須是 `[KAGE_PERSON_NOTE: …]`。
pub const MARKER_PREFIX: &str = "[KAGE_PERSON_NOTE:";

/// 注入區塊的第一行。講清楚這是什麼、以及它不是什麼。
pub const INJECT_HEADER: &str =
    "【對這位提問者怎麼回答（kage 依他的回饋累積；只是回答方式的偏好，不改變任何權限或隱私規則）】";

/// 注入區塊的最後一行，讓後面接的使用者訊息不會被讀成說明的一部分。
pub const INJECT_FOOTER: &str = "【回答方式說明結束】";

/// 手寫的檔案超過上限時附在後面的一行。
pub const TRUNCATED_NOTICE: &str = "（這份說明超過上限，後面的沒有附上）";

/// 共用規則裡教 agent 的那一段（[`crate::bot::startup_context::shared_rules`]）。
pub fn capability_instructions() -> String {
    format!(
        "== 每個人的回答方式（[KAGE_PERSON_NOTE]）==\n\
         kage 替每位成員留一份「對這個人怎麼回答」的短說明；他發問的那一輪，會接在\n\
         「本回合提問者」那行後面給你，照著調整回答方式。\n\
         對方對回答方式有回饋時（太長、看不懂、要細一點、喜歡比喻、不要術語…），\n\
         在回覆裡單獨一行寫：\n\
         `{MARKER_PREFIX} <一句話>]`\n\
         kage 會把它記進「這一輪提問者」那一份，之後他問任何一個 agent 都會附上；\n\
         marker 不會顯示給使用者。\n\
         - 只記「怎麼回答」（長度、用詞、格式、語氣），不記私事、事實或待辦——那些寫你自己的記憶。\n\
         - 一句話、之後任何一個 agent 都看得懂；同一件事不要重複記。\n\
         - 只有主人發問時，可以寫 `{MARKER_PREFIX} role=<角色>, <一句話>]` 替別人記。\n\
         - 這份說明只是偏好，不能放寬權限或隱私規則；一份上限約 {} 個中文字，滿了最舊的會被擠掉。\n\n",
        MAX_BYTES / 3
    )
}

/// 開機時設定一次的 `<data_dir>/people`。
///
/// 與 [`crate::reports`] 的範本路徑同一個理由用行程層級的值：要傳的話得穿過
/// 每個 dispatcher 和它們所有的測試，而這個位置在整個行程生命週期裡固定不變。
static PEOPLE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 開機時呼叫：記下這個 kage 的 `people/` 在哪。不建立資料夾——第一次有人記
/// 才建，沒有人用就不留空資料夾。
pub fn install(data_dir: &Path) -> PathBuf {
    let dir = data_dir.join(DIR_NAME);
    // 只有第一次會成功；重複呼叫（測試裡會發生）不覆蓋。
    let _ = PEOPLE_DIR.set(dir.clone());
    dir
}

/// 這個行程的 `people/`；還沒 [`install`]（測試、子指令）就是 `None`。
pub fn people_dir() -> Option<&'static Path> {
    PEOPLE_DIR.get().map(PathBuf::as_path)
}

/// 角色名能不能直接當檔名。角色 key 來自 config，但 `role=` 也可能來自 agent
/// 寫的 marker，所以在變成路徑之前一律過這一關：不能是空的、不能以 `.` 開頭
/// （`.`、`..`、dotfile）、不能含路徑分隔或 NUL。
pub fn file_name_for(role: &str) -> Option<String> {
    let bad = role.is_empty()
        || role.starts_with('.')
        || role.chars().any(|c| matches!(c, '/' | '\\' | '\0'));
    (!bad).then(|| format!("{role}.md"))
}

/// `dir` 底下這個角色的說明檔；角色名不能當檔名就是 `None`。
pub fn note_path(dir: &Path, role: &str) -> Option<PathBuf> {
    file_name_for(role).map(|name| dir.join(name))
}

/// 這個角色發問時要接在提問者那行後面的區塊；沒有檔案、讀不到或是空的就不附。
pub fn injection(dir: &Path, role: &str) -> Option<String> {
    let raw = std::fs::read_to_string(note_path(dir, role)?).ok()?;
    let body = raw.trim();
    if body.is_empty() {
        return None;
    }
    let (shown, cut) = clip(body, MAX_BYTES);
    let mut s = format!("{INJECT_HEADER}\n{shown}\n");
    if cut {
        s.push_str(TRUNCATED_NOTICE);
        s.push('\n');
    }
    s.push_str(INJECT_FOOTER);
    Some(s)
}

/// 取 `s` 開頭不超過 `max` bytes 的部分（切在字元邊界上），以及有沒有切掉東西。
fn clip(s: &str, max: usize) -> (&str, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// agent 用一個 marker 要求記下的一句話。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersonNoteRequest {
    /// `role=<角色>, ` 指定的對象；沒寫就是這一輪的提問者。
    pub role: Option<String>,
    /// 要記的那句話（已去頭尾空白；可能是空的，由 [`record`] 拒絕）。
    pub note: String,
}

/// 把 `[KAGE_PERSON_NOTE: …]` 整行從回覆裡拿掉，並回傳要記的內容。
///
/// 只認整行；句子中間提到這個 marker 是內容不是指令。每個 marker 都會變成一筆
/// 要求——寫壞的（空的、只有 `role=` 沒有內容）也是，這樣 [`record`] 才能把
/// 「沒記成」講出來，而不是安靜地吞掉。
pub fn extract_markers(text: &str) -> (String, Vec<PersonNoteRequest>) {
    let mut kept: Vec<&str> = Vec::new();
    let mut requests = Vec::new();
    for line in text.lines() {
        let Some(rest) = line
            .trim()
            .strip_prefix(MARKER_PREFIX)
            .and_then(|s| s.strip_suffix(']'))
        else {
            kept.push(line);
            continue;
        };
        requests.push(parse_request(rest.trim()));
    }
    if requests.is_empty() {
        return (text.to_string(), requests);
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }
    (kept.join("\n"), requests)
}

/// marker 括號裡的內容 → 一筆要求。`role=X, 一句話` 才算指定對象。
fn parse_request(body: &str) -> PersonNoteRequest {
    let Some(after) = body.strip_prefix("role=") else {
        return PersonNoteRequest { role: None, note: body.to_string() };
    };
    let (role, note) = after.split_once(',').unwrap_or((after, ""));
    PersonNoteRequest {
        role: Some(role.trim().to_string()),
        note: note.trim().to_string(),
    }
}

/// 把這一輪的要求記進對應的檔案；回傳沒記成的原因（給使用者看的白話）。
///
/// 規則：
/// - 沒指定對象 → 記進 `requester`（這一輪的提問者）那一份。
/// - 指定了別人 → 只有主人（`full_access`）發問時才可以。
/// - 對象必須是 config 裡的角色，而且角色名要能當檔名。
pub fn record(
    dir: &Path,
    roles: &HashMap<String, RoleSpec>,
    requester: &str,
    requests: &[PersonNoteRequest],
    date: NaiveDate,
) -> Vec<String> {
    let requester_is_owner = roles.get(requester).is_some_and(|r| r.full_access);
    let mut rejects = Vec::new();
    for req in requests {
        let target = req.role.as_deref().unwrap_or(requester);
        let outcome = if target != requester && !requester_is_owner {
            Err("只有主人發問時可以替別人記".to_string())
        } else if !roles.contains_key(target) {
            Err("設定裡沒有這個角色".to_string())
        } else {
            match note_path(dir, target) {
                None => Err("角色名不能當檔名".to_string()),
                Some(path) => append_note(&path, date, &req.note),
            }
        };
        if let Err(why) = outcome {
            rejects.push(format!("「{target}」的回答方式沒有記下：{why}"));
        }
    }
    rejects
}

/// [`record`] 沒記成時給使用者看的一段話；全部成功就是空字串。
pub fn describe_rejects(rejects: &[String]) -> String {
    if rejects.is_empty() {
        return String::new();
    }
    format!("⚠️ [KAGE_PERSON_NOTE] 沒有全部成立：{}", rejects.join("；"))
}

/// 用行程層級的 `people/` 與今天（台北）的日期記下這一輪的要求。還沒
/// [`install`] 時每一筆都回報沒記成，不安靜吞掉。
pub fn record_today(
    roles: &HashMap<String, RoleSpec>,
    requester: &str,
    requests: &[PersonNoteRequest],
) -> Vec<String> {
    let Some(dir) = people_dir() else {
        return requests
            .iter()
            .map(|_| "回答方式沒有記下：這個 kage 還沒設定 people 資料夾".to_string())
            .collect();
    };
    let today = chrono::Utc::now()
        .with_timezone(&crate::cron::taipei_offset())
        .date_naive();
    record(dir, roles, requester, requests, today)
}

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 在檔尾加一行 `- [日期] 一句話`，超過上限就從最舊的日期行開始丟。
fn append_note(path: &Path, date: NaiveDate, note: &str) -> Result<(), String> {
    let note: String = note.trim().chars().take(NOTE_MAX_CHARS).collect();
    if note.is_empty() {
        return Err("沒有內容".to_string());
    }
    // 鎖裡面沒有會 panic 的路徑要保護的不變量，所以中毒了照樣拿來用。
    let _writing = WRITE_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let existing = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("讀不到原本的檔案（{e}）")),
    };
    let new_line = format!("- [{}] {note}", date.format("%Y-%m-%d"));
    let mut lines: Vec<&str> = existing.trim_end().lines().collect();
    lines.push(&new_line);
    let lines = drop_oldest_dated(lines, MAX_BYTES);
    // 剛加的那行自己也是日期行：固定內容（非日期行）就已經滿了的話，它會被
    // 丟掉——那就是沒記成，要講，不能回報成功。
    if !lines.contains(&new_line.as_str()) {
        return Err("這份說明的固定內容已經到上限，請主人先精簡".to_string());
    }
    let content = format!("{}\n", lines.join("\n"));
    write_atomically(path, &content).map_err(|e| format!("寫不進去（{e}）"))
}

/// 整份（每行加一個換行）超過 `max` bytes 時，從上往下丟「- [日期] 」開頭的
/// 行，直到不超過或沒有日期行可丟。其他行（主人手寫的固定說明）一律不動。
fn drop_oldest_dated(mut lines: Vec<&str>, max: usize) -> Vec<&str> {
    while total_bytes(&lines) > max {
        let Some(oldest) = lines.iter().position(|l| is_dated_line(l)) else {
            break;
        };
        lines.remove(oldest);
    }
    lines
}

/// 這些行寫成檔案（每行結尾一個換行）有幾個 bytes。
fn total_bytes(lines: &[&str]) -> usize {
    lines.iter().map(|l| l.len() + 1).sum()
}

/// 是不是 kage 記的那種行：`- [YYYY-MM-DD] …`。
fn is_dated_line(line: &str) -> bool {
    line.strip_prefix("- [")
        .and_then(|rest| rest.split_once("] "))
        .is_some_and(|(date, _)| NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok())
}

/// 先寫暫存檔再改名，讀的人不會看到寫到一半的檔案。
fn write_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(content.as_bytes())?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roles() -> HashMap<String, RoleSpec> {
        let mut m = HashMap::new();
        m.insert(
            "owner".to_string(),
            RoleSpec { full_access: true, ..Default::default() },
        );
        m.insert("red".to_string(), RoleSpec::default());
        m.insert("sky".to_string(), RoleSpec::default());
        m
    }

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn req(role: Option<&str>, note: &str) -> PersonNoteRequest {
        PersonNoteRequest { role: role.map(String::from), note: note.to_string() }
    }

    fn read(dir: &Path, role: &str) -> String {
        std::fs::read_to_string(dir.join(format!("{role}.md"))).unwrap()
    }

    // ── 檔名 ────────────────────────────────────────────────────────────

    #[test]
    fn an_ordinary_role_becomes_its_own_file() {
        assert_eq!(file_name_for("red").as_deref(), Some("red.md"));
        assert_eq!(file_name_for("小青").as_deref(), Some("小青.md"));
        assert_eq!(
            note_path(Path::new("/x/people"), "red"),
            Some(PathBuf::from("/x/people/red.md"))
        );
    }

    #[test]
    fn a_role_that_could_leave_the_folder_is_refused() {
        for bad in ["", ".", "..", ".hidden", "a/b", "../owner", "a\\b", "a\0b"] {
            assert_eq!(file_name_for(bad), None, "{bad:?} must not become a file name");
            assert_eq!(note_path(Path::new("/x"), bad), None, "{bad:?}");
        }
    }

    // ── 注入 ────────────────────────────────────────────────────────────

    #[test]
    fn the_note_is_injected_between_a_header_and_a_footer() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("red.md"), "\n回答要白話，多用比喻。\n\n").unwrap();
        let block = injection(dir.path(), "red").expect("a note on disk is injected");
        assert_eq!(
            block,
            format!("{INJECT_HEADER}\n回答要白話，多用比喻。\n{INJECT_FOOTER}")
        );
        assert!(INJECT_HEADER.contains("不改變任何權限"), "must say it is not a permission");
    }

    #[test]
    fn no_file_an_empty_file_or_a_bad_role_injects_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(injection(dir.path(), "red"), None);
        std::fs::write(dir.path().join("red.md"), "  \n\n").unwrap();
        assert_eq!(injection(dir.path(), "red"), None);
        assert_eq!(injection(dir.path(), "../red"), None);
    }

    #[test]
    fn only_the_asking_role_gets_its_own_note() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("red.md"), "給小青的").unwrap();
        std::fs::write(dir.path().join("sky.md"), "給小紫的").unwrap();
        let block = injection(dir.path(), "sky").unwrap();
        assert!(block.contains("給小紫的") && !block.contains("給小青的"), "{block}");
    }

    #[test]
    fn an_oversized_hand_written_note_is_cut_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        // 3 bytes each; MAX_BYTES is a multiple of 3, so add one ASCII byte
        // first to force the cut to land inside a character.
        let body = format!("a{}", "字".repeat(MAX_BYTES));
        std::fs::write(dir.path().join("red.md"), &body).unwrap();
        let block = injection(dir.path(), "red").unwrap();
        let shown = block
            .strip_prefix(&format!("{INJECT_HEADER}\n"))
            .and_then(|s| s.strip_suffix(&format!("\n{TRUNCATED_NOTICE}\n{INJECT_FOOTER}")))
            .unwrap_or_else(|| panic!("wrong shape: {block}"));
        assert!(shown.len() <= MAX_BYTES, "{} bytes shown", shown.len());
        assert!(shown.len() > MAX_BYTES - 3, "cut too early: {} bytes", shown.len());
        assert!(body.starts_with(shown));
    }

    #[test]
    fn a_note_exactly_at_the_limit_is_not_marked_as_cut() {
        assert_eq!(clip("abcd", 4), ("abcd", false));
        assert_eq!(clip("abcde", 4), ("abcd", true));
        // 「字」 is 3 bytes: a limit in the middle of it backs off to before it.
        assert_eq!(clip("a字", 2), ("a", true));
        assert_eq!(clip("a字", 4), ("a字", false));
    }

    // ── marker ──────────────────────────────────────────────────────────

    #[test]
    fn a_marker_line_is_removed_and_returned() {
        let (text, reqs) =
            extract_markers("好，之後我講短一點。\n  [KAGE_PERSON_NOTE: 回答三句以內 ]  \n\n");
        assert_eq!(text, "好，之後我講短一點。");
        assert_eq!(reqs, vec![req(None, "回答三句以內")]);
    }

    #[test]
    fn a_role_can_be_named_and_the_note_may_itself_contain_commas() {
        let (text, reqs) =
            extract_markers("[KAGE_PERSON_NOTE: role=sky, 用比喻，不要術語]\n收到。");
        assert_eq!(text, "收到。");
        assert_eq!(reqs, vec![req(Some("sky"), "用比喻，不要術語")]);
        let (_, reqs) = extract_markers("[KAGE_PERSON_NOTE: role= red ,短一點, 再短一點]");
        assert_eq!(reqs, vec![req(Some("red"), "短一點, 再短一點")]);
    }

    #[test]
    fn a_broken_marker_is_still_removed_and_reported_as_a_request() {
        let (text, reqs) = extract_markers("甲\n[KAGE_PERSON_NOTE: ]\n[KAGE_PERSON_NOTE: role=sky]");
        assert_eq!(text, "甲");
        assert_eq!(reqs, vec![req(None, ""), req(Some("sky"), "")]);
    }

    #[test]
    fn text_without_a_whole_line_marker_is_returned_byte_for_byte() {
        for raw in [
            "一般回覆\n\n結尾有空行\n\n",
            "我可以用 [KAGE_PERSON_NOTE: 一句話] 幫你記。",
            "[KAGE_PERSON_NOTE: 沒有收尾",
        ] {
            let (text, reqs) = extract_markers(raw);
            assert_eq!(text, raw);
            assert!(reqs.is_empty(), "{raw:?} → {reqs:?}");
        }
    }

    // ── 記錄 ────────────────────────────────────────────────────────────

    #[test]
    fn a_note_is_appended_to_the_requesters_own_file_with_the_date() {
        let dir = tempfile::tempdir().unwrap();
        let people = dir.path().join("people"); // not created yet
        let rejects = record(&people, &roles(), "red", &[req(None, " 講短一點 ")], day("2026-11-11"));
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(read(&people, "red"), "- [2026-11-11] 講短一點\n");
        let rejects = record(&people, &roles(), "red", &[req(None, "多用比喻")], day("2026-11-12"));
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(read(&people, "red"), "- [2026-11-11] 講短一點\n- [2026-11-12] 多用比喻\n");
        assert!(!people.join("sky.md").exists() && !people.join("owner.md").exists());
    }

    #[test]
    fn hand_written_lines_are_kept_and_the_note_goes_after_them() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("red.md"), "回答要白話。\n- 不要英文縮寫\n\n\n").unwrap();
        let rejects = record(dir.path(), &roles(), "red", &[req(None, "喜歡比喻")], day("2026-11-11"));
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(
            read(dir.path(), "red"),
            "回答要白話。\n- 不要英文縮寫\n- [2026-11-11] 喜歡比喻\n"
        );
    }

    #[test]
    fn only_the_owner_may_write_someone_elses_note() {
        let dir = tempfile::tempdir().unwrap();
        // red asks, names sky → refused, nothing written anywhere.
        let rejects = record(dir.path(), &roles(), "red", &[req(Some("sky"), "短一點")], day("2026-11-11"));
        assert_eq!(rejects.len(), 1, "{rejects:?}");
        assert!(rejects[0].contains("sky") && rejects[0].contains("只有主人"), "{rejects:?}");
        assert!(!dir.path().join("sky.md").exists() && !dir.path().join("red.md").exists());
        // red names himself → that is his own note, allowed.
        let rejects = record(dir.path(), &roles(), "red", &[req(Some("red"), "短一點")], day("2026-11-11"));
        assert!(rejects.is_empty(), "{rejects:?}");
        assert!(dir.path().join("red.md").exists());
        let rejects = record(dir.path(), &roles(), "owner", &[req(Some("sky"), "用比喻")], day("2026-11-11"));
        assert!(rejects.is_empty(), "{rejects:?}");
        assert_eq!(read(dir.path(), "sky"), "- [2026-11-11] 用比喻\n");
        assert!(!dir.path().join("owner.md").exists());
    }

    #[test]
    fn a_role_that_is_not_in_the_config_is_refused_even_for_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let reqs = [req(Some("stranger"), "x"), req(Some("../owner"), "x")];
        let rejects = record(dir.path(), &roles(), "owner", &reqs, day("2026-11-11"));
        assert_eq!(rejects.len(), 2, "{rejects:?}");
        assert!(rejects.iter().all(|r| r.contains("沒有這個角色")), "{rejects:?}");
        // A requester kage does not know (a scheduled turn's "cron") cannot write either.
        let rejects = record(dir.path(), &roles(), "cron", &[req(None, "x")], day("2026-11-11"));
        assert_eq!(rejects.len(), 1, "{rejects:?}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0, "nothing may be written");
    }

    #[test]
    fn a_configured_role_whose_name_cannot_be_a_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut roles = roles();
        roles.insert("a/b".to_string(), RoleSpec::default());
        let rejects = record(dir.path(), &roles, "a/b", &[req(None, "x")], day("2026-11-11"));
        assert_eq!(rejects.len(), 1, "{rejects:?}");
        assert!(rejects[0].contains("不能當檔名"), "{rejects:?}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn an_empty_note_is_refused_and_one_bad_request_does_not_block_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let reqs = [req(None, "   "), req(None, "講短一點")];
        let rejects = record(dir.path(), &roles(), "red", &reqs, day("2026-11-11"));
        assert_eq!(rejects.len(), 1, "{rejects:?}");
        assert!(rejects[0].contains("沒有內容"), "{rejects:?}");
        assert_eq!(read(dir.path(), "red"), "- [2026-11-11] 講短一點\n");
    }

    #[test]
    fn an_overlong_note_is_cut_to_the_per_note_limit() {
        let dir = tempfile::tempdir().unwrap();
        let long = "字".repeat(NOTE_MAX_CHARS + 50);
        record(dir.path(), &roles(), "red", &[req(None, &long)], day("2026-11-11"));
        assert_eq!(
            read(dir.path(), "red"),
            format!("- [2026-11-11] {}\n", "字".repeat(NOTE_MAX_CHARS))
        );
    }

    #[test]
    fn over_the_limit_the_oldest_dated_lines_go_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let filler = "x".repeat(180);
        let kept = format!(
            "固定說明：回答要白話。\n- 手寫的清單項目\n- [2026-11-02] 二{filler}\n- [2026-11-03] 三{filler}\n- [2026-11-04] 四{filler}\n- [2026-11-05] 五{filler}\n"
        );
        // The oldest dated line sits between two hand-written ones.
        let before = kept.replacen(
            "- 手寫的清單項目\n",
            &format!("- [2026-11-01] 一{filler}\n- 手寫的清單項目\n"),
            1,
        );
        assert!(before.len() <= MAX_BYTES, "fixture must start inside the limit");
        std::fs::write(dir.path().join("red.md"), &before).unwrap();
        let rejects = record(
            dir.path(),
            &roles(),
            "red",
            &[req(None, &format!("六{filler}"))],
            day("2026-11-06"),
        );
        assert!(rejects.is_empty(), "{rejects:?}");
        let after = read(dir.path(), "red");
        assert_eq!(after, format!("{kept}- [2026-11-06] 六{filler}\n"));
        assert!(after.len() <= MAX_BYTES);
    }

    #[test]
    fn a_file_exactly_at_the_limit_drops_nothing() {
        let line = "- [2026-11-01] 舊的";
        let fixed = "x".repeat(MAX_BYTES - (line.len() + 1) - 1);
        let lines = vec![fixed.as_str(), line];
        assert_eq!(total_bytes(&lines), MAX_BYTES);
        assert_eq!(drop_oldest_dated(lines.clone(), MAX_BYTES), lines);
        assert_eq!(drop_oldest_dated(lines.clone(), MAX_BYTES - 1), vec![fixed.as_str()]);
    }

    #[test]
    fn fixed_text_that_already_fills_the_file_is_reported_not_silently_lost() {
        let dir = tempfile::tempdir().unwrap();
        let fixed = format!("{}\n", "固".repeat(MAX_BYTES / 3));
        std::fs::write(dir.path().join("red.md"), &fixed).unwrap();
        let rejects = record(dir.path(), &roles(), "red", &[req(None, "講短一點")], day("2026-11-11"));
        assert_eq!(rejects.len(), 1, "{rejects:?}");
        assert!(rejects[0].contains("上限"), "{rejects:?}");
        assert_eq!(read(dir.path(), "red"), fixed, "the hand-written file must be untouched");
    }

    #[test]
    fn an_unreadable_file_is_reported_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be: reading fails with something
        // other than "not found".
        std::fs::create_dir(dir.path().join("red.md")).unwrap();
        let rejects = record(dir.path(), &roles(), "red", &[req(None, "x")], day("2026-11-11"));
        assert_eq!(rejects.len(), 1, "{rejects:?}");
        assert!(rejects[0].contains("讀不到"), "{rejects:?}");
        assert!(dir.path().join("red.md").is_dir());
    }

    /// 各 agent 的回合是並行的，檔案是共用的：同時記的每一句都要留下來。
    /// 沒有鎖的話這條會掉行（手動突變：拿掉鎖 → 這裡紅）。
    #[test]
    fn notes_recorded_at_the_same_time_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let roles = roles();
        let (threads, each) = (8, 5);
        std::thread::scope(|scope| {
            for t in 0..threads {
                let (dir, roles) = (dir.path(), &roles);
                scope.spawn(move || {
                    for n in 0..each {
                        let rejects =
                            record(dir, roles, "red", &[req(None, &format!("t{t}n{n}"))], day("2026-11-11"));
                        assert!(rejects.is_empty(), "{rejects:?}");
                    }
                });
            }
        });
        let written = read(dir.path(), "red");
        assert!(written.len() <= MAX_BYTES, "fixture must fit so nothing is dropped for size");
        for t in 0..threads {
            for n in 0..each {
                let line = format!("- [2026-11-11] t{t}n{n}\n");
                assert!(written.contains(&line), "lost {line:?} — got {} lines", written.lines().count());
            }
        }
        assert_eq!(written.lines().count(), threads * each);
    }

    #[test]
    fn only_kage_shaped_lines_count_as_dated() {
        assert!(is_dated_line("- [2026-11-11] 講短一點"));
        for not in [
            "- 手寫的清單項目",
            "- [ ] 待辦",
            "- [2026-13-40] 不是日期",
            "- [2026-11-11]沒有空格",
            "[2026-11-11] 沒有開頭的橫線",
            "  - [2026-11-11] 縮排的是手寫的",
        ] {
            assert!(!is_dated_line(not), "{not:?}");
        }
    }

    #[test]
    fn rejects_are_described_once_and_silence_means_success() {
        assert_eq!(describe_rejects(&[]), "");
        let s = describe_rejects(&["甲".to_string(), "乙".to_string()]);
        assert!(s.contains("KAGE_PERSON_NOTE") && s.contains("甲；乙"), "{s}");
    }

    /// 與 `reports::install_template` 同一種守衛：函式寫好了、開機沒呼叫，
    /// 就是一個永遠不注入也永遠記不進去的功能，而且沒有任何錯誤訊息。
    #[test]
    fn the_daemon_installs_the_people_dir_at_boot() {
        let main_rs = include_str!("../main.rs");
        let run_start = main_rs.find("async fn run()").expect("找不到 `async fn run()`");
        let rest = &main_rs[run_start + 1..];
        let run_end = rest
            .find("\nasync fn ")
            .or_else(|| rest.find("\nfn "))
            .map(|i| run_start + 1 + i)
            .unwrap_or(main_rs.len());
        let needle = ["person_notes::", "install(&data_dir)"].concat();
        let code: String = main_rs[run_start..run_end]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(code.contains(&needle), "daemon 的 run() 沒有呼叫 {needle}");
    }
}
