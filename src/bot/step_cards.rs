//! Step cards: a prepared run of messages shown one at a time.
//!
//! An agent writes the steps into a YAML file in its own repository and puts
//! `[KAGE_STEPS: file=<relative path>]` alone on a line of its reply. kage
//! checks the file, keeps its own copy of the content, and posts step 1 with
//! buttons. Pressing "done" (or "skip") makes kage post the next step by
//! itself: the text was written in advance, so no model is called. Only the
//! "question" button, and a `finish_prompt` after the last step, hand
//! anything to the agent — as a message from the person who pressed, through
//! the ordinary message path and its permission checks.
//!
//! What a button can do is fixed here, not in the file: post text from the
//! copy kage kept, or hand text to the topic's agent as the presser. The file
//! is writable by the agent, so it maps to nothing stronger than that.
//!
//! The decisions are pure functions over a list so they can be tested without
//! Telegram; one process-wide store wraps them and persists every change, so
//! a card on screen keeps working after a restart.

use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// The marker's name, without brackets.
pub const MARKER: &str = "KAGE_STEPS";

/// Fewest and most steps a card may have. One step is a plain message; past
/// thirty nobody follows along.
pub const MIN_STEPS: usize = 2;
pub const MAX_STEPS: usize = 30;
/// Longest title, in characters.
pub const MAX_TITLE_CHARS: usize = 40;
/// Longest step text, `finish` and `finish_prompt`, in characters. A step and
/// its header stay well inside one Telegram message.
pub const MAX_STEP_CHARS: usize = 1500;
/// Longest button label, in characters.
pub const MAX_LABEL_CHARS: usize = 20;
/// Largest file read at all.
pub const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Most cards one agent may have in progress at a time.
pub const MAX_ACTIVE_PER_AGENT: usize = 3;
/// A card nobody has pressed for this long is stopped, so a forgotten card
/// does not hold one of the agent's places for ever.
pub const IDLE_STOP: Duration = Duration::days(7);
/// How long an ended card is remembered, so a press on an old message is
/// answered "already ended" and not "unknown".
pub const ENDED_KEEP: Duration = Duration::days(7);
/// How long an ended card stays on the agent's per-turn status line.
pub const ENDED_SHOWN: Duration = Duration::hours(12);
/// How long a checked card waits for its reply to go out before it is
/// dropped unposted.
pub const QUEUED_KEEP: Duration = Duration::hours(1);
/// Longest card id, in bytes. With it the button data stays far below
/// Telegram's 64 bytes (see [`Callback::to_data`]).
pub const MAX_ID_LEN: usize = 16;
/// A second "question" press on the same step this soon after the first is a
/// double tap, not a second question.
pub const ASK_AGAIN_AFTER: Duration = Duration::seconds(30);
/// Presses kept per card.
const MAX_PRESSES_KEPT: usize = 200;

const DEFAULT_DONE: &str = "✅ 做好了";
const DEFAULT_ASK: &str = "🙋 有問題";
const DEFAULT_STOP: &str = "⏹ 先停";

/// Appended to a reply when the marker shows up in a turn that cannot post a
/// card (a scheduled turn, a hand-off, a review follow-up).
pub const NOT_STARTED_NOTICE: &str =
    "（⚠ 步驟卡沒能開始：這種回合不能發卡。要發的話，請在 agent 的話題裡直接說一次）";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFile {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    steps: Vec<RawStep>,
    #[serde(default)]
    done: Option<String>,
    #[serde(default)]
    ask: Option<String>,
    #[serde(default)]
    stop: Option<String>,
    #[serde(default)]
    skip: Option<String>,
    #[serde(default)]
    finish: Option<String>,
    #[serde(default)]
    finish_prompt: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStep {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    done: Option<String>,
}

/// One step as kage keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub text: String,
    /// This step's own wording for the "done" button.
    #[serde(default)]
    pub done: Option<String>,
}

/// A checked steps file: everything a card will ever show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Script {
    pub title: String,
    pub steps: Vec<Step>,
    pub done: String,
    pub ask: String,
    pub stop: String,
    /// Label of the skip button; absent = no such button.
    #[serde(default)]
    pub skip: Option<String>,
    /// Posted after the last step. No model.
    #[serde(default)]
    pub finish: Option<String>,
    /// Handed to the agent after the last step, as the person who pressed.
    #[serde(default)]
    pub finish_prompt: Option<String>,
}

impl Script {
    /// Every piece of text the card can put in the room or hand to an agent,
    /// one per line — what a check on the card's content reads.
    pub fn all_text(&self) -> String {
        let mut parts: Vec<&str> = vec![&self.title, &self.done, &self.ask, &self.stop];
        parts.extend(self.skip.as_deref());
        for step in &self.steps {
            parts.push(&step.text);
            parts.extend(step.done.as_deref());
        }
        parts.extend(self.finish.as_deref());
        parts.extend(self.finish_prompt.as_deref());
        parts.join("\n")
    }
}

fn label(field: &str, value: Option<&String>, default: Option<&str>) -> Result<Option<String>, String> {
    match value.map(|v| v.trim()) {
        None => Ok(default.map(str::to_string)),
        Some("") => Err(format!("{field} 是空的——不要這顆按鈕的字樣就整行拿掉")),
        Some(v) if v.chars().count() > MAX_LABEL_CHARS => {
            Err(format!("{field} 超過 {MAX_LABEL_CHARS} 字，按鈕放不下"))
        }
        Some(v) => Ok(Some(v.to_string())),
    }
}

fn long_text(field: &str, value: Option<&String>) -> Result<Option<String>, String> {
    match value.map(|v| v.trim()) {
        None => Ok(None),
        Some("") => Err(format!("{field} 是空的——不需要就整行拿掉")),
        Some(v) if v.chars().count() > MAX_STEP_CHARS => {
            Err(format!("{field} 有 {} 字，超過上限 {MAX_STEP_CHARS}", v.chars().count()))
        }
        Some(v) => Ok(Some(v.to_string())),
    }
}

/// Parse and check the text of a steps file. Every error says which field is
/// wrong and what is allowed, so the agent that wrote it can fix it.
pub fn parse_script(raw: &str) -> Result<Script, String> {
    let parsed: RawFile = serde_yaml::from_str(raw).map_err(|e| format!("{YAML_FAILED}：{e}"))?;
    let title = parsed.title.as_deref().map(str::trim).unwrap_or("");
    if title.is_empty() {
        return Err("缺 title（卡片標題）".into());
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(format!("title 超過 {MAX_TITLE_CHARS} 字"));
    }
    let count = parsed.steps.len();
    if !(MIN_STEPS..=MAX_STEPS).contains(&count) {
        return Err(format!(
            "steps 要有 {MIN_STEPS} 到 {MAX_STEPS} 步，現在是 {count} 步"
        ));
    }
    let mut steps = Vec::with_capacity(count);
    for (i, s) in parsed.steps.iter().enumerate() {
        let pos = i + 1;
        let Some(text) = long_text(&format!("第 {pos} 步的 text"), s.text.as_ref())? else {
            return Err(format!("第 {pos} 步缺 text"));
        };
        let done = label(&format!("第 {pos} 步的 done"), s.done.as_ref(), None)?;
        steps.push(Step { text, done });
    }
    Ok(Script {
        title: title.to_string(),
        steps,
        done: label("done", parsed.done.as_ref(), Some(DEFAULT_DONE))?.unwrap_or_default(),
        ask: label("ask", parsed.ask.as_ref(), Some(DEFAULT_ASK))?.unwrap_or_default(),
        stop: label("stop", parsed.stop.as_ref(), Some(DEFAULT_STOP))?.unwrap_or_default(),
        skip: label("skip", parsed.skip.as_ref(), None)?,
        finish: long_text("finish", parsed.finish.as_ref())?,
        finish_prompt: long_text("finish_prompt", parsed.finish_prompt.as_ref())?,
    })
}

/// Where `rel` points inside `repo`. Refuses an absolute path, any `..`, and
/// a link that leads outside the repository.
///
/// The reasons name no path: they are shown in the room, where a path into
/// the agent's repo would get that file attached to the reply.
pub fn resolve_in_repo(repo: &Path, rel: &str) -> Result<PathBuf, String> {
    let rel = rel.trim();
    if rel.is_empty() {
        return Err("file= 後面沒有路徑".into());
    }
    let path = Path::new(rel);
    if path.is_absolute()
        || path.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err("路徑不行：要寫你自己 repo 內的相對路徑，不能用絕對路徑或 ..".into());
    }
    let root = repo.canonicalize().map_err(|e| format!("讀不到 agent 的 repo：{e}"))?;
    let full = root.join(path).canonicalize().map_err(|_| "找不到檔案（路徑從你 repo 的根目錄算起）".to_string())?;
    if !full.starts_with(&root) {
        return Err("路徑連到 repo 外面了".into());
    }
    if !full.is_file() {
        return Err("那個路徑不是檔案".into());
    }
    Ok(full)
}

/// Read and check the steps file `rel` in `repo`.
pub fn load_script(repo: &Path, rel: &str) -> Result<Script, String> {
    let full = resolve_in_repo(repo, rel)?;
    let size = std::fs::metadata(&full).map(|m| m.len()).map_err(|e| format!("讀不到檔案：{e}"))?;
    if size > MAX_FILE_BYTES {
        return Err(format!("檔案太大（{size} 位元組，上限 {MAX_FILE_BYTES}）"));
    }
    let raw = std::fs::read_to_string(&full).map_err(|e| format!("讀不到檔案：{e}"))?;
    parse_script(&raw)
}

