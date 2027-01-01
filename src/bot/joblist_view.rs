
use chrono::{DateTime, Datelike, FixedOffset, Utc};

use crate::cron::{CronJob, Schedule, WaitRecord, SELF_SCHEDULE_AUTHOR};

/// Longest title before an ellipsis — about one phone line of CJK.
const TITLE_MAX_CHARS: usize = 44;

/// Escape for Telegram HTML parse mode. Job names, descriptions and
/// instructions are user/agent text; a stray `<` or `&` would otherwise make
/// Telegram reject the whole page.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut it = s.chars();
    let head: String = it.by_ref().take(max).collect();
    if it.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// What the job does, for a human. Owner-written jobs: the description.
/// Self-booked jobs: their own `do=`/`say=` text. Fallback: the name. First
/// non-empty line only, truncated to one phone line.
pub fn job_title(job: &CronJob) -> String {
    let self_booked = job.created_by.as_deref() == Some(SELF_SCHEDULE_AUTHOR);
    let candidate: Option<&str> = if self_booked {
        if job.notify_only {
            job.message.as_deref()
        } else {
            Some(job.prompt.as_str())
        }
    } else {
        job.description.as_deref()
    };
    let text = candidate
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(job.name.as_str());
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or(text);
    truncate_chars(first, TITLE_MAX_CHARS)
}

fn weekday_zh(d: chrono::Weekday) -> &'static str {
    ["一", "二", "三", "四", "五", "六", "日"][d.num_days_from_monday() as usize]
}

/// How often. A once-only job says just 「單次」: its time IS the 「下次」, and
/// printing it twice was what made every self-booked entry two lines longer.
pub fn schedule_label(job: &CronJob) -> String {
    match &job.schedule {
        Schedule::DailyAt(hhmm) => {
            if job.weekdays.is_empty() {
                format!("每天 {hhmm}")
            } else {
                let days: String = job
                    .weekdays
                    .iter()
                    .map(|d| match d {
                        1 => "一",
                        2 => "二",
                        3 => "三",
                        4 => "四",
                        5 => "五",
                        6 => "六",
                        7 => "日",
                        _ => "?",
                    })
                    .collect();
                format!("週{days} {hhmm}")
            }
        }
        Schedule::IntervalSeconds(s) => {
            if s % 3600 == 0 {
                format!("每 {} 小時", s / 3600)
            } else if s % 60 == 0 {
                format!("每 {} 分鐘", s / 60)
            } else {
                format!("每 {s} 秒")
            }
        }
        Schedule::MonthlyOn { day, at } => format!("每月 {day} 日 {at}"),
        Schedule::OnceAt(_) => "單次".to_string(),
    }
}

pub fn next_label(next: Option<DateTime<Utc>>, now: DateTime<Utc>, tz: &FixedOffset) -> String {
    let Some(next) = next else {
        return "（已停用）".to_string();
    };
    let n = next.with_timezone(tz);
    let today = now.with_timezone(tz).date_naive();
    let days = (n.date_naive() - today).num_days();
    let hm = n.format("%H:%M");
    match days {
        d if d < 0 => format!("已到期 {}（等補跑）", n.format("%m/%d %H:%M")),
        0 => format!("今天 {hm}"),
        1 => format!("明天 {hm}"),
        2..=6 => format!("週{} {hm}", weekday_zh(n.weekday())),
        _ if n.year() == today.year() => format!(
            "{}（{}）{hm}（{days} 天後）",
            n.format("%m/%d"),
            weekday_zh(n.weekday())
        ),
        _ => format!("{}（{}）{hm}", n.format("%Y-%m-%d"), weekday_zh(n.weekday())),
    }
}

/// Kind, one glyph + word: 🧠 when a model is woken, 💬 when it is text only.
pub fn mode_tag(job: &CronJob) -> &'static str {
    if job.maintenance.is_some() {
        "🧠 維護"
    } else if job.pipeline.is_some() {
        "🧠 pipeline"
    } else if job.notify_only {
        "💬 純文字"
    } else {
        "🧠 LLM"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobCategory {
    /// 🔁 fires on a schedule, again and again.
    Recurring,
    /// ⏱ fires once.
    OneOff,
    /// 📅 kage's reminders computed from the calendar — no job behind them.
    Calendar,
    /// 💬 posts text, no model.
    PlainText,
    /// 🧠 wakes a model.
    WakesModel,
}

impl JobCategory {
    /// Every category, in button order.
    pub const ALL: [JobCategory; 5] = [
        JobCategory::Recurring,
        JobCategory::OneOff,
        JobCategory::Calendar,
        JobCategory::PlainText,
        JobCategory::WakesModel,
    ];

    /// Short wire code for button data.
    pub fn code(self) -> &'static str {
        match self {
            JobCategory::Recurring => "rec",
            JobCategory::OneOff => "once",
            JobCategory::Calendar => "cal",
            JobCategory::PlainText => "txt",
            JobCategory::WakesModel => "llm",
        }
    }

    /// Inverse of [`Self::code`].
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.code() == code)
    }

    /// Glyph + word.
    pub fn label(self) -> &'static str {
        match self {
            JobCategory::Recurring => "🔁 定期",
            JobCategory::OneOff => "⏱ 一次性",
            JobCategory::Calendar => "📅 日曆自動",
            JobCategory::PlainText => "💬 純文字",
            JobCategory::WakesModel => "🧠 叫醒模型",
        }
    }

    /// Does a live job belong here. [`JobCategory::Calendar`] holds no jobs.
    pub fn includes(self, job: &CronJob) -> bool {
        let once = matches!(job.schedule, Schedule::OnceAt(_));
        match self {
            JobCategory::Recurring => !once,
            JobCategory::OneOff => once,
            JobCategory::Calendar => false,
            JobCategory::PlainText => job.notify_only,
            JobCategory::WakesModel => !job.notify_only,
        }
    }
}

/// The opening view's counts: when (🔁/⏱, each split 🧠/💬) and, when known,
/// kage's calendar reminders. Nothing else — the lists are one tap away.
pub fn summary_lines(jobs: &[&CronJob], calendar: Option<usize>) -> String {
    let split = |cat: JobCategory| -> String {
        let of: Vec<&&CronJob> = jobs.iter().filter(|j| cat.includes(j)).collect();
        let llm = of.iter().filter(|j| !j.notify_only).count();
        format!("{} {} 個（🧠 {llm}・💬 {}）\n", cat.label(), of.len(), of.len() - llm)
    };
    let mut s = split(JobCategory::Recurring);
    s.push_str(&split(JobCategory::OneOff));
    if let Some(n) = calendar {
        s.push_str(&format!("{} 未來 7 天 {n} 則（💬，跟著日曆變）\n", JobCategory::Calendar.label()));
    }
    s
}

/// The 📅 view: what kage will post from the calendar, soonest first. These
/// are computed, not stored — so the header says they follow the calendar.
pub fn render_planned(items: &[crate::calendar::Planned], tz: &FixedOffset) -> String {
    let mut s = format!(
        "📅 日曆自動提醒 · 未來 7 天 {} 則\n（kage 依日曆算出來的，不是排程任務；改了日曆會跟著變）\n",
        items.len()
    );
    if items.is_empty() {
        s.push_str("\n（沒有）\n");
    }
    for p in items {
        let t = p.at.with_timezone(tz);
        s.push_str(&format!(
            "\n<b>{}（{}）{}</b> 💬 {}\n",
            t.format("%m/%d"),
            weekday_zh(t.weekday()),
            t.format("%H:%M"),
            esc(&p.what)
        ));
    }
    s
}

/// Only what carries information: a model the job names itself (never the
/// merely inherited one), its 輕／中／重, a pipeline's chain, an explicit
/// effort, a time limit of its own, an HTML render. Empty for the common
/// case — and an empty string renders as nothing.
pub fn extras(job: &CronJob) -> String {
    use crate::bot::job_tier::{own_model, OwnModel};
    let mut parts: Vec<String> = Vec::new();
    match job.own_model() {
        OwnModel::Pinned(_, m) => parts.push(format!("模型 {m}")),
        OwnModel::Same => parts.push("模型 跟對話一樣".to_string()),
        OwnModel::Unset => {}
    }
    // The other kinds of job do not read the field.
    let one_turn = !job.notify_only && job.maintenance.is_none() && job.pipeline.is_none() && job.worklist.is_none();
    if let Some(tier) = job.tier.filter(|_| one_turn) {
        parts.push(format!("等級 {}", tier.label()));
    }
    if let Some(p) = &job.pipeline {
        let chain: Vec<&str> = p
            .stages
            .iter()
            .map(|s| match own_model(s.dispatcher, s.model.as_deref()) {
                OwnModel::Same => "預設",
                OwnModel::Pinned(..) | OwnModel::Unset => s.model.as_deref().unwrap_or("預設"),
            })
            .collect();
        parts.push(chain.join(" → "));
    }
    if let Some(e @ 1..=5) = job.effort {
        parts.push(format!("effort {e}"));
    }
    if let Some(limit) = crate::cron::own_limit(job) {
        parts.push(format!("時限 {}", crate::bot::job_limit::in_words(limit)));
    }
    if job.render_html {
        parts.push("📄 HTML".to_string());
    }
    if let Some(link) = &job.linked {
        parts.push(format!("📅 綁 {}", truncate_chars(&link.summary, 14)));
    }
    parts.join(" · ")
}

/// The「等待中」line of a one-off job kage is holding back (`held` is its
/// record in `state.waiting`), or the「開始前先等」line of one whose time has
/// not come yet but has `wait=` conditions. Empty otherwise.
pub fn waiting_line(job: &CronJob, held: Option<&WaitRecord>, tz: &FixedOffset) -> String {
    if job.fired_at.is_some() {
        return String::new();
    }
    let conds = job.wait.iter().map(|c| c.plain()).collect::<Vec<_>>().join("、");
    match held {
        Some(rec) => {
            let what = if !rec.reason.is_empty() {
                rec.reason.clone()
            } else if !conds.is_empty() {
                conds
            } else {
                "機器忙".to_string()
            };
            format!("⏳ 等待中（{} 起）：{what}", rec.since.with_timezone(tz).format("%m/%d %H:%M"))
        }
        None if !conds.is_empty() => format!("⏳ 開始前先等：{conds}"),
        None => String::new(),
    }
}

/// One job, three lines (a fourth when it waits), Telegram HTML. `next` is
/// the scheduler's own `next_due`, so the list can never disagree with what
/// will actually fire.
pub fn render_job_block(
    job: &CronJob,
    next: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    tz: &FixedOffset,
    held: Option<&WaitRecord>,
) -> String {
    let id = job
        .id
        .map(|i| format!("#{i}"))
        .unwrap_or_else(|| "#?".to_string());
    let title = esc(&job_title(job));
    let name = esc(&job.name);
    let when = if matches!(job.schedule, Schedule::OnceAt(_)) {
        format!("單次 → {}", next_label(next, now, tz))
    } else {
        format!("{} → {}", schedule_label(job), next_label(next, now, tz))
    };
    let extras = extras(job);
    let extras = if extras.is_empty() {
        String::new()
    } else {
        format!(" · {}", esc(&extras))
    };
    let waiting = waiting_line(job, held, tz);
    let waiting = if waiting.is_empty() { String::new() } else { format!("{}\n", esc(&waiting)) };
    format!(
        "\n<b>{id}</b> <b>{title}</b>\n<code>{name}</code>\n{when} · {}{extras}\n{waiting}",
        mode_tag(job)
    )
}

/// Render the recent history for one job in the requested timezone.
pub fn run_history(
    cron_root: &std::path::Path,
    job: &CronJob,
    tz: &FixedOffset,
) -> String {
    use crate::cron::runs::{self, RunStatus, RunTrigger};
    use std::fmt::Write as _;

    let records = match job.id.map(|id| runs::recent(cron_root, id)).transpose() {
        Ok(records) => records.unwrap_or_default(),
        Err(error) => {
            tracing::warn!(target: "kage::cron", job = job.name, "could not read run history: {error}");
            return "無法讀取執行紀錄\n".into();
        }
    };
    if records.is_empty() {
        return "還沒有執行紀錄\n".into();
    }

    let mut text = String::from("最近執行紀錄\n");
    for run in records {
        let time = run.started_at.with_timezone(tz).format("%m/%d %H:%M:%S");
        let status = match run.status {
            RunStatus::Succeeded => "✅ 成功",
            RunStatus::Failed => "❌ 失敗",
            RunStatus::TimedOut => "⏱ 逾時",
            RunStatus::Cancelled => "⏹ 取消",
        };
        let millis = (run.finished_at - run.started_at).num_milliseconds().max(0);
        let duration = if millis >= 60_000 {
            format!("{} 分 {} 秒", millis / 60_000, millis / 1_000 % 60)
        } else {
            format!("{:.1} 秒", millis as f64 / 1_000.0)
        };
        let manual = match run.trigger {
            RunTrigger::Scheduled => "",
            RunTrigger::Manual => " · 手動",
        };
        let _ = writeln!(text, "{time} · {status} · {duration}{manual}");
    }
    text
}

/// Group header for the global view (one group per agent).
pub fn group_header(agent: &str, count: usize) -> String {
    format!("\n<b>── {}（{count}）──</b>\n", esc(agent))
}

/// A firing the strip may mention.
pub struct Upcoming {
    /// When it fires (UTC).
    pub at: DateTime<Utc>,
    /// Which agent.
    pub agent: String,
    /// [`job_title`] of the job.
    pub title: String,
}