/// Pull `[KAGE_STEPS: file=…]` lines out of a reply: cleaned text, the file
/// asked for, and the reasons for any refused. Whole lines only; a mention in
/// the middle of a sentence is left alone. Text without the marker comes back
/// untouched.
pub fn extract_markers(text: &str) -> (String, Vec<String>, Vec<String>) {
    let open = format!("[{MARKER}");
    if !text.contains(&open) {
        return (text.to_string(), Vec::new(), Vec::new());
    }
    let mut cleaned: Vec<&str> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut rejects = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        let is_marker = t.ends_with(']')
            && t.strip_prefix(open.as_str())
                .is_some_and(|rest| rest.starts_with(':') || rest.starts_with(']'));
        if !is_marker {
            cleaned.push(line);
            continue;
        }
        let inner = t[open.len()..t.len() - 1].trim_start_matches(':').trim();
        match inner.strip_prefix("file=").map(str::trim) {
            None | Some("") => {
                rejects.push(format!("要寫成 [{MARKER}: file=你 repo 內的相對路徑]"));
            }
            // Only the extra one is refused: the first card is fine as written,
            // and dropping it too would lose what the reply meant to start.
            Some(_) if !files.is_empty() => rejects.push("一則回覆最多開一張".to_string()),
            Some(path) => files.push(path.to_string()),
        }
    }
    if files.is_empty() && rejects.is_empty() {
        return (text.to_string(), files, rejects);
    }
    while cleaned.last().is_some_and(|l| l.trim().is_empty()) {
        cleaned.pop();
    }
    (cleaned.join("\n"), files, rejects)
}

/// Where a card stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    /// Checked and kept; step 1 goes out under the reply that asked for it.
    Queued,
    /// Showing this step (0-based).
    Active { step: usize },
    Finished,
    Stopped,
}

/// The four buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    Done,
    Skip,
    Ask,
    Stop,
}

impl Action {
    fn code(self) -> char {
        match self {
            Self::Done => 'd',
            Self::Skip => 'k',
            Self::Ask => 'a',
            Self::Stop => 's',
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "d" => Some(Self::Done),
            "k" => Some(Self::Skip),
            "a" => Some(Self::Ask),
            "s" => Some(Self::Stop),
            _ => None,
        }
    }
}

/// One press, as recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Press {
    pub at: DateTime<Utc>,
    /// Display name of the person who pressed.
    pub by: String,
    #[serde(default)]
    pub user_id: Option<i64>,
    /// The step it was pressed on (0-based).
    pub step: usize,
    pub action: Action,
}

/// One card: the content kage kept when it started, and where it stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Card {
    pub id: String,
    /// The agent that started it.
    pub agent: String,
    /// The file it was read from, as the agent wrote it. For the record only:
    /// nothing is read from it again.
    pub source: String,
    pub script: Script,
    pub created_at: DateTime<Utc>,
    pub state: State,
    #[serde(default)]
    pub presses: Vec<Press>,
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
    /// Why it ended, when that was not a press.
    #[serde(default)]
    pub note: Option<String>,
    /// Posting step 1 reported a failure, so it may or may not be on screen.
    /// Cleared by the first press, which proves it is.
    #[serde(default)]
    pub start_unsure: bool,
}

impl Card {
    fn total(&self) -> usize {
        self.script.steps.len()
    }

    fn label_of(&self, step: usize, action: Action) -> Option<String> {
        match action {
            Action::Done => Some(
                self.script.steps.get(step).and_then(|s| s.done.clone()).unwrap_or_else(|| self.script.done.clone()),
            ),
            Action::Skip => self.script.skip.clone(),
            Action::Ask => Some(self.script.ask.clone()),
            Action::Stop => Some(self.script.stop.clone()),
        }
    }

    fn last_activity(&self) -> DateTime<Utc> {
        self.presses.last().map_or(self.created_at, |p| p.at)
    }
}

/// A step ready to post: its text and its rows of `(label, button data)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepMessage {
    pub text: String,
    pub rows: Vec<Vec<(String, String)>>,
}

fn step_text(card: &Card, step: usize) -> String {
    format!(
        "📋 {}（{}／{}）\n\n{}",
        card.script.title,
        step + 1,
        card.total(),
        card.script.steps[step].text
    )
}

/// The message for `step` of `card`. "Done" and "skip" share the first row,
/// "question" and "stop" the second.
pub fn step_message(card: &Card, step: usize) -> StepMessage {
    let data = |action| Callback { id: card.id.clone(), step, action }.to_data();
    let button = |action| card.label_of(step, action).map(|l| (l, data(action)));
    let first: Vec<(String, String)> = [button(Action::Done), button(Action::Skip)].into_iter().flatten().collect();
    let second: Vec<(String, String)> = [button(Action::Ask), button(Action::Stop)].into_iter().flatten().collect();
    StepMessage { text: step_text(card, step), rows: vec![first, second] }
}

/// A button's data: card id, step, action. Nothing else rides on a button, so
/// what a press does is decided from the copy kage kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Callback {
    pub id: String,
    pub step: usize,
    pub action: Action,
}

impl Callback {
    /// Wire form `sc:<id>:<step>:<action>`.
    pub fn to_data(&self) -> String {
        format!("sc:{}:{}:{}", self.id, self.step, self.action.code())
    }

    /// Parse a button's data; anything else is `None`.
    pub fn from_data(data: &str) -> Option<Self> {
        let mut parts = data.strip_prefix("sc:")?.split(':');
        let id = parts.next().filter(|s| !s.is_empty() && s.len() <= MAX_ID_LEN)?;
        let step: usize = parts.next()?.parse().ok()?;
        let action = Action::from_code(parts.next()?)?;
        if parts.next().is_some() || step >= MAX_STEPS {
            return None;
        }
        Some(Self { id: id.to_string(), step, action })
    }
}

/// Why a press changed nothing. Each is answered with a small notice to the
/// presser only; nothing is posted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NotFound,
    /// The card finished or was stopped.
    Ended,
    /// The card has moved past (or not reached) the step this button is on.
    NotThisStep,
    /// The card has no such button.
    NoSuchButton,
    /// The question on this step was handed over a moment ago.
    AskedJustNow,
    /// The press could not be written down, so it was not carried out.
    NotSaved,
}

impl Refusal {
    pub fn toast(&self) -> &'static str {
        match self {
            Self::NotFound => "找不到這張步驟卡（可能太久以前了）",
            Self::Ended => "這張步驟卡已經結束了",
            Self::NotThisStep => "這一步已經處理過了，看最新的那一則",
            Self::NoSuchButton => "這張卡沒有這顆按鈕",
            Self::AskedJustNow => "剛剛已經交給 agent 了，等它回答",
            Self::NotSaved => "進度存不起來，這次沒有算；請再按一次",
        }
    }
}

/// Everything a press leads to. The click handler carries this out and adds
/// nothing of its own, so what a button can do is decided — and tested — here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The small notice shown to the presser.
    pub toast: &'static str,
    /// New text for the pressed message, whose buttons come off. `None`
    /// leaves the message and its buttons as they are.
    pub close_pressed: Option<String>,
    /// The next step, posted with its buttons.
    pub post_step: Option<StepMessage>,
    /// Text posted as it is (the card's `finish`).
    pub say: Option<String>,
    /// Text handed to the topic's agent as the presser. The only thing here
    /// that reaches a model.
    pub hand_over: Option<String>,
    /// The state before and after this press, for [`restore_in`] when the
    /// next step could not be posted.
    pub before: State,
    pub after: State,
    /// This press as recorded, so taking it back takes back this one.
    pub press: Press,
}

fn clock(at: DateTime<Utc>, fmt: &str) -> String {
    at.with_timezone(&crate::cron::taipei_offset()).format(fmt).to_string()
}

/// Apply a press on `step` of card `id`. A press on a step the card is not
/// showing, or on an ended card, changes nothing.
///
/// The idle limit is not checked here: a card is stopped for idleness when
/// its agent next runs or starts another card, and a press that arrives
/// before then is somebody using it, so it carries on.
pub fn press_in(
    list: &mut [Card],
    id: &str,
    step: usize,
    action: Action,
    by: &str,
    user_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Outcome, Refusal> {
    let card = list.iter_mut().find(|c| c.id == id).ok_or(Refusal::NotFound)?;
    let before = card.state;
    match before {
        State::Finished | State::Stopped => return Err(Refusal::Ended),
        State::Queued => return Err(Refusal::NotThisStep),
        State::Active { step: showing } if showing != step => return Err(Refusal::NotThisStep),
        State::Active { .. } => {}
    }
    let Some(pressed_label) = card.label_of(step, action) else {
        return Err(Refusal::NoSuchButton);
    };
    let asked_just_now = card.presses.last().is_some_and(|p| {
        p.action == Action::Ask && p.step == step && now - p.at < ASK_AGAIN_AFTER
    });
    if action == Action::Ask && asked_just_now {
        return Err(Refusal::AskedJustNow);
    }
    let total = card.total();
    let press = Press { at: now, by: by.to_string(), user_id, step, action };
    card.presses.push(press.clone());
    if card.start_unsure {
        card.start_unsure = false;
        card.note = None;
    }
    if card.presses.len() > MAX_PRESSES_KEPT {
        let extra = card.presses.len() - MAX_PRESSES_KEPT;
        card.presses.drain(..extra);
    }
    let closed = |tail: &str| {
        format!("{}\n\n— {pressed_label} · {by} {}{tail}", step_text(card, step), clock(now, "%H:%M"))
    };
    let mut out =
        Outcome { toast: "", close_pressed: None, post_step: None, say: None, hand_over: None, before, after: before, press };
    match action {
        Action::Ask => {
            out.toast = "已交給 agent，問完可以繼續按";
            out.hand_over = Some(format!(
                "🙋 步驟卡「{}」第 {}／{} 步，按了「{pressed_label}」。這一步的內容：\n{}",
                card.script.title,
                step + 1,
                total,
                card.script.steps[step].text
            ));
        }
        Action::Stop => {
            out.toast = "已停止";
            out.close_pressed = Some(closed(&format!("（停在第 {}／{total} 步）", step + 1)));
            card.state = State::Stopped;
            card.ended_at = Some(now);
        }
        Action::Done | Action::Skip if step + 1 < total => {
            out.toast = "下一步";
            out.close_pressed = Some(closed(""));
            card.state = State::Active { step: step + 1 };
            out.post_step = Some(step_message(card, step + 1));
        }
        Action::Done | Action::Skip => {
            // "Skip" also moves on, so the end of a card is not proof every
            // step was done: the steps that were skipped are named, to the
            // room and to the agent.
            let skipped: Vec<String> = card
                .presses
                .iter()
                .filter(|p| p.action == Action::Skip)
                .map(|p| (p.step + 1).to_string())
                .collect();
            let skipped = if skipped.is_empty() {
                String::new()
            } else {
                format!("；第 {} 步按的是「跳過」", skipped.join("、"))
            };
            out.toast = "最後一步了";
            out.close_pressed = Some(closed(&format!("（{total} 步都按完了{skipped}）")));
            out.say = card.script.finish.clone();
            out.hand_over = card.script.finish_prompt.as_ref().map(|prompt| {
                format!("📋 步驟卡「{}」{total} 步都按完了{skipped}。\n{prompt}", card.script.title)
            });
            card.state = State::Finished;
            card.ended_at = Some(now);
        }
    }
    out.after = card.state;
    Ok(out)
}

/// Take a press back: the next step could not be posted, or the question
/// did not reach the agent, so the pressed message (buttons still on it)
/// stays the one to press. Only while that press is still the last thing
/// that happened to the card — when a send fails late, after the step did
/// appear and somebody pressed there, the card keeps its newer place and
/// every press on it.
pub fn restore_in(list: &mut [Card], id: &str, outcome: &Outcome) {
    let untouched_since = |c: &Card| c.state == outcome.after && c.presses.last() == Some(&outcome.press);
    if let Some(card) = list.iter_mut().find(|c| c.id == id && untouched_since(c)) {
        card.state = outcome.before;
        card.ended_at = None;
        card.presses.pop();
    }
}

fn new_id(now: DateTime<Utc>) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("{:x}{:02x}", now.timestamp_millis(), SEQ.fetch_add(1, Ordering::Relaxed) % 256)
}