/// The line at the top: what fires in the next 24 hours, soonest first, at
/// most four spelled out. Empty (no line at all) when nothing is due — the
/// reader should not have to parse 「24 小時內 0 個」.
pub fn upcoming_strip(items: &[Upcoming], now: DateTime<Utc>, tz: &FixedOffset) -> String {
    let horizon = now + chrono::Duration::hours(24);
    let mut soon: Vec<&Upcoming> = items.iter().filter(|u| u.at <= horizon).collect();
    if soon.is_empty() {
        return String::new();
    }
    soon.sort_by_key(|u| u.at);
    let today = now.with_timezone(tz).date_naive();
    let shown: Vec<String> = soon
        .iter()
        .take(4)
        .map(|u| {
            let t = u.at.with_timezone(tz);
            let day_diff = (t.date_naive() - today).num_days();
            let day = match day_diff {
                0 => String::new(),
                1 => "明 ".to_string(),
                _ => format!("{} ", t.format("%m/%d")),
            };
            format!(
                "{day}{} {} {}",
                t.format("%H:%M"),
                esc(&u.agent),
                esc(&truncate_chars(&u.title, 10))
            )
        })
        .collect();
    let more = if soon.len() > 4 {
        format!("、另 {} 個", soon.len() - 4)
    } else {
        String::new()
    };
    format!("⏱ 24 小時內 {} 個：{}{more}\n", soon.len(), shown.join("、"))
}

/// A scheduled turn running (or queued) right now, for the `/joblist`
/// opening view.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    /// Agent doing the work.
    pub agent: String,
    /// When the turn began; `None` while it still waits in its lane.
    pub started: Option<DateTime<Utc>>,
    /// Human title of the job.
    pub title: String,
}

/// The cron flying board as display rows, oldest start first; turns still
/// queued go last. Everything comes from the board (captured when the job
/// took off and when it got its lane), not from the current schedule, so an
/// edit or removal made while a turn runs cannot move, hide or re-queue it.
pub fn collect_running(board: &[(String, crate::cron::lanes::Flight)], scope: Option<&str>) -> Vec<Running> {
    let mut out: Vec<Running> = board
        .iter()
        .filter(|(_, f)| scope.is_none_or(|a| a == f.agent))
        .map(|(_, f)| Running { agent: f.agent.clone(), started: f.started, title: f.title.clone() })
        .collect();
    out.sort_by_key(|r| (r.started.is_none(), r.started));
    out
}

/// The file an agent keeps at its repo root to say what comes next, one item
/// per line, next first. kage only reads it; the agent writes it.
pub const QUEUE_FILE: &str = "QUEUE.md";

/// Every in-scope agent's [`QUEUE_FILE`] as `(agent, items, modified)`. A
/// missing or unreadable file, or one without items, is left out: the
/// section appears only for agents that keep a queue. The modified time is
/// shown so a list nobody updated reads as old.
pub fn read_queues(
    agents: &[(String, std::path::PathBuf)],
    scope: Option<&str>,
    now: DateTime<Utc>,
) -> Vec<(String, Vec<String>, DateTime<Utc>)> {
    let mut out = Vec::new();
    for (name, repo) in agents {
        if scope.is_some_and(|s| s != name) {
            continue;
        }
        let path = repo.join(QUEUE_FILE);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let items = parse_queue(&text);
        if items.is_empty() {
            continue;
        }
        let mtime = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .map(DateTime::<Utc>::from)
            .unwrap_or(now);
        out.push((name.clone(), items, mtime));
    }
    out
}

/// Queue items from a `QUEUE.md`: frontmatter, blank lines, headings and
/// comments are skipped; a ticked checkbox (`- [x]`) is done, so skipped
/// too; list markers are stripped.
pub fn parse_queue(text: &str) -> Vec<String> {
    let mut lines = text.lines().peekable();
    while lines.peek().is_some_and(|l| l.trim().is_empty()) {
        lines.next();
    }
    if lines.peek().is_some_and(|l| l.trim() == "---") {
        lines.next();
        for l in lines.by_ref() {
            if l.trim() == "---" {
                break;
            }
        }
    }
    let mut out = Vec::new();
    for raw in lines {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("<!--") {
            continue;
        }
        if line.starts_with("- [x]") || line.starts_with("- [X]") {
            continue;
        }
        let item = strip_list_marker(line).trim();
        if !item.is_empty() {
            out.push(item.to_string());
        }
    }
    out
}

fn strip_list_marker(line: &str) -> &str {
    if matches!(line, "-" | "*" | "+") {
        return "";
    }
    for p in ["- [ ] ", "- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(p) {
            return rest;
        }
    }
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &line[digits..];
        for p in [". ", ") "] {
            if let Some(r) = rest.strip_prefix(p) {
                return r;
            }
        }
    }
    line
}

/// Most queue items listed before "…另 N 項".
const QUEUE_MAX_ITEMS: usize = 8;

fn clock(t: DateTime<Utc>, now: DateTime<Utc>, tz: &FixedOffset) -> String {
    let local = t.with_timezone(tz);
    if local.date_naive() == now.with_timezone(tz).date_naive() {
        local.format("%H:%M").to_string()
    } else {
        local.format("%m/%d %H:%M").to_string()
    }
}

fn elapsed_label(started: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let mins = (now - started).num_minutes().max(0);
    if mins >= 60 {
        format!("已 {} 小時 {} 分", mins / 60, mins % 60)
    } else {
        format!("已 {mins} 分")
    }
}

/// Longest the 正在跑 / 接下來 block may get. It shares one Telegram message
/// (4096) with the rest of the opening view, so it is cut at a line boundary
/// well before that, with a pointer to the per-topic views.
pub const NOW_SECTION_MAX_CHARS: usize = 1500;

/// The 正在跑 / 接下來 block; every line ends with `\n`. Never longer than
/// [`NOW_SECTION_MAX_CHARS`]. Text inside is HTML-escaped and the headers are
/// bold, so any message carrying the block goes out as HTML as written —
/// without a closing tag the sender would treat it as prose and escape the
/// already-escaped text again.
pub fn render_now_section(
    running: &[Running],
    queues: &[(String, Vec<String>, DateTime<Utc>)],
    show_agent: bool,
    now: DateTime<Utc>,
    tz: &FixedOffset,
) -> String {
    let mut out = String::new();
    if running.is_empty() {
        out.push_str("<b>▶ 正在跑的排程</b>：沒有\n");
    } else {
        out.push_str(&format!("<b>▶ 正在跑的排程</b> {} 個\n", running.len()));
        for r in running {
            let who = if show_agent { format!("<b>{}</b> ", esc(&r.agent)) } else { String::new() };
            let title = esc(&truncate_chars(&r.title, TITLE_MAX_CHARS));
            match r.started {
                Some(t) => out.push_str(&format!(
                    "・{who}{} 起（{}）{title}\n",
                    clock(t, now, tz),
                    elapsed_label(t, now)
                )),
                None => out.push_str(&format!("・{who}排隊中 {title}\n")),
            }
        }
    }
    for (agent, items, mtime) in queues {
        if items.is_empty() {
            continue;
        }
        let stamp = format!("{} 更新", clock(*mtime, now, tz));
        if show_agent {
            out.push_str(&format!("<b>📝 接下來</b>（{} · {stamp}）\n", esc(agent)));
        } else {
            out.push_str(&format!("<b>📝 接下來</b>（{stamp}）\n"));
        }
        for (i, item) in items.iter().take(QUEUE_MAX_ITEMS).enumerate() {
            out.push_str(&format!("{}. {}\n", i + 1, esc(&truncate_chars(item, TITLE_MAX_CHARS))));
        }
        if items.len() > QUEUE_MAX_ITEMS {
            out.push_str(&format!("…另 {} 項\n", items.len() - QUEUE_MAX_ITEMS));
        }
    }
    cap_lines(out, NOW_SECTION_MAX_CHARS)
}

/// Keep whole lines while the text fits `max` chars, then say the rest is in
/// the per-topic views. Lines are self-contained HTML, so cutting between
/// them never leaves a tag open.
fn cap_lines(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    const MORE: &str = "…（太長，其餘到各 agent 話題裡打 /joblist 看）\n";
    let budget = max - MORE.chars().count();
    let mut out = String::new();
    let mut used = 0;
    for line in text.split_inclusive('\n') {
        let n = line.chars().count();
        if used + n > budget {
            break;
        }
        out.push_str(line);
        used += n;
    }
    out.push_str(MORE);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz() -> FixedOffset {
        crate::cron::taipei_offset()
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn job(name: &str) -> CronJob {
        CronJob {
            id: Some(7),
            name: name.to_string(),
            schedule: Schedule::DailyAt("08:30".into()),
            agent: "財務".into(),
            prompt: "## 第 0 步\n讀任務清單索引…".into(),
            notify_only: false,
            message: None,
            weekdays: vec![],
            enabled: true,
            created_by: Some("管理員".into()),
            description: Some("專案簡報（任務清單索引 優先）".into()),
            dispatcher: None,
            model: None,
            effort: None,
            tier: None,
            limit_minutes: None,
            render_model: None,
            maintenance: None,
            pipeline: None,
            worklist: None,
            fired_at: None,
            render_html: false,
            linked: None,
            ack: None,
            picks: Vec::new(),
            requested_by: None,
            wait: Vec::new(),
        }
    }

    #[test]
    fn title_is_the_owners_description_for_owner_jobs() {
        assert_eq!(job_title(&job("x")), "專案簡報（任務清單索引 優先）");
    }

    #[test]
    fn title_is_the_booked_instruction_for_self_scheduled_jobs() {
        // 「財務 自己排的後續任務」 tells the reader nothing; the instruction
        // the agent wrote for itself is the whole point of the entry.
        let mut j = job("self-財務-1102-1930");
        j.created_by = Some(SELF_SCHEDULE_AUTHOR.into());
        j.description = Some("財務 自己排的後續任務".into());
        j.prompt = "重跑第二棒並把補完的週報傳給 Owner".into();
        assert_eq!(job_title(&j), "重跑第二棒並把補完的週報傳給 Owner");
    }

    #[test]
    fn title_is_the_text_for_say_reminders() {
        let mut j = job("self-健康-1103-0900");
        j.created_by = Some(SELF_SCHEDULE_AUTHOR.into());
        j.notify_only = true;
        j.prompt = String::new();
        j.message = Some("10:30 會議，光點路會場".into());
        assert_eq!(job_title(&j), "10:30 會議，光點路會場");
    }

    #[test]
    fn title_falls_back_to_the_name_and_truncates_long_text() {
        let mut j = job("sample-brief-open-0830");
        j.description = None;
        assert_eq!(job_title(&j), "sample-brief-open-0830");
        j.description = Some("一".repeat(60));
        let t = job_title(&j);
        assert_eq!(t.chars().count(), TITLE_MAX_CHARS + 1, "44 chars + ellipsis");
        assert!(t.ends_with('…'));
    }

    #[test]
    fn next_label_speaks_like_a_person() {
        let now = at("2026-10-23T05:40:00Z");
        assert_eq!(next_label(Some(at("2026-10-23T12:00:00Z")), now, &tz()), "今天 20:00");
        assert_eq!(next_label(Some(at("2026-10-24T00:30:00Z")), now, &tz()), "明天 08:30");
        assert_eq!(next_label(Some(at("2026-10-26T01:00:00Z")), now, &tz()), "週一 09:00");
        assert_eq!(
            next_label(Some(at("2026-11-16T04:30:00Z")), now, &tz()),
            "11/16（一）12:30（24 天後）"
        );
        assert_eq!(
            next_label(Some(at("2027-01-10T01:00:00Z")), now, &tz()),
            "2027-01-10（日）09:00"
        );
        assert_eq!(next_label(Some(at("2026-10-22T01:00:00Z")), now, &tz()), "已到期 10/22 09:00（等補跑）");
        assert_eq!(next_label(None, now, &tz()), "（已停用）");
    }

    #[test]
    fn once_jobs_say_once_and_recurring_jobs_say_how_often() {
        let mut j = job("a");
        assert_eq!(schedule_label(&j), "每天 08:30");
        j.weekdays = vec![1, 2, 3, 4, 5];
        assert_eq!(schedule_label(&j), "週一二三四五 08:30");
        j.schedule = Schedule::OnceAt("2026-11-02T19:30".into());
        assert_eq!(schedule_label(&j), "單次");
        j.schedule = Schedule::MonthlyOn {
            day: 10,
            at: "09:00".into(),
        };
        assert_eq!(schedule_label(&j), "每月 10 日 09:00");
    }

    #[test]
    fn extras_are_empty_unless_something_is_pinned() {
        let mut j = job("a");
        assert_eq!(extras(&j), "", "inherited model is not information");
        j.effort = Some(5);
        j.render_html = true;
        assert_eq!(extras(&j), "effort 5 · 📄 HTML");
    }

    /// How a job's model was chosen can be read off the list.
    #[test]
    fn extras_say_which_tier_and_which_model_a_job_asks_for() {
        use crate::bot::job_tier::JobTier;
        use crate::config::DispatcherKind;
        let heavy = CronJob { tier: Some(JobTier::Heavy), ..job("a") };
        assert_eq!(extras(&heavy), "等級 重");
        let same = CronJob { model: Some("same".into()), dispatcher: Some(DispatcherKind::Codex), ..heavy.clone() };
        assert_eq!(extras(&same), "模型 跟對話一樣 · 等級 重");
        let pinned = CronJob { model: Some("opus".into()), dispatcher: Some(DispatcherKind::Claude), ..job("a") };
        assert_eq!(extras(&pinned), "模型 opus");
        let half = CronJob { model: Some("opus".into()), ..job("a") };
        assert_eq!(extras(&half), "", "kage ignores half a pair");
        // Jobs that do not read `tier:`.
        let say = CronJob { notify_only: true, ..heavy.clone() };
        let nightly = CronJob { maintenance: Some(Default::default()), ..heavy.clone() };
        let stages = CronJob {
            pipeline: Some(serde_yaml::from_str("stages:\n- { prompt: p, model: same }\n- { prompt: p, dispatcher: claude, model: opus }\n- { prompt: p }\n").unwrap()),
            ..heavy.clone()
        };
        let list = CronJob { worklist: Some(serde_yaml::from_str("file: list.json\ndeadline: \"23:59\"\n").unwrap()), ..heavy };
        assert_eq!([extras(&say), extras(&nightly), extras(&list)], ["", "", ""]);
        assert_eq!(extras(&stages), "預設 → opus → 預設");
    }

    #[test]
    fn the_time_limit_is_shown_only_when_the_job_has_one_that_counts() {
        let with = |limit: serde_yaml::Value| CronJob { limit_minutes: Some(limit), ..job("a") };
        assert_eq!(extras(&with(180.into())), "時限 3 小時");
        assert_eq!(extras(&with(45.into())), "時限 45 分鐘");
        let block = render_job_block(&with(180.into()), None, at("2026-10-23T05:40:00Z"), &tz(), None);
        assert!(block.contains("🧠 LLM · 時限 3 小時"), "{block}");
        assert_eq!(extras(&with(5.into())), "", "out of range: the job runs with the default");
        // Nothing to time, or timed by something else.
        let say = CronJob { notify_only: true, ..with(180.into()) };
        assert_eq!(extras(&say), "");
        let nightly = CronJob { maintenance: Some(Default::default()), ..with(180.into()) };
        assert_eq!(extras(&nightly), "");
    }

    #[test]
    fn block_has_three_lines_and_escapes_html() {
        let now = at("2026-10-23T05:40:00Z");
        let mut j = job("a<b>");
        j.description = Some("查 A&B".into());
        let block = render_job_block(&j, Some(at("2026-10-24T00:30:00Z")), now, &tz(), None);
        assert_eq!(
            block,
            "\n<b>#7</b> <b>查 A&amp;B</b>\n<code>a&lt;b&gt;</code>\n每天 08:30 → 明天 08:30 · 🧠 LLM\n"
        );
        j.schedule = Schedule::OnceAt("2026-11-02T19:30".into());
        let block = render_job_block(&j, Some(at("2026-11-02T11:30:00Z")), now, &tz(), None);
        assert!(block.contains("單次 → 11/02（一）19:30（10 天後） · 🧠 LLM"), "{block}");
    }

    #[test]
    fn a_held_one_off_says_since_when_and_what_it_still_waits_for() {
        use crate::cron::ready::WaitCond;
        let mut j = job("relay");
        j.schedule = Schedule::OnceAt("2026-11-28T22:00".into());
        assert_eq!(waiting_line(&j, None, &tz()), "", "沒有條件、沒被擋＝不多一行");
        j.wait = vec![WaitCond::File("/tmp/<done>".into()), WaitCond::Idle("寫手".into())];
        assert_eq!(
            waiting_line(&j, None, &tz()),
            "⏳ 開始前先等：檔案 /tmp/<done> 出現、寫手 沒在忙",
            "還沒到點：列出條件"
        );
        let held = WaitRecord { since: at("2026-11-28T14:05:00Z"), noticed: false, reason: "#9 跑完、CPU 壓力 70.0%（上限 60%）".into() };
        assert_eq!(
            waiting_line(&j, Some(&held), &tz()),
            "⏳ 等待中（11/28 22:05 起）：#9 跑完、CPU 壓力 70.0%（上限 60%）",
            "被擋了：從幾點起、上一次看還缺什麼"
        );
        let old = WaitRecord { reason: String::new(), ..held.clone() };
        assert_eq!(
            waiting_line(&j, Some(&old), &tz()),
            "⏳ 等待中（11/28 22:05 起）：檔案 /tmp/<done> 出現、寫手 沒在忙",
            "沒記原因的舊紀錄：退回列條件"
        );
        j.wait.clear();
        assert_eq!(waiting_line(&j, Some(&old), &tz()), "⏳ 等待中（11/28 22:05 起）：機器忙", "只有容量閘擋");
        j.wait = vec![WaitCond::Job(3)];
        j.fired_at = Some("2026-11-28T22:30:00+08:00".into());
        assert_eq!(waiting_line(&j, None, &tz()), "", "已經觸發的不再說要等");

        let now = at("2026-11-28T14:20:00Z");
        j.fired_at = None;
        let block = render_job_block(&j, Some(at("2026-11-28T14:25:00Z")), now, &tz(), Some(&held));
        assert!(
            block.ends_with("\n⏳ 等待中（11/28 22:05 起）：#9 跑完、CPU 壓力 70.0%（上限 60%）\n"),
            "清單卡片第四行：{block}"
        );
        j.wait = vec![WaitCond::File("/tmp/<x>".into())];
        let block = render_job_block(&j, None, now, &tz(), None);
        assert!(block.contains("檔案 /tmp/&lt;x&gt; 出現"), "要跳脫 HTML：{block}");
    }

    #[test]
    fn upcoming_strip_lists_soonest_first_caps_at_four_and_is_absent_when_empty() {
        let now = at("2026-10-23T05:40:00Z"); // 13:40 Taipei
        let mk = |s: &str, agent: &str, title: &str| Upcoming {
            at: at(s),
            agent: agent.into(),
            title: title.into(),
        };
        let items = vec![
            mk("2026-10-24T00:30:00Z", "財務", "專案簡報（任務清單索引 優先）"),
            mk("2026-10-23T12:00:00Z", "財務", "進度總結"),
            mk("2026-10-23T14:00:00Z", "Jobs", "夜間維護"),
            mk("2026-10-23T22:00:00Z", "總管", "提醒"),
            mk("2026-10-24T05:00:00Z", "旅遊", "行程"),
            mk("2026-10-30T05:00:00Z", "健康", "下週的事"),
        ];
        let s = upcoming_strip(&items, now, &tz());
        assert_eq!(
            s,
            "⏱ 24 小時內 5 個：20:00 財務 進度總結、22:00 Jobs 夜間維護、明 06:00 總管 提醒、明 08:30 財務 專案簡報（任務清單索…、另 1 個\n"
        );
        let nothing_soon = vec![mk("2026-10-30T05:00:00Z", "健康", "x")];
        assert_eq!(upcoming_strip(&nothing_soon, now, &tz()), "", "no line at all when nothing is due");
    }

    #[test]
    fn categories_split_when_and_what_without_double_counting() {
        let daily = job("daily");
        let mut once = job("once");
        once.schedule = Schedule::OnceAt("2026-11-02T19:30:00+08:00".into());
        let mut say = job("say");
        say.schedule = Schedule::OnceAt("2026-11-03T09:00:00+08:00".into());
        say.notify_only = true;
        let jobs = [&daily, &once, &say];
        let count = |cat: JobCategory| jobs.iter().filter(|j| cat.includes(j)).count();
        assert_eq!((count(JobCategory::Recurring), count(JobCategory::OneOff)), (1, 2), "when: every job once");
        assert_eq!((count(JobCategory::WakesModel), count(JobCategory::PlainText)), (2, 1), "what: every job once");
        assert_eq!(count(JobCategory::Calendar), 0, "no job is a calendar reminder");
        for cat in JobCategory::ALL {
            assert_eq!(JobCategory::from_code(cat.code()), Some(cat));
        }
        assert_eq!(mode_tag(&say), "💬 純文字");
        assert_eq!(mode_tag(&daily), "🧠 LLM");
        let summary = summary_lines(&jobs, Some(4));
        assert_eq!(
            summary,
            "🔁 定期 1 個（🧠 1・💬 0）\n⏱ 一次性 2 個（🧠 1・💬 1）\n📅 日曆自動 未來 7 天 4 則（💬，跟著日曆變）\n"
        );
        assert!(!summary_lines(&jobs, None).contains("📅"), "no calendar line where it does not apply");
    }

    #[test]
    fn planned_view_lists_times_and_says_it_follows_the_calendar() {
        let items = vec![
            crate::calendar::Planned { at: at("2026-10-29T09:00:00Z"), what: "開始前提醒：10/29（四）18:00–20:00 讀書會".into() },
            crate::calendar::Planned { at: at("2026-10-26T13:00:00Z"), what: "明天 10/27（二）的行程（2 筆）".into() },
        ];
        let v = render_planned(&items, &tz());
        assert!(v.starts_with("📅 日曆自動提醒 · 未來 7 天 2 則"), "{v}");
        assert!(v.contains("改了日曆會跟著變"), "{v}");
        assert!(v.contains("<b>10/29（四）17:00</b> 💬 開始前提醒"), "{v}");
        assert!(v.contains("<b>10/26（一）21:00</b> 💬 明天 10/27"), "{v}");
        assert!(render_planned(&[], &tz()).contains("（沒有）"));
    }

    // ---- 正在跑 / 接下來 ----

    #[test]
    fn parse_queue_skips_frontmatter_comments_and_strips_markers() {
        let text = "\n---\ntitle: x\n---\n# 標題\n\n<!-- note -->\n- 一\n* 二\n+ 三\n1. 四\n2) 五\n- [ ] 六\n- [x] 七\n- [X] 八\n- \n純文字\n";
        assert_eq!(parse_queue(text), vec!["一", "二", "三", "四", "五", "六", "純文字"]);
    }

    #[test]
    fn read_queues_keeps_scope_skips_missing_and_empty_and_reports_mtime() {
        let root = tempfile::tempdir().unwrap();
        let mk = |name: &str, body: Option<&str>| {
            let dir = root.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if let Some(b) = body {
                std::fs::write(dir.join(QUEUE_FILE), b).unwrap();
            }
            (name.to_string(), dir)
        };
        let agents = vec![mk("總管", Some("- 下一棒\n- 再下一棒\n")), mk("財務", None), mk("旅遊", Some("# 空\n"))];
        let stamp = at("2026-01-02T02:30:00Z");
        std::fs::File::options()
            .write(true)
            .open(agents[0].1.join(QUEUE_FILE))
            .unwrap()
            .set_modified(stamp.into())
            .unwrap();
        let now = at("2026-01-02T04:00:00Z");

        let all = read_queues(&agents, None, now);
        assert_eq!(all, vec![("總管".to_string(), vec!["下一棒".to_string(), "再下一棒".to_string()], stamp)]);
        assert!(read_queues(&agents, Some("財務"), now).is_empty(), "scope must keep other agents' queues out");
        assert_eq!(read_queues(&agents, Some("總管"), now).len(), 1);
    }

    #[test]
    fn parse_queue_without_frontmatter_keeps_order() {
        assert_eq!(parse_queue("- b\n- a\n"), vec!["b", "a"]);
        assert!(parse_queue("# only heading\n\n").is_empty());
    }

    fn flight(agent: &str, took_off: &str, started: Option<&str>, title: &str) -> crate::cron::lanes::Flight {
        crate::cron::lanes::Flight { job_id: None, took_off: at(took_off), started: started.map(at), agent: agent.into(), title: title.into() }
    }

    #[test]
    fn collect_running_tells_started_from_queued_and_sorts() {
        let board = vec![
            ("a".to_string(), flight("總管", "2026-01-02T02:30:00Z", Some("2026-01-02T02:31:00Z"), "甲")),
            ("b".to_string(), flight("財務", "2026-01-02T02:30:00Z", None, "乙")),
            ("c".to_string(), flight("總管", "2026-01-02T02:20:00Z", Some("2026-01-02T02:30:00Z"), "丙")),
        ];
        let got = collect_running(&board, None);
        let shape: Vec<(&str, Option<DateTime<Utc>>, &str)> =
            got.iter().map(|r| (r.agent.as_str(), r.started, r.title.as_str())).collect();
        assert_eq!(
            shape,
            vec![
                ("總管", Some(at("2026-01-02T02:30:00Z")), "丙"),
                ("總管", Some(at("2026-01-02T02:31:00Z")), "甲"),
                ("財務", None, "乙"),
            ]
        );
        let scoped = collect_running(&board, Some("財務"));
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].agent, "財務");
    }

    #[test]
    fn collect_running_uses_what_the_board_captured() {
        // The job may have been edited or removed since; the board is what ran.
        let board = vec![("renamed".to_string(), flight("旅遊", "2026-01-02T02:30:00Z", Some("2026-01-02T02:31:00Z"), "起飛時的標題"))];
        let got = collect_running(&board, Some("旅遊"));
        assert_eq!((got[0].agent.as_str(), got[0].title.as_str()), ("旅遊", "起飛時的標題"));
        assert_eq!(got[0].started, Some(at("2026-01-02T02:31:00Z")));
        assert!(collect_running(&board, Some("總管")).is_empty());
    }

    #[test]
    fn render_now_section_empty_says_nobody() {
        let now = at("2026-01-02T04:00:00Z");
        assert_eq!(render_now_section(&[], &[], true, now, &tz()), "<b>▶ 正在跑的排程</b>：沒有\n");
    }

    #[test]
    fn render_now_section_lines_agent_names_and_durations() {
        let now = at("2026-01-02T04:00:00Z"); // 12:00 Taipei
        let run = |agent: &str, started: Option<&str>, title: &str| Running {
            agent: agent.into(),
            started: started.map(at),
            title: title.into(),
        };
        let running = vec![
            run("總管", Some("2026-01-02T03:48:00Z"), "標題"),
            run("旅遊", Some("2026-01-02T02:55:00Z"), "長的"),
            run("旅遊", Some("2026-01-01T03:00:00Z"), "昨天的"),
            run("財務", None, "簡報"),
        ];
        let g = render_now_section(&running, &[], true, now, &tz());
        assert!(g.starts_with("<b>▶ 正在跑的排程</b> 4 個\n"), "{g}");
        assert!(g.contains("・<b>總管</b> 11:48 起（已 12 分）標題\n"), "{g}");
        assert!(g.contains("・<b>旅遊</b> 10:55 起（已 1 小時 5 分）長的\n"), "{g}");
        assert!(g.contains("・<b>旅遊</b> 01/01 11:00 起（已 25 小時 0 分）昨天的\n"), "{g}");
        assert!(g.contains("・<b>財務</b> 排隊中 簡報\n"), "{g}");
        let t = render_now_section(&running, &[], false, now, &tz());
        assert!(!t.contains("<b>總管</b>") && !t.contains("<b>財務</b>"), "{t}");
        assert!(t.contains("・11:48 起（已 12 分）標題\n"), "{t}");
    }

    #[test]
    fn render_now_section_escapes_agent_and_title() {
        let now = at("2026-01-02T04:00:00Z");
        let running = vec![Running { agent: "a<b".into(), started: None, title: "x<y>&".into() }];
        let out = render_now_section(&running, &[("q<".into(), vec!["i<j".into()], now)], true, now, &tz());
        assert!(out.contains("<b>a&lt;b</b>") && out.contains("x&lt;y&gt;&amp;") && out.contains("i&lt;j"));
        assert!(out.contains("q&lt;"));
        assert!(!out.contains("a<b"));
    }

    #[test]
    fn render_now_section_is_capped_at_whole_lines() {
        let now = at("2026-01-02T04:00:00Z");
        let long = "長".repeat(60);
        let queues: Vec<(String, Vec<String>, DateTime<Utc>)> =
            (0..12).map(|i| (format!("agent{i}"), vec![long.clone(); 8], now)).collect();
        let out = render_now_section(&[], &queues, true, now, &tz());
        assert!(out.chars().count() <= NOW_SECTION_MAX_CHARS, "{}", out.chars().count());
        assert!(out.starts_with("<b>▶ 正在跑的排程</b>：沒有\n"));
        assert!(out.ends_with("…（太長，其餘到各 agent 話題裡打 /joblist 看）\n"), "{out}");
        assert!(out.contains("<b>📝 接下來</b>（agent0 · 12:00 更新）\n"));
        // Cut between lines: every line but the pointer is a whole item line.
        for line in out.lines().filter(|l| l.starts_with(char::is_numeric)) {
            assert!(line.ends_with('…'), "item lines are kept whole: {line}");
        }
        // Short sections are untouched.
        let short = render_now_section(&[], &queues[..1], true, now, &tz());
        assert!(!short.contains("太長"));
    }

    #[test]
    fn render_now_section_queue_caps_at_eight_and_has_heading_forms() {
        let now = at("2026-01-02T04:00:00Z");
        let items: Vec<String> = (1..=10).map(|i| format!("項目{i}")).collect();
        let q = vec![("總管".to_string(), items, at("2026-01-02T02:30:00Z"))];
        let g = render_now_section(&[], &q, true, now, &tz());
        assert!(g.contains("<b>📝 接下來</b>（總管 · 10:30 更新）\n1. 項目1\n"), "{g}");
        assert!(g.contains("8. 項目8\n…另 2 項\n"));
        assert!(!g.contains("9. 項目9"));
        let t = render_now_section(&[], &q, false, now, &tz());
        assert!(t.contains("<b>📝 接下來</b>（10:30 更新）\n"), "{t}");
        assert!(!render_now_section(&[], &[], true, now, &tz()).contains("📝 接下來"));
    }

    #[test]
    fn a_topic_view_with_the_section_goes_out_as_html_unchanged() {
        // A topic view with no other markup: without a closing tag the sender
        // would treat the text as prose and escape `&amp;` a second time.
        let now = at("2026-01-02T04:00:00Z");
        let section = render_now_section(&[], &[("總管".into(), vec!["A & B".into()], now)], false, now, &tz());
        let msg = format!("📋 總管 目前沒有進行中的排程。在這裡打 /job 來新增。\n{section}");
        let sent = crate::bot::outbound::finalize_with(&msg, &std::collections::HashMap::new());
        assert!(sent.html);
        assert_eq!(sent.text, msg, "must pass through as written");
        assert!(sent.text.contains("1. A &amp; B\n"));
    }

    // ---- call-site guards ----

    /// Source before its `#[cfg(test)]`, closed block comments and `//` comment
    /// lines removed.
    fn live_source(src: &str) -> String {
        let cut = src.find(&["#[cfg(", "test)]"].concat()).unwrap_or(src.len());
        // Closed block comments go; an unclosed opener is part of a string
        // (a glob such as `dir/*.yaml`) and stays.
        let (open, close) = (["/", "*"].concat(), ["*", "/"].concat());
        let mut code = String::new();
        let mut rest = &src[..cut];
        while let Some(a) = rest.find(&open) {
            let Some(b) = rest[a..].find(&close) else { break };
            code.push_str(&rest[..a]);
            rest = &rest[a + b + 2..];
        }
        code.push_str(rest);
        code.lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn body_of<'a>(src: &'a str, head: &str) -> &'a str {
        let start = src.find(head).unwrap_or_else(|| panic!("{head} missing"));
        let rest = &src[start + head.len()..];
        let end = ["\nfn ", "\nasync fn "].iter().filter_map(|n| rest.find(n)).min().unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn handler_wires_the_now_section_into_all_three_outputs() {
        let src = live_source(include_str!("teloxide_runner.rs"));
        let body = body_of(&src, &["async fn handle_joblist", "_command("].concat());
        assert_eq!(body.matches(&["joblist_now", "_section("].concat()).count(), 1);
        // The view's own scope must be what is passed.
        assert!(body.contains(&["joblist_now_section(services, ", "scope_agent.as_deref(),"].concat()));
        assert!(body.matches(&["{now", "_section}"].concat()).count() >= 2);
        assert!(body.contains(&["push_str(&now", "_section)"].concat()));
        // The reply lands in a topic every member reads: interactive turns
        // (who is talking to which agent, possibly in private) stay out.
        assert!(!body.contains(&["in_flight.", "snapshot("].concat()));
    }

    #[test]
    fn every_list_hands_the_waiting_record_to_the_block() {
        let src = live_source(include_str!("teloxide_runner.rs"));
        let needle = ["joblist_view::render_job_block(", "job, next, now, tz, store.state.waiting.get(&job.name))"].concat();
        assert!(body_of(&src, "fn job_list_entries(").contains(&needle), "排程清單要把等待紀錄交給卡片");
        let needle = ["joblist_view::render_job_block(", "job, None, now, &tz, guard.state.waiting.get(&job.name))"].concat();
        assert!(src.contains(&needle), "已停用清單也一樣");
    }

    #[test]
    fn now_section_helper_reads_queue_and_uses_the_pure_functions() {
        let src = live_source(include_str!("teloxide_runner.rs"));
        let body = body_of(&src, &["fn joblist_now", "_section("].concat());
        for needle in [
            ["read_queues(&agents, ", "scope, now)"].concat(),
            ["collect_running(&board, ", "scope)"].concat(),
            ["render_now", "_section(&running, &queues, scope.is_none(), "].concat(),
            ["services.cron_flying", ".snapshot()"].concat(),
        ] {
            assert!(body.contains(&needle), "helper must call {needle}");
        }
    }

    /// ✖ 關閉 under every /joblist message: paged lists all go out through one
    /// sender that adds it; the two single-message views add it themselves,
    /// outside the owner-only rows, and attach it to the request.
    #[test]
    fn every_joblist_exit_carries_the_close_button() {
        let src = live_source(include_str!("teloxide_runner.rs"));
        let squash = |s: &str| s.split_whitespace().collect::<String>();
        let pages_sender = ["send_joblist", "_pages("].concat();
        let close_all = ["joblist_pager::with_close", "_row(pages)"].concat();
        assert!(body_of(&src, "async fn send_joblist_pages(").contains(&close_all), "paged lists add ✖ 關閉");
        assert!(body_of(&src, "async fn send_pages_in_thread(").contains(&pages_sender), "⏸ pages go through the same sender");
        assert!(body_of(&src, "async fn send_paused_list(").contains(&["send_pages", "_in_thread("].concat()));
        let done = body_of(&src, "async fn send_done_list(");
        assert!(done.contains(&pages_sender), "📁 pages go through the same sender");
        assert!(!done.contains(&["reply_in_thread(bot, Some(origin), ", "text)"].concat()), "📁 pages must not go out text-only");
        assert_eq!(body_of(&src, "async fn send_job_category(").matches(&pages_sender).count(), 2, "📅 and the category lists");
        // An empty slice is a view of the list too: its "目前沒有" goes out with
        // ✖ 關閉. Text-only replies are left for the scheduler-down error.
        let note = ["send_joblist", "_note("].concat();
        for f in ["async fn send_job_category(", "async fn send_paused_list(", "async fn send_done_list("] {
            let body = body_of(&src, f);
            assert_eq!(body.matches(&note).count(), 1, "{f}: the empty view goes out with ✖ 關閉");
            for (at, _) in body.match_indices("reply_in_thread(") {
                assert!(body[at..].starts_with("reply_in_thread(bot, Some(origin), \"⚠ cron scheduler 未啟動\""), "{f}: a list view sent text-only");
            }
        }
        assert!(body_of(&src, "async fn send_joblist_note(").contains(&pages_sender), "the note goes through the page sender");

        let handler = body_of(&src, &["async fn handle_joblist", "_command("].concat());
        let close = ["rows.push(crate::bot::joblist_pager::close", "_row());"].concat();
        assert_eq!(handler.matches(&pages_sender).count(), 1, "the member's full list is paged");
        // Empty view: everyone gets ✖ 關閉, so it sits after the owner-only block.
        let empty = &handler[handler.find("if visible.is_empty() {").expect("empty view")..];
        let empty = &empty[..empty.find("return;").expect("empty view returns")];
        let push_at = empty.find(&close).expect("empty view lacks ✖ 關閉");
        let owner_at = empty.find("if caller_is_owner {").expect("owner-only rows");
        assert!(owner_at < push_at, "✖ 關閉 is the bottom row");
        let between = &empty[owner_at..push_at];
        assert_eq!(between.matches('{').count(), between.matches('}').count(), "✖ 關閉 must not be owner-only here");
        let attach = squash(&[".send(msg.chat.id, empty_text)", ".reply_to_message_id(msg.id)", ".reply_markup(InlineKeyboard", "Markup::new(rows));"].concat());
        assert!(squash(&empty[push_at..]).contains(&attach), "the rows must be attached unconditionally");
        // Owner summary: below 🔄 重新載入, before the send.
        let summary = &handler[handler.find(&["summary", "_lines("].concat()).expect("summary")..];
        let reload_at = summary.find(&["JobReloadCallback::to", "_data()"].concat()).expect("reload row");
        let push_at = summary.find(&close).expect("owner summary lacks ✖ 關閉");
        let send_at = summary.find(".send(msg.chat.id, text)").expect("summary send");
        assert!(reload_at < push_at && push_at < send_at, "✖ 關閉 is the last row of the summary");
    }

    /// Pressing ✖ 關閉 follows the same owner rule as every other /joblist
    /// button, and only removes the message — no job is touched.
    #[test]
    fn close_press_is_owner_gated_and_only_removes_the_message() {
        let src = live_source(include_str!("teloxide_runner.rs"));
        let handler = body_of(&src, "async fn handle_callback_query(");
        // The function-level wall (4-space indent), not a branch's own check.
        let wall_needle = "\n    if !is_owner(chat_id, user_id, &services) {\n";
        assert_eq!(handler.matches(wall_needle).count(), 1, "one owner wall");
        let wall = handler.find(wall_needle).unwrap();
        let route = ["JobCloseCallback::from", "_data(data)"].concat();
        assert_eq!(handler.matches(&route).count(), 1, "✖ 關閉 routed once");
        let at = handler.find(&route).unwrap();
        assert!(at > wall, "✖ 關閉 must sit behind the owner wall like the other /joblist buttons");
        let branch = &handler[at..];
        let branch = &branch[..branch.find("return Ok(());").expect("branch returns")];
        assert!(branch.contains(&["close_joblist", "_message(&bot, m.chat.id, m.id)"].concat()), "press must reach the close helper");
        assert!(!branch.contains("cron_store"), "closing must not touch any job");
        let helper = body_of(&src, "async fn close_joblist_message(\n");
        assert!(!helper.contains("cron_store"));
        assert!(helper.contains(&["close_joblist_message_within(bot, chat_id, message_id, ", "JOBLIST_CLOSE_BUDGET)"].concat()), "the press path is bounded");
        assert!(!body_of(&src, "async fn close_joblist_message_within(").contains("cron_store"));
    }

    #[test]
    fn main_shares_one_flying_board_between_services_and_scheduler() {
        let src = live_source(include_str!("../main.rs"));
        assert!(src.contains(&[".with_flying_", "board(cron_flying)"].concat()));
        assert!(src.contains(&["cron_flying: cron_flying", ".clone()"].concat()));
    }
}