/// Stop cards nobody has pressed for [`IDLE_STOP`], and forget cards that
/// ended more than [`ENDED_KEEP`] ago. Returns whether anything changed.
fn sweep_in(list: &mut Vec<Card>, now: DateTime<Utc>) -> bool {
    let mut changed = false;
    for card in list.iter_mut() {
        if matches!(card.state, State::Active { .. }) && now - card.last_activity() >= IDLE_STOP {
            card.state = State::Stopped;
            card.ended_at = Some(now);
            card.note = Some(format!("{} 天沒有人按，自動停止", IDLE_STOP.num_days()));
            changed = true;
        }
        // Step 1 may never have appeared: with no press in this long, it
        // did not, and the card stops holding one of the agent's places.
        if card.start_unsure && matches!(card.state, State::Active { .. }) && now - card.created_at >= QUEUED_KEEP {
            card.state = State::Stopped;
            card.ended_at = Some(now);
            card.note = Some("第 1 步沒能貼到話題".to_string());
            changed = true;
        }
    }
    let before = list.len();
    list.retain(|c| c.ended_at.is_none_or(|t| now - t < ENDED_KEEP));
    // A card still waiting after this long belongs to a reply that never
    // went out.
    list.retain(|c| !(c.state == State::Queued && now - c.created_at >= QUEUED_KEEP));
    changed || list.len() != before
}

/// Keep a checked script as a new card of `agent`, waiting to be posted
/// under the reply that asked for it. Refused when the agent already has
/// [`MAX_ACTIVE_PER_AGENT`] in progress.
pub fn queue_in(
    list: &mut Vec<Card>,
    agent: &str,
    source: &str,
    script: Script,
    now: DateTime<Utc>,
) -> Result<Card, String> {
    sweep_in(list, now);
    // A waiting card is about to be posted, so it holds a place too: two
    // replies finishing together cannot both take the last one.
    let active = list
        .iter()
        .filter(|c| c.agent == agent && matches!(c.state, State::Active { .. } | State::Queued))
        .count();
    if active >= MAX_ACTIVE_PER_AGENT {
        return Err(format!(
            "已經有 {MAX_ACTIVE_PER_AGENT} 張步驟卡在進行中，先完成或按「先停」再開新的"
        ));
    }
    let card = Card {
        id: new_id(now),
        agent: agent.to_string(),
        source: source.to_string(),
        script,
        created_at: now,
        state: State::Queued,
        presses: Vec::new(),
        ended_at: None,
        note: None,
        start_unsure: false,
    };
    list.push(card.clone());
    Ok(card)
}

/// Start the waiting cards with these ids: each becomes active on step 1 and
/// comes back with the message to post. A card starts once.
pub fn take_queued_in(list: &mut [Card], ids: &[String]) -> Vec<(Card, StepMessage)> {
    let mut out = Vec::new();
    for card in list.iter_mut().filter(|c| c.state == State::Queued && ids.contains(&c.id)) {
        card.state = State::Active { step: 0 };
        out.push((card.clone(), step_message(card, 0)));
    }
    out
}

/// Posting a card's first step reported a failure. A send that times out
/// may still have arrived, so the card stays pressable: a press proves the
/// step is on screen and the card carries on. With no press within
/// [`QUEUED_KEEP`] it is stopped, and until then the agent is told.
pub fn fail_start_in(list: &mut [Card], id: &str) {
    if let Some(card) = list.iter_mut().find(|c| c.id == id && c.presses.is_empty()) {
        card.start_unsure = true;
        card.note = Some("第 1 步送出時回報失敗，可能沒貼到話題；沒有人按的話 1 小時後自動收掉，可以重發一張".to_string());
    }
}

/// The agent's cards for the top of its next turn, one line each: progress,
/// the last press, and whether it finished or stopped. Cards in progress, and
/// cards that ended within [`ENDED_SHOWN`]. Empty when there are none.
pub fn status_lines_in(list: &[Card], agent: &str, now: DateTime<Utc>) -> String {
    let mut lines = Vec::new();
    for card in list.iter().filter(|c| c.agent == agent) {
        let total = card.total();
        let progress = match card.state {
            State::Queued => continue,
            State::Active { step } => format!("進行中，第 {}／{total} 步", step + 1),
            State::Finished if card.ended_at.is_some_and(|t| now - t < ENDED_SHOWN) => {
                let skipped = card.presses.iter().filter(|p| p.action == Action::Skip).count();
                match skipped {
                    0 => format!("{total} 步都按完了"),
                    n => format!("{total} 步都按完了（其中 {n} 步按「跳過」）"),
                }
            }
            State::Stopped if card.ended_at.is_some_and(|t| now - t < ENDED_SHOWN) => {
                // The step it was showing: one past the last step done or skipped.
                let at = match card.presses.last() {
                    Some(p) if matches!(p.action, Action::Done | Action::Skip) => p.step + 1,
                    Some(p) => p.step,
                    None => 0,
                };
                format!("已停止，停在第 {}／{total} 步", at.min(total - 1) + 1)
            }
            State::Finished | State::Stopped => continue,
        };
        let last = match card.presses.last() {
            Some(p) => format!(
                "最後：{} {} 在第 {} 步按「{}」",
                p.by,
                clock(p.at, "%m/%d %H:%M"),
                p.step + 1,
                card.label_of(p.step, p.action).unwrap_or_default()
            ),
            None => "還沒有人按".to_string(),
        };
        let note = card.note.as_deref().map(|n| format!("（{n}）")).unwrap_or_default();
        lines.push(format!("- 「{}」{progress}；{last}{note}", card.script.title));
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("【你發的步驟卡（kage 記錄，每張一行）】\n{}\n", lines.join("\n"))
}

/// The note left for the agent's next turn when a card could not start.
pub fn failure_notice(file: &str, reason: &str) -> String {
    format!("步驟卡沒能開始（{file}）：{reason}。改好檔案後，再寫一次 [{MARKER}: file=…]。")
}

/// The note left for the agent's next turn when its marker was written wrong.
pub fn marker_notice(reason: &str) -> String {
    format!("步驟卡標記沒有照做：{reason}。")
}

/// What every agent is told about step cards in the shared rules. Short on
/// purpose: it rides in every agent's fixed context; the file format is in
/// the built-in guide.
pub fn capability_instructions() -> String {
    format!(
        "== 步驟卡（[{MARKER}]）==\n\
         要某個人照順序動手做三步以上（錄影、設定、安裝、逐項檢查）時，不要一次全貼，也不要每一步等他回話：\
         把每一步寫進你自己 repo 裡的一個 YAML 檔，在回覆裡單獨一行寫\n\
         `[{MARKER}: file=<你 repo 內的相對路徑>]`\n\
         kage 會貼出第 1 步並附按鈕；對方按「做好了」，kage 就自己貼下一步，不會叫醒你。\
         對方按「有問題」才會把那一步交給你回答；誰按了什麼會寫在你下一輪開頭。\
         檔案格式、上限與按鈕的行為在內建導覽 kage-guide 的「agent 可以準備的檔」。\
         只有有人當場在問、回覆貼在你自己話題的回合才能發；要跟對方說「按按鈕就會出下一步」。\n\n"
    )
}

/// The file formats an agent may prepare, for the built-in guide: the steps
/// file and the quick menu. Numbers come from the constants the checks use.
pub fn guide_section() -> String {
    format!(
        "## agent 可以準備的檔\n\n\
         這兩種檔都放在 agent 自己的 repo，由 kage 讀。格式錯了 kage 不會照做，會把哪一欄不對說出來。\n\n\
         ### 步驟卡（[{MARKER}]）\n\n\
         用在要某個人照順序動手做好幾步的時候。agent 在回覆裡單獨一行寫 `[{MARKER}: file=<repo 內的相對路徑>]`，kage 檢查檔案後貼出第 1 步。\n\n\
         ```yaml\n\
         title: 錄三支示範影片        # 必填，{MAX_TITLE_CHARS} 字內\n\
         steps:                      # {MIN_STEPS} 到 {MAX_STEPS} 步\n\
         \x20 - text: 打開相機，橫著拿。   # 每步必填，{MAX_STEP_CHARS} 字內\n\
         \x20   done: 錄好了              # 選填：這一步的「做好了」改用這個字樣\n\
         \x20 - text: 錄第二支：示範登入。\n\
         done: ✅ 做好了              # 以下都選填。三顆按鈕的字樣，{MAX_LABEL_CHARS} 字內\n\
         ask: 🙋 有問題\n\
         stop: ⏹ 先停\n\
         skip: ⏭ 跳過                # 有寫才有「跳過」鈕\n\
         finish: 都錄好了，辛苦了。     # 全部完成後貼的字，不叫 agent\n\
         finish_prompt: 請檢查三支影片  # 全部完成後交給 agent 的指示；沒寫就不叫 agent\n\
         ```\n\n\
         - 路徑要在 agent 自己的 repo 內，不能用絕對路徑或 `..`。沒列在上面的欄位一律不收。\n\
         - kage 開始時把內容存一份，之後改檔不影響進行中的卡；要改步驟就請對方按「先停」再發一張新的。\n\
         - 卡片上的字跟回覆一樣會過外洩檢查，過不了就不發卡。\n\
         - 「做好了」「跳過」「先停」都由 kage 直接處理，不叫 agent。「有問題」會把那一步的內容以按的人的身分交給這個話題的 agent，問完可以繼續按。\n\
         - 這個話題開放的成員都能按；按過的那一則按鈕會拿掉並記下誰按的。按舊的那一則只會看到小提示。\n\
         - 一則回覆最多開一張；每個 agent 同時最多 {MAX_ACTIVE_PER_AGENT} 張進行中，{idle} 天沒人按的會自動停止。\n\
         - 只有有人當場在問、回覆貼在這個 agent 自己話題（或臨時話題）的回合才能發；General、沒有對應 agent 的話題、排程喚醒、轉手的回合寫了也不會有卡。\n\
         - 不能分支、不能跳到指定步驟、不能附圖或檔案；對方打字說「好了」不算按鈕，會照常交給 agent。\n\n\
         ### 快捷選單（`{menu}`）\n\n\
         放在 repo 根目錄；成員在這個 agent 的話題打 `/menu` 就會出現按鈕，不叫 agent。\n\n\
         ```yaml\n\
         title: 常用功能              # 選填\n\
         items:                      # 1 到 {menu_max} 顆，一顆一列\n\
         \x20 - key: weekly            # 小寫英數、_、-，{menu_key} 字內，不能重複\n\
         \x20   label: 📊 本週整理       # 按鈕上的字，60 字內\n\
         \x20   action: prompt         # prompt＝把下面的字以按的人的身分交給 agent\n\
         \x20   prompt: 整理這一週的進度\n\
         \x20 - key: hours\n\
         \x20   label: 🕘 服務時間\n\
         \x20   action: text           # text＝直接貼出下面的字，不叫 agent\n\
         \x20   text: 週一到週五 9:00–18:00\n\
         ```\n\n\
         - 只有打 `/menu` 的人能按，{menu_minutes} 分鐘後失效。\n\
         - 按鈕做不到打字做不到的事：只能貼出檔裡的字，或把檔裡的字當成那個人的訊息交給 agent。\n",
        idle = IDLE_STOP.num_days(),
        menu = crate::bot::menu::MENU_FILE,
        menu_max = crate::bot::menu::MAX_ITEMS,
        menu_key = crate::bot::menu::MAX_KEY_LEN,
        menu_minutes = crate::bot::menu::EXPIRY_SECS / 60,
    )
}

/// The cards and where they are saved. `path` is `None` until [`init`] (and
/// in tests), in which case nothing touches the disk.
struct Store {
    list: Vec<Card>,
    path: Option<PathBuf>,
    /// What was saved has not been read yet. Until it has, nothing is
    /// changed and nothing is written, so a file that could not be read at
    /// start-up is never replaced by a list that lacks its cards.
    unread: bool,
}

/// `<data_dir>/step-cards/cards.json` — kage's own folder, not the agent's
/// repository, so the agent editing its file cannot change a card in progress.
pub fn store_path(data_dir: &Path) -> PathBuf {
    data_dir.join("step-cards").join("cards.json")
}

/// Write the list beside its target and rename it into place.
pub fn save_to(path: &Path, list: &[Card]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_string(list).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// Read a saved list. No file is an empty list; a file that is there but
/// cannot be read is an error, and one whose content is not a list of cards
/// is `InvalidData`.
pub fn load_from(path: &Path) -> std::io::Result<Vec<Card>> {
    match std::fs::read_to_string(path) {
        Ok(body) => serde_json::from_str(&body).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Why a card was not started where the reply was posted: 🙋 and the closing
/// instruction come back as a message typed there, and only the agent's own
/// topic routes that message back to the same agent.
pub const NOT_IN_OWN_TOPIC: &str =
    "步驟卡只能貼在 agent 自己的話題裡（在這裡按「有問題」不一定會交回同一個 agent），請在你自己的話題再發一次";

/// How a YAML parse error starts; what follows it quotes the file.
const YAML_FAILED: &str = "YAML 解析失敗";

/// Shown in the room in place of a YAML parse error.
pub const YAML_FAILED_SHOWN: &str = "YAML 解析失敗（哪裡不對留給 agent 下一輪）";

/// What a refusal says in the room. A YAML parse error quotes the file (a
/// field name, a value) and that text has passed no check — a path in it
/// would even get that file attached — so the room is told only its kind.
pub fn reason_for_room(reason: &str) -> &str {
    match reason.starts_with(YAML_FAILED) {
        true => YAML_FAILED_SHOWN,
        false => reason,
    }
}

/// Shown in place of a refusal reason that itself may not be posted.
pub const REASON_WITHHELD: &str = "檔案沒通過檢查；原因裡引用到不能貼出的內容，細節留給 agent 下一輪";

/// What a caller is told while the saved cards cannot be read.
const UNREAD_REASON: &str = "步驟卡的紀錄現在讀不到，這張沒有貼出；稍後再發一次";

impl Store {
    /// Whether the saved cards have been read, trying again if not.
    ///
    /// A file that cannot be read right now is tried again on the next use,
    /// and nothing is written meanwhile. A file whose content is not a list
    /// of cards will not get better by waiting: it is moved aside under
    /// another name, kept for whoever wants to look, and the list starts
    /// empty.
    fn ready(&mut self) -> bool {
        if !self.unread {
            return true;
        }
        let Some(path) = self.path.clone() else {
            self.unread = false;
            return true;
        };
        match load_from(&path) {
            Ok(list) => {
                self.list = list;
                self.unread = false;
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                let aside = path.with_extension(format!("unreadable-{}.json", Utc::now().timestamp()));
                match std::fs::rename(&path, &aside) {
                    Ok(()) => {
                        tracing::warn!(target: "kage::step_cards", "saved cards are not readable ({e}); kept as {} and starting empty", aside.display());
                        self.list.clear();
                        self.unread = false;
                    }
                    Err(moved) => {
                        tracing::warn!(target: "kage::step_cards", "saved cards are not readable ({e}) and could not be moved aside ({moved})");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(target: "kage::step_cards", "saved cards could not be read, will try again: {e}");
            }
        }
        !self.unread
    }

    /// Write the list down. Without a path (before [`init`], and in tests)
    /// there is nothing to write and that is not a failure.
    fn persist(&self) -> std::io::Result<()> {
        match &self.path {
            Some(path) => save_to(path, &self.list),
            None => Ok(()),
        }
    }

    /// For changes that are only bookkeeping: a failed write is logged and
    /// the change stands in memory.
    fn persist_or_warn(&self) {
        if let Err(e) = self.persist() {
            tracing::warn!(target: "kage::step_cards", "cards not written: {e}");
        }
    }

    /// Keep a checked script as a waiting card. A card that cannot be
    /// written down is not kept: after a restart it would be gone while its
    /// buttons were still on screen.
    fn queue(&mut self, agent: &str, source: &str, script: Script, now: DateTime<Utc>) -> Result<Card, String> {
        if !self.ready() {
            return Err(UNREAD_REASON.to_string());
        }
        let card = queue_in(&mut self.list, agent, source, script, now)?;
        if let Err(e) = self.persist() {
            self.list.retain(|c| c.id != card.id);
            return Err(format!("卡片存不起來（{e}）"));
        }
        Ok(card)
    }

    /// Start waiting cards. If that cannot be written down they stay
    /// waiting and nothing is posted.
    fn take_queued(&mut self, ids: &[String]) -> Vec<(Card, StepMessage)> {
        if !self.ready() {
            return Vec::new();
        }
        let out = take_queued_in(&mut self.list, ids);
        if out.is_empty() {
            return out;
        }
        if let Err(e) = self.persist() {
            tracing::warn!(target: "kage::step_cards", "cards not written, not started: {e}");
            for card in self.list.iter_mut().filter(|c| out.iter().any(|(started, _)| started.id == c.id)) {
                card.state = State::Queued;
            }
            return Vec::new();
        }
        out
    }

    /// Apply a press. A press that cannot be written down is taken back and
    /// refused, so what is on screen never runs ahead of what a restart
    /// would read back.
    fn press(
        &mut self,
        id: &str,
        step: usize,
        action: Action,
        by: &str,
        user_id: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<Outcome, Refusal> {
        if !self.ready() {
            return Err(Refusal::NotSaved);
        }
        let out = press_in(&mut self.list, id, step, action, by, user_id, now)?;
        if let Err(e) = self.persist() {
            tracing::warn!(target: "kage::step_cards", "press not written, taken back: {e}");
            restore_in(&mut self.list, id, &out);
            return Err(Refusal::NotSaved);
        }
        Ok(out)
    }
}

static STORE: Mutex<Store> = Mutex::new(Store { list: Vec::new(), path: None, unread: false });

fn store() -> std::sync::MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|p| p.into_inner())
}

/// Start keeping cards under `data_dir`, reading back what was saved.
pub fn init(data_dir: &Path) {
    let path = store_path(data_dir);
    let mut s = store();
    s.list.clear();
    s.path = Some(path);
    s.unread = true;
    s.ready();
}

/// Whether the saved cards could be read. While they cannot, no card is
/// started and no press is taken.
pub fn readable() -> bool {
    store().ready()
}

/// Keep a checked script as a card of `agent` waiting to be posted. The
/// content is copied here, once; `source` is only recorded.
pub fn queue(agent: &str, source: &str, script: Script, now: DateTime<Utc>) -> Result<Card, String> {
    store().queue(agent, source, script, now)
}

/// Start the waiting cards with these ids; see [`take_queued_in`].
pub fn take_queued(ids: &[String]) -> Vec<(Card, StepMessage)> {
    if ids.is_empty() {
        return Vec::new();
    }
    store().take_queued(ids)
}

/// Drop waiting cards whose reply is not going out.
pub fn forget_queued(ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let mut s = store();
    if !s.ready() {
        return;
    }
    let before = s.list.len();
    s.list.retain(|c| !(c.state == State::Queued && ids.contains(&c.id)));
    if s.list.len() != before {
        s.persist_or_warn();
    }
}

/// [`fail_start_in`] on the process-wide list.
pub fn fail_start(id: &str) {
    let mut s = store();
    if !s.ready() {
        return;
    }
    fail_start_in(&mut s.list, id);
    s.persist_or_warn();
}

/// The card with this id, whatever its state.
pub fn peek(id: &str) -> Option<Card> {
    let mut s = store();
    if !s.ready() {
        return None;
    }
    s.list.iter().find(|c| c.id == id).cloned()
}

/// Apply a press on the process-wide list; see [`press_in`].
pub fn press(
    id: &str,
    step: usize,
    action: Action,
    by: &str,
    user_id: Option<i64>,
    now: DateTime<Utc>,
) -> Result<Outcome, Refusal> {
    store().press(id, step, action, by, user_id, now)
}

/// [`restore_in`] on the process-wide list.
pub fn restore(id: &str, outcome: &Outcome) {
    let mut s = store();
    if !s.ready() {
        return;
    }
    restore_in(&mut s.list, id, outcome);
    s.persist_or_warn();
}

/// [`status_lines_in`] on the process-wide list, after stopping cards left
/// idle too long.
pub fn status_lines(agent: &str, now: DateTime<Utc>) -> String {
    let mut s = store();
    if !s.ready() {
        return String::new();
    }
    if sweep_in(&mut s.list, now) {
        s.persist_or_warn();
    }
    status_lines_in(&s.list, agent, now)
}

/// Serialises tests that use the process-wide list.
#[cfg(test)]
pub(crate) static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "\
title: 錄三支示範影片
steps:
  - text: 打開相機，橫著拿。
    done: 錄好了
  - text: 錄第二支：示範登入。
  - text: 錄第三支：示範登出。
skip: ⏭ 跳過
finish: 三支都錄好了。
finish_prompt: 請檢查三支影片的長度
";

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().with_timezone(&Utc)
    }

    fn started(list: &mut Vec<Card>, agent: &str, raw: &str) -> Card {
        let card = queue_in(list, agent, "steps/demo.yaml", parse_script(raw).unwrap(), t0()).unwrap();
        take_queued_in(list, &[card.id]).pop().unwrap().0
    }

    fn body_of(src: &'static str) -> &'static str {
        &src[..src.find("#[cfg(test)]").unwrap_or(src.len())]
    }

    fn fn_body<'a>(src: &'a str, sig: &str) -> &'a str {
        let f = &src[src.find(sig).unwrap_or_else(|| panic!("{sig} exists"))..];
        &f[..f[1..].find("\n}\n").map(|i| i + 1).unwrap_or(f.len())]
    }

    // ── the file ───────────────────────────────────────────────────

    #[test]
    fn a_valid_file_keeps_every_field_and_fills_the_default_labels() {
        let s = parse_script(VALID).unwrap();
        assert_eq!(s.title, "錄三支示範影片");
        assert_eq!(s.steps.len(), 3);
        assert_eq!(s.steps[0].done.as_deref(), Some("錄好了"));
        assert_eq!(s.steps[1].done, None);
        assert_eq!((s.done.as_str(), s.ask.as_str(), s.stop.as_str()), (DEFAULT_DONE, DEFAULT_ASK, DEFAULT_STOP));
        assert_eq!(s.skip.as_deref(), Some("⏭ 跳過"));
        assert_eq!(s.finish.as_deref(), Some("三支都錄好了。"));
        assert_eq!(s.finish_prompt.as_deref(), Some("請檢查三支影片的長度"));
    }

    fn with_steps(n: usize) -> String {
        let mut raw = String::from("title: 測試\nsteps:\n");
        for i in 0..n {
            raw.push_str(&format!("  - text: 第 {i} 步\n"));
        }
        if n == 0 {
            raw = "title: 測試\nsteps: []\n".into();
        }
        raw
    }

    #[test]
    fn the_step_count_is_held_to_two_through_thirty() {
        for bad in [0, 1, 31] {
            let err = parse_script(&with_steps(bad)).unwrap_err();
            assert!(err.contains(&format!("現在是 {bad} 步")), "{bad}: {err}");
        }
        for good in [2, 30] {
            assert_eq!(parse_script(&with_steps(good)).unwrap().steps.len(), good);
        }
    }

    #[test]
    fn an_unknown_field_is_refused_at_either_level() {
        let top = format!("{VALID}shell: rm -rf\n");
        assert!(parse_script(&top).unwrap_err().contains("YAML 解析失敗"), "top-level field");
        let step = "title: 測試\nsteps:\n  - text: a\n    promt: b\n  - text: c\n";
        assert!(parse_script(step).unwrap_err().contains("YAML 解析失敗"), "step field");
    }

    #[test]
    fn text_that_is_too_long_missing_or_empty_is_named_in_the_error() {
        let long = "字".repeat(MAX_STEP_CHARS + 1);
        let raw = format!("title: 測試\nsteps:\n  - text: a\n  - text: {long}\n");
        let err = parse_script(&raw).unwrap_err();
        assert!(err.contains("第 2 步的 text") && err.contains("超過上限"), "{err}");
        let at_limit = format!("title: 測試\nsteps:\n  - text: a\n  - text: {}\n", "字".repeat(MAX_STEP_CHARS));
        assert!(parse_script(&at_limit).is_ok());
        let err = parse_script("title: 測試\nsteps:\n  - text: a\n  - done: b\n").unwrap_err();
        assert!(err.contains("第 2 步缺 text"), "{err}");
        let err = parse_script("steps:\n  - text: a\n  - text: b\n").unwrap_err();
        assert!(err.contains("缺 title"), "{err}");
        let err = parse_script(&format!("title: {}\nsteps:\n  - text: a\n  - text: b\n", "題".repeat(41))).unwrap_err();
        assert!(err.contains("title 超過"), "{err}");
        let err = parse_script(&format!("{VALID}done: {}\n", "字".repeat(21))).unwrap_err();
        assert!(err.contains("done 超過"), "{err}");
        let err = parse_script(&format!("{}finish: {long}\n", with_steps(2))).unwrap_err();
        assert!(err.contains("finish 有"), "{err}");
    }

    #[test]
    fn a_path_must_stay_inside_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("steps")).unwrap();
        std::fs::write(repo.join("steps/demo.yaml"), VALID).unwrap();
        std::fs::write(dir.path().join("outside.yaml"), VALID).unwrap();
        assert!(load_script(&repo, "steps/demo.yaml").is_ok());
        assert!(load_script(&repo, " ./steps/demo.yaml ").is_ok());
        for bad in ["../outside.yaml", "steps/../../outside.yaml", "/etc/hostname"] {
            let err = load_script(&repo, bad).unwrap_err();
            assert!(err.contains("相對路徑"), "{bad}: {err}");
        }
        assert!(load_script(&repo, "steps/none.yaml").unwrap_err().contains("找不到檔案"));
        assert!(load_script(&repo, "steps").unwrap_err().contains("不是檔案"));
        // No reason names the path: a path into the repo, shown in the room,
        // would get that file attached to the reply.
        let abs = repo.join("steps/demo.yaml").to_string_lossy().to_string();
        for asked in [abs.as_str(), "steps/none.yaml", "steps", "../x.yaml"] {
            let err = load_script(&repo, asked).unwrap_err();
            assert!(!err.contains(asked) && !err.contains("steps"), "{asked}: {err}");
        }
        assert!(load_script(&repo, "").unwrap_err().contains("沒有路徑"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("outside.yaml"), repo.join("steps/link.yaml")).unwrap();
            let err = load_script(&repo, "steps/link.yaml").unwrap_err();
            assert!(err.contains("連到 repo 外面"), "{err}");
        }
    }

    // ── the marker ─────────────────────────────────────────────────

    #[test]
    fn a_marker_alone_on_a_line_is_taken_out() {
        let (text, files, rejects) = extract_markers("好，照這幾步做。\n[KAGE_STEPS: file=steps/demo.yaml]\n按按鈕就會出下一步。");
        assert_eq!(text, "好，照這幾步做。\n按按鈕就會出下一步。");
        assert_eq!(files, vec!["steps/demo.yaml"]);
        assert!(rejects.is_empty());
    }

    #[test]
    fn a_mention_inside_a_sentence_and_plain_text_are_left_alone() {
        for src in ["你可以寫 [KAGE_STEPS: file=x.yaml] 這樣的行", "一般回覆\n\n", "[KAGE_STEPSX: file=a]"] {
            let (text, files, rejects) = extract_markers(src);
            assert_eq!(text, src);
            assert!(files.is_empty() && rejects.is_empty());
        }
    }

    #[test]
    fn a_malformed_or_second_marker_comes_off_with_its_reason() {
        let (text, files, rejects) = extract_markers("好。\n[KAGE_STEPS: steps/demo.yaml]\n[KAGE_STEPS]");
        assert_eq!(text, "好。");
        assert!(files.is_empty());
        assert_eq!(rejects.len(), 2);
        assert!(rejects[0].contains("file="), "{rejects:?}");
        let (_, files, rejects) = extract_markers("[KAGE_STEPS: file=a.yaml]\n[KAGE_STEPS: file=b.yaml]");
        assert_eq!(files, vec!["a.yaml"]);
        assert_eq!(rejects, vec!["一則回覆最多開一張"]);
    }

    // ── buttons ────────────────────────────────────────────────────

    #[test]
    fn button_data_round_trips_and_the_longest_fits_telegrams_64_bytes() {
        for action in [Action::Done, Action::Skip, Action::Ask, Action::Stop] {
            let cb = Callback { id: "19b0c5d2a3f07".into(), step: 12, action };
            assert_eq!(Callback::from_data(&cb.to_data()), Some(cb));
        }
        let longest = Callback { id: "f".repeat(MAX_ID_LEN), step: MAX_STEPS - 1, action: Action::Done }.to_data();
        assert!(longest.len() <= 64, "{} bytes", longest.len());
        let far = DateTime::parse_from_rfc3339("9999-12-31T23:59:59Z").unwrap().with_timezone(&Utc);
        assert!(new_id(far).len() <= MAX_ID_LEN, "an id never outgrows what the button data allows");
        for foreign in ["", "sc:", "sc:abc", "sc:abc:1", "sc:abc:x:d", "sc:abc:1:z", "sc:abc:1:d:extra", "sc:abc:30:d", "jp+:abc", "menu:1:a"] {
            assert_eq!(Callback::from_data(foreign), None, "{foreign}");
        }
        assert_eq!(Callback::from_data(&format!("sc:{}:1:d", "f".repeat(MAX_ID_LEN + 1))), None);
    }

    #[test]
    fn a_step_shows_its_place_its_text_and_only_the_buttons_the_file_gave() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        let first = step_message(&card, 0);
        assert_eq!(first.text, "📋 錄三支示範影片（1／3）\n\n打開相機，橫著拿。");
        let labels: Vec<Vec<&str>> = first.rows.iter().map(|r| r.iter().map(|(l, _)| l.as_str()).collect()).collect();
        assert_eq!(labels, vec![vec!["錄好了", "⏭ 跳過"], vec![DEFAULT_ASK, DEFAULT_STOP]]);
        assert_eq!(first.rows[0][0].1, format!("sc:{}:0:d", card.id));
        let second = step_message(&card, 1);
        assert_eq!(second.rows[0][0].0, DEFAULT_DONE, "a step without its own wording uses the card's");
        let mut plain = Vec::new();
        let no_skip = started(&mut plain, "tutor", &with_steps(2));
        assert_eq!(step_message(&no_skip, 0).rows[0].len(), 1, "no skip in the file, no skip button");
    }

    // ── presses ────────────────────────────────────────────────────

    /// Done, skip and stop are carried out by the program alone: nothing in
    /// their outcome is handed to an agent.
    #[test]
    fn done_skip_and_stop_hand_nothing_to_a_model() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        let done = press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        assert_eq!(done.hand_over, None);
        assert_eq!(done.post_step.as_ref().map(|m| m.text.as_str()), Some("📋 錄三支示範影片（2／3）\n\n錄第二支：示範登入。"));
        assert!(done.close_pressed.as_deref().is_some_and(|t| t.contains("錄好了 · Robin")), "{done:?}");
        assert_eq!(done.say, None);
        let skip = press_in(&mut list, &card.id, 1, Action::Skip, "Robin", Some(7), t0()).unwrap();
        assert_eq!(skip.hand_over, None);
        assert!(skip.post_step.is_some_and(|m| m.text.contains("（3／3）")));
        let stop = press_in(&mut list, &card.id, 2, Action::Stop, "Robin", Some(7), t0()).unwrap();
        assert_eq!((stop.hand_over, stop.post_step, stop.say), (None, None, None));
        assert!(stop.close_pressed.is_some_and(|t| t.contains("停在第 3／3 步")));
        assert_eq!(list[0].state, State::Stopped);
    }

    #[test]
    fn a_question_hands_the_step_to_the_agent_and_leaves_the_card_where_it_is() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        let _ = press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        let ask = press_in(&mut list, &card.id, 1, Action::Ask, "Robin", Some(7), t0()).unwrap();
        let handed = ask.hand_over.expect("the question goes to the agent");
        for needle in ["錄三支示範影片", "第 2／3 步", DEFAULT_ASK, "錄第二支：示範登入。"] {
            assert!(handed.contains(needle), "{needle}: {handed}");
        }
        assert_eq!((ask.close_pressed, ask.post_step, ask.say), (None, None, None), "its buttons stay");
        assert_eq!(list[0].state, State::Active { step: 1 });
        let again = |list: &mut Vec<Card>, after: Duration| press_in(list, &card.id, 1, Action::Ask, "Robin", Some(7), t0() + after);
        assert_eq!(again(&mut list, Duration::seconds(2)), Err(Refusal::AskedJustNow), "a double tap is one question");
        assert!(again(&mut list, ASK_AGAIN_AFTER).is_ok_and(|o| o.hand_over.is_some()), "a later press is a new question");
        assert!(press_in(&mut list, &card.id, 1, Action::Done, "Robin", Some(7), t0()).is_ok(), "and done still works after it");
    }

    #[test]
    fn the_last_step_posts_finish_and_hands_over_only_a_written_finish_prompt() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        for step in 0..2 {
            press_in(&mut list, &card.id, step, Action::Done, "Robin", Some(7), t0()).unwrap();
        }
        let last = press_in(&mut list, &card.id, 2, Action::Done, "Robin", Some(7), t0()).unwrap();
        assert_eq!(last.say.as_deref(), Some("三支都錄好了。"));
        let handed = last.hand_over.expect("finish_prompt was written");
        assert!(handed.contains("請檢查三支影片的長度") && handed.contains("3 步都按完了。"), "{handed}");
        assert_eq!(last.post_step, None);
        assert_eq!(list[0].state, State::Finished);

        let mut plain = Vec::new();
        let bare = started(&mut plain, "tutor", &with_steps(2));
        press_in(&mut plain, &bare.id, 0, Action::Done, "Robin", None, t0()).unwrap();
        let end = press_in(&mut plain, &bare.id, 1, Action::Done, "Robin", None, t0()).unwrap();
        assert_eq!((end.say, end.hand_over), (None, None), "nothing written, nothing posted and nobody woken");
        assert!(end.close_pressed.is_some_and(|t| t.contains("2 步都按完了")));
    }

    /// "Skip" moves on like "done", so the end of a card says which steps
    /// were skipped — on the message, to the agent, and on its status line.
    #[test]
    fn a_card_ended_with_skipped_steps_says_which() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        press_in(&mut list, &card.id, 1, Action::Skip, "Robin", Some(7), t0()).unwrap();
        let last = press_in(&mut list, &card.id, 2, Action::Skip, "Robin", Some(7), t0()).unwrap();
        let handed = last.hand_over.expect("finish_prompt was written");
        assert!(handed.contains("3 步都按完了；第 2、3 步按的是「跳過」。"), "{handed}");
        assert!(last.close_pressed.is_some_and(|t| t.contains("第 2、3 步按的是「跳過」")));
        assert!(status_lines_in(&list, "tutor", t0()).contains("3 步都按完了（其中 2 步按「跳過」）"));
    }

    #[test]
    fn a_repeated_press_and_a_press_on_an_earlier_step_change_nothing() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        let snapshot = list.clone();
        for action in [Action::Done, Action::Skip, Action::Ask, Action::Stop] {
            assert_eq!(press_in(&mut list, &card.id, 0, action, "Robin", Some(7), t0()), Err(Refusal::NotThisStep));
        }
        assert_eq!(press_in(&mut list, &card.id, 2, Action::Done, "Robin", Some(7), t0()), Err(Refusal::NotThisStep));
        assert_eq!(press_in(&mut list, "nope", 0, Action::Done, "Robin", Some(7), t0()), Err(Refusal::NotFound));
        assert_eq!(list, snapshot, "a refused press leaves no trace");
        press_in(&mut list, &card.id, 1, Action::Stop, "Robin", Some(7), t0()).unwrap();
        assert_eq!(press_in(&mut list, &card.id, 1, Action::Done, "Robin", Some(7), t0()), Err(Refusal::Ended));
        let mut plain = Vec::new();
        let no_skip = started(&mut plain, "tutor", &with_steps(2));
        assert_eq!(press_in(&mut plain, &no_skip.id, 0, Action::Skip, "Robin", None, t0()), Err(Refusal::NoSuchButton));
    }

    #[test]
    fn a_press_whose_next_step_could_not_be_posted_is_taken_back() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        let before = list.clone();
        let out = press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        restore_in(&mut list, &card.id, &out);
        assert_eq!(list, before);
        // A send that fails late: the step did appear and was pressed on
        // before the failure came back. The card keeps its newer place.
        let first = press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        press_in(&mut list, &card.id, 1, Action::Done, "Robin", Some(7), t0()).unwrap();
        let moved_on = list.clone();
        restore_in(&mut list, &card.id, &first);
        assert_eq!(list, moved_on);
        // …and so does a question asked on the step that did appear: the
        // late failure does not pull the card back from under it.
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        let first = press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        let asked = press_in(&mut list, &card.id, 1, Action::Ask, "Robin", Some(7), t0()).unwrap();
        let asked_on = list.clone();
        restore_in(&mut list, &card.id, &first);
        assert_eq!(list, asked_on);
        // A question that did not reach the agent is taken back, so asking
        // again straight away is not answered "already handed over".
        restore_in(&mut list, &card.id, &asked);
        assert_eq!(list[0].presses.len(), 1);
        assert!(press_in(&mut list, &card.id, 1, Action::Ask, "Robin", Some(7), t0()).is_ok());
    }

    /// Posting step 1 reported a failure, but a send that times out may
    /// have arrived: the card can still be pressed, and a press settles it.
    /// With no press it stops after an hour and frees the agent's place.
    #[test]
    fn a_first_step_whose_send_reported_failure_can_still_be_pressed() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        fail_start_in(&mut list, &card.id);
        assert!(status_lines_in(&list, "tutor", t0()).contains("第 1 步送出時回報失敗"));
        let mut pressed = list.clone();
        let out = press_in(&mut pressed, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        assert!(out.post_step.is_some(), "it was on screen after all");
        assert!(!pressed[0].start_unsure && pressed[0].note.is_none());
        assert!(!sweep_in(&mut pressed, t0() + QUEUED_KEEP), "a pressed card is not stopped for it");
        assert!(!sweep_in(&mut list, t0() + QUEUED_KEEP - Duration::seconds(1)));
        assert!(sweep_in(&mut list, t0() + QUEUED_KEEP));
        assert_eq!(list[0].state, State::Stopped);
        assert!(status_lines_in(&list, "tutor", t0() + QUEUED_KEEP).contains("第 1 步沒能貼到話題"));
        assert_eq!(press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0() + QUEUED_KEEP), Err(Refusal::Ended));
    }

    // ── keeping cards ──────────────────────────────────────────────

    #[test]
    fn an_agent_has_at_most_three_cards_in_progress() {
        let mut list = Vec::new();
        for _ in 0..MAX_ACTIVE_PER_AGENT {
            started(&mut list, "tutor", VALID);
        }
        let err = queue_in(&mut list, "tutor", "x.yaml", parse_script(VALID).unwrap(), t0()).unwrap_err();
        assert!(err.contains("3 張"), "{err}");
        assert!(queue_in(&mut list, "other", "x.yaml", parse_script(VALID).unwrap(), t0()).is_ok(), "the cap is per agent");
        let first = list[0].id.clone();
        press_in(&mut list, &first, 0, Action::Stop, "Robin", None, t0()).unwrap();
        assert!(queue_in(&mut list, "tutor", "x.yaml", parse_script(VALID).unwrap(), t0()).is_ok(), "a stopped card frees its place");
        assert!(queue_in(&mut list, "tutor", "y.yaml", parse_script(VALID).unwrap(), t0()).is_err(), "a card waiting to be posted holds a place too");
    }

    #[test]
    fn a_waiting_card_starts_once_by_its_id_and_is_dropped_if_its_reply_never_went_out() {
        let mut list = Vec::new();
        let stale = queue_in(&mut list, "tutor", "a.yaml", parse_script(VALID).unwrap(), t0()).unwrap();
        let fresh = queue_in(&mut list, "tutor", "b.yaml", parse_script(VALID).unwrap(), t0()).unwrap();
        let taken = take_queued_in(&mut list, std::slice::from_ref(&fresh.id));
        assert_eq!(taken.len(), 1, "only the card this reply started");
        assert_eq!(taken[0].0.id, fresh.id);
        assert!(take_queued_in(&mut list, std::slice::from_ref(&fresh.id)).is_empty(), "a card starts once");
        assert_eq!(press_in(&mut list, &stale.id, 0, Action::Done, "Robin", None, t0()), Err(Refusal::NotThisStep), "a card not yet posted has nothing to press");
        sweep_in(&mut list, t0() + QUEUED_KEEP);
        assert!(list.iter().all(|c| c.id != stale.id), "the unposted one is dropped");
        assert!(list.iter().any(|c| c.id == fresh.id));
    }

    #[test]
    fn an_idle_card_is_stopped_and_an_old_ended_one_is_forgotten() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        sweep_in(&mut list, t0() + IDLE_STOP - Duration::seconds(1));
        assert_eq!(list[0].state, State::Active { step: 0 });
        sweep_in(&mut list, t0() + IDLE_STOP);
        assert_eq!(list[0].state, State::Stopped);
        assert_eq!(press_in(&mut list, &card.id, 0, Action::Done, "Robin", None, t0() + IDLE_STOP), Err(Refusal::Ended));
        sweep_in(&mut list, t0() + IDLE_STOP + ENDED_KEEP);
        assert!(list.is_empty());
    }

    /// What is on a card comes from the copy taken when it started, and a
    /// restart continues from the same step: saved, read back, pressed.
    #[test]
    fn a_saved_card_reads_back_and_continues_from_the_same_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        save_to(&path, &list).unwrap();
        let mut back = load_from(&path).unwrap();
        assert_eq!(back, list);
        assert_eq!(press_in(&mut back, &card.id, 0, Action::Done, "Robin", Some(7), t0()), Err(Refusal::NotThisStep));
        let next = press_in(&mut back, &card.id, 1, Action::Done, "Robin", Some(7), t0()).unwrap();
        assert!(next.post_step.is_some_and(|m| m.text.contains("（3／3）") && m.text.contains("錄第三支")));
        assert!(load_from(&dir.path().join("none.json")).unwrap().is_empty());
    }

    /// Saved cards that cannot be read at start-up are not taken for "no
    /// cards": nothing is started, pressed or written until they can be
    /// read, so the next save cannot replace them with a list that lacks
    /// them.
    #[test]
    fn saved_cards_that_cannot_be_read_are_never_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = store_path(dir.path());
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        // A folder where the file should be: there, and not readable.
        std::fs::create_dir_all(&path).unwrap();
        let mut store = Store { list: Vec::new(), path: Some(path.clone()), unread: true };
        let err = store.queue("tutor", "x.yaml", parse_script(VALID).unwrap(), t0()).unwrap_err();
        assert!(err.contains("讀不到"), "{err}");
        assert_eq!(store.press(&card.id, 0, Action::Done, "Robin", Some(7), t0()), Err(Refusal::NotSaved));
        assert!(store.take_queued(std::slice::from_ref(&card.id)).is_empty());
        assert!(store.unread && store.list.is_empty());
        assert!(path.is_dir(), "nothing was written in its place");
        // Readable again: the saved cards come back and continue.
        std::fs::remove_dir(&path).unwrap();
        save_to(&path, &list).unwrap();
        assert!(store.press(&card.id, 0, Action::Done, "Robin", Some(7), t0()).is_ok());
        assert_eq!(load_from(&path).unwrap().len(), 1);

        // Content that is not a list of cards is kept under another name.
        std::fs::write(&path, "not a list of cards").unwrap();
        let mut store = Store { list: Vec::new(), path: Some(path.clone()), unread: true };
        assert!(store.ready() && store.list.is_empty());
        let kept: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("unreadable-"))
            .collect();
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read_to_string(kept[0].path()).unwrap(), "not a list of cards");
        assert!(!path.exists());
    }

    /// Every way into the process-wide list first makes sure the saved
    /// cards were read.
    #[test]
    fn every_way_into_the_saved_cards_checks_they_were_read() {
        let src = include_str!("step_cards.rs");
        let wrappers = &src[src.find("\npub fn init(").unwrap()..src.find("\n/// Serialises tests").unwrap()];
        for name in ["forget_queued", "fail_start", "peek", "restore", "status_lines"] {
            let at = wrappers.find(&format!("\npub fn {name}(")).unwrap_or_else(|| panic!("{name}"));
            let body = &wrappers[at..];
            let body = &body[..body[1..].find("\npub fn ").map(|i| i + 1).unwrap_or(body.len())];
            assert!(body.contains("if !s.ready()"), "{name}");
        }
        assert!(wrappers.contains("s.unread = true;\n    s.ready();"), "init reads through ready()");
    }

    /// A change that cannot be written down is not carried out: the card on
    /// screen never runs ahead of what a restart would read back.
    #[test]
    fn a_press_or_a_new_card_that_cannot_be_saved_is_refused_and_leaves_no_trace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("blocker"), "a file where the folder should be").unwrap();
        let unwritable = dir.path().join("blocker").join("cards.json");
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        let mut store = Store { list: list.clone(), path: Some(unwritable), unread: false };
        assert_eq!(store.press(&card.id, 0, Action::Done, "Robin", Some(7), t0()), Err(Refusal::NotSaved));
        assert_eq!(store.list, list, "the press was taken back");
        let err = store.queue("tutor", "x.yaml", parse_script(VALID).unwrap(), t0()).unwrap_err();
        assert!(err.contains("存不起來"), "{err}");
        assert_eq!(store.list, list, "the card was not kept");
        let waiting = queue_in(&mut store.list, "tutor", "y.yaml", parse_script(VALID).unwrap(), t0()).unwrap();
        assert!(store.take_queued(std::slice::from_ref(&waiting.id)).is_empty(), "not started, so nothing is posted");
        assert!(store.list.iter().any(|c| c.id == waiting.id && c.state == State::Queued));

        store.path = Some(store_path(dir.path()));
        assert!(store.press(&card.id, 0, Action::Done, "Robin", Some(7), t0()).is_ok(), "with somewhere to write, the same press goes through");
        assert_eq!(load_from(&store_path(dir.path())).unwrap(), store.list);
    }

    #[test]
    fn the_text_a_content_check_reads_covers_everything_a_card_can_show() {
        let all = parse_script(VALID).unwrap().all_text();
        for needle in ["錄三支示範影片", "打開相機，橫著拿。", "錄好了", "錄第三支：示範登出。", "⏭ 跳過", "三支都錄好了。", "請檢查三支影片的長度", DEFAULT_ASK, DEFAULT_STOP, DEFAULT_DONE] {
            assert!(all.contains(needle), "{needle}");
        }
    }

    #[test]
    fn the_status_line_gives_progress_the_last_press_and_how_it_ended() {
        let mut list = Vec::new();
        let card = started(&mut list, "tutor", VALID);
        assert!(status_lines_in(&list, "tutor", t0()).contains("進行中，第 1／3 步；還沒有人按"));
        assert_eq!(status_lines_in(&list, "other", t0()), "");
        press_in(&mut list, &card.id, 0, Action::Done, "Robin", Some(7), t0()).unwrap();
        let line = status_lines_in(&list, "tutor", t0());
        assert!(line.contains("「錄三支示範影片」進行中，第 2／3 步；最後：Robin 01/01 08:00 在第 1 步按「錄好了」"), "{line}");
        assert_eq!(line.lines().count(), 2, "a header and one line per card: {line}");
        press_in(&mut list, &card.id, 1, Action::Stop, "Robin", Some(7), t0()).unwrap();
        assert!(status_lines_in(&list, "tutor", t0()).contains("已停止，停在第 2／3 步"));
        assert_eq!(status_lines_in(&list, "tutor", t0() + ENDED_SHOWN), "", "an ended card drops off the line");
        let mut done = Vec::new();
        let bare = started(&mut done, "tutor", &with_steps(2));
        press_in(&mut done, &bare.id, 0, Action::Done, "Robin", None, t0()).unwrap();
        press_in(&mut done, &bare.id, 1, Action::Done, "Robin", None, t0()).unwrap();
        assert!(status_lines_in(&done, "tutor", t0()).contains("2 步都按完了"));
    }

    // ── what agents are told ───────────────────────────────────────

    #[test]
    fn the_shared_rule_names_the_marker_and_points_at_the_guide() {
        let rule = capability_instructions();
        assert!(rule.contains(&format!("[{MARKER}: file=")), "{rule}");
        assert!(rule.contains("kage-guide") && rule.contains("agent 可以準備的檔"), "{rule}");
        assert!(rule.chars().count() < 450, "it rides in every agent's fixed context: {}", rule.chars().count());
    }

    /// At the place every agent's fixed context is built from: the rule is in
    /// the shared rules text, so every agent on every vendor is told.
    #[test]
    fn the_shared_rules_every_agent_gets_carry_the_marker() {
        let rules = crate::bot::startup_context::shared_rules_text("demo", "hub");
        assert!(rules.contains(&capability_instructions()), "the step card rule is part of the shared rules");
        assert!(rules.contains(&format!("[{MARKER}: file=")));
    }

    #[test]
    fn the_guide_section_gives_both_file_formats_with_the_numbers_the_checks_use() {
        let g = guide_section();
        let needles: Vec<String> = vec![
            format!("[{MARKER}: file="),
            "finish_prompt:".into(),
            "skip:".into(),
            format!("{MIN_STEPS} 到 {MAX_STEPS} 步"),
            format!("{MAX_STEP_CHARS} 字內"),
            format!("最多 {MAX_ACTIVE_PER_AGENT} 張"),
            crate::bot::menu::MENU_FILE.into(),
            "action: prompt".into(),
            "action: text".into(),
            format!("1 到 {} 顆", crate::bot::menu::MAX_ITEMS),
        ];
        for needle in &needles {
            assert!(g.contains(needle.as_str()), "{needle}");
        }
        // The examples in the guide are themselves valid files.
        let block = |after: &str| {
            let from = &g[g.find(after).unwrap()..];
            let start = from.find("```yaml\n").unwrap() + 8;
            from[start..start + from[start..].find("```").unwrap()].to_string()
        };
        parse_script(&block("### 步驟卡")).expect("the steps example parses");
        crate::bot::menu::parse_menu_file(&block("### 快捷選單"), "demo").expect("the menu example parses");
    }

    // ── call sites ─────────────────────────────────────────────────

    /// The reply path takes the marker, reads the file once, runs the card's
    /// text through the same leak scan as the reply, and only then keeps it;
    /// a refused card is reported to the agent's next turn.
    #[test]
    fn the_reply_path_checks_the_card_before_keeping_it_and_reports_a_refused_one() {
        let body = body_of(include_str!("pipeline.rs"));
        let start = fn_body(body, "fn start_step_cards(");
        let take = start.find(&format!("step_cards::{}(text)", "extract_markers")).expect("the marker is taken from the reply");
        let load = start.find(&format!("step_cards::{}(repo, file)", "load_script")).expect("the file is read from the agent's own repo");
        let check = start.find(&format!("{}(&script.all_text())", "passes_review")).expect("the card's text is checked");
        let keep = start.find(&format!("step_cards::{}(agent, file, script", "queue")).expect("the card is kept");
        let tell = start.find(&format!("step_cards::{}(", "failure_notice")).expect("a refusal is worded for the agent");
        let here = start.find(&format!("Err(crate::bot::step_cards::{}", "NOT_IN_OWN_TOPIC")).expect("outside the agent's own topic nothing starts");
        assert!(take < here && here < load && load < check && check < keep && keep < tell);
        let room = start.find(&format!("step_cards::{}(&reason)", "reason_for_room")).expect("the room is shown no text from the file");
        let scan = start.find(&format!("match {}(room)", "passes_review")).expect("a reason is checked before it is shown");
        assert!(tell < room && room < scan);
        // The agent's own thread: the scan is the one its reply goes through.
        let main = &body[body.find(&format!("{}(&response.text, &target.handle.name, &target.handle.repo_path, in_own_topic, |card_text| {{", "start_step_cards")).expect("the main reply path starts cards")..];
        let main = &main[..main.find("});").unwrap()];
        assert!(main.contains(&format!("reviewer.{}(&ReviewRequest {{ text: card_text, agent: target, destination_role: &role_name }})", "review")), "{main}");
        assert!(main.contains(&format!("Verdict::{}", "Block")));
        // An ephemeral topic's turn starts cards too.
        assert!(body.contains(&format!("{}(&outcome.reply, &outcome.agent_name, topic_repo.as_path(), ", "start_step_cards")));
        assert!(body.contains(&format!("step_cards::{}(&step_cards)", "forget_queued")), "a stopped turn drops its waiting card");
        assert!(body.matches("\n        step_cards,\n").count() + body.matches("\n            step_cards,\n").count() >= 2, "both reply outcomes carry the ids to the caller");
        assert!(body.contains(&format!("step_cards::{}(&target.handle.name, chrono::Utc::now())", "status_lines")), "every turn shows the agent its cards");
        assert!(body.contains(&format!("{}{}", "{self_pending_hint}", "{step_cards_hint}")), "…in the text handed to the agent");
    }

    /// A reply path that posts job proposal cards posts step cards beside
    /// them, so no path delivers the answer and forgets the card.
    #[test]
    fn every_place_that_posts_proposal_cards_also_posts_step_cards() {
        let body = body_of(include_str!("teloxide_runner.rs"));
        let jobs = body.matches(&format!("{}(&bot, ", "send_job_proposals")).count() + body.matches(&format!("{}(bot, ", "send_job_proposals")).count();
        let steps = body.matches(&format!("{}(&bot, ", "send_step_cards")).count() + body.matches(&format!("{}(bot, ", "send_step_cards")).count();
        assert!(jobs >= 4, "the guard counts real call sites: {jobs}");
        assert_eq!(steps, jobs);
    }

    /// The click handler carries out the outcome and nothing else: the only
    /// way into the message path is the outcome's `hand_over`, the presser
    /// must be admitted by the card's agent, and a press is recorded.
    #[test]
    fn the_click_handler_only_wakes_an_agent_through_the_outcomes_hand_over() {
        let src = body_of(include_str!("teloxide_runner.rs"));
        let click = fn_body(src, "async fn handle_step_card_click(");
        assert!(click.contains(&format!("step_cards::{}(&cb.id, cb.step, cb.action, &by, presser, now)", "press")), "the press is decided and recorded by the module");
        assert!(click.contains(&format!("boundary::{}(a, &role)", "check_role")), "the presser must be admitted by the card's agent");
        assert!(click.contains(&format!("{}(&topic.name) == card.agent", "topic_agent_name")), "a card in an ephemeral topic is that topic's own");
        assert!(!click.contains("is_owner("), "nobody is let past the agent's own boundary");
        assert!(click.contains(&format!("step_cards::{}(&cb.id, asked)", "restore")), "a question that was not handed over is taken back");
        let first = fn_body(src, "async fn send_step_cards(");
        assert!(first.contains(&format!("step_cards::{}(&card.id)", "fail_start")), "a first step that may not have appeared is marked");
        assert!(click.contains(&format!("step_cards::{}()", "readable")), "no press while the saved cards cannot be read");
        let hand = format!("{}(&bot, &services, &q, ", "hand_step_card_text");
        assert_eq!(click.matches(&hand).count(), 1, "one way to the agent");
        assert!(click.contains(&format!("if let Some(text) = out.{} {{", "hand_over")), "…fed from the outcome, as it is");
        for forbidden in ["dispatch_with_effort", "dispatcher.dispatch", "handle_message_update", "run_job_turn"] {
            assert!(!click.contains(forbidden), "{forbidden} in the click handler");
        }
        let hand_fn = fn_body(src, "async fn hand_step_card_text(");
        assert!(hand_fn.contains(&format!("open.{} == uid && ", "user_id")), "only the presser's own collection holds the hand-over back");
        assert!(hand_fn.contains(&format!("{}(bot.clone(), services.clone(), msg)", "handle_message_update")), "handed over through the ordinary message path");
        assert!(hand_fn.contains("q.from"), "as the person who pressed");
    }

    #[test]
    fn the_callback_router_and_startup_are_wired() {
        let src = body_of(include_str!("teloxide_runner.rs"));
        let router = fn_body(src, "async fn handle_callback_query(");
        let registered = router.find(&format!("{}(chat_id, user_id", "is_registered_user")).expect("the member wall");
        let mine = router.find(&format!("step_cards::Callback::{}(data)", "from_data")).expect("step card presses are routed");
        let owner_wall = router.find(r#"if data == "dep_force""#).expect("the owner wall");
        assert!(registered < mine && mine < owner_wall, "members may press; not only the owner");
        let main = include_str!("../main.rs");
        assert!(main.contains(&format!("step_cards::{}(&data_dir)", "init")), "cards are read back at startup");
    }

    /// Turns that cannot post a card take the marker off and say so.
    #[test]
    fn a_turn_with_nobody_present_strips_the_marker_and_says_why() {
        let p = crate::bot::agent_reply::process("排好了。\n[KAGE_STEPS: file=steps/demo.yaml]", Utc::now(), 0, None);
        assert!(!p.text.contains(MARKER), "{}", p.text);
        assert!(p.text.starts_with("排好了。") && p.text.ends_with(NOT_STARTED_NOTICE), "{}", p.text);
        let plain = crate::bot::agent_reply::process("排好了。", Utc::now(), 0, None);
        assert!(!plain.text.contains("步驟卡"), "no marker, no notice");
    }
}
