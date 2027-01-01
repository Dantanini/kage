
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// What `/reviewer …` was asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewerCommand {
    /// `/reviewer` — report, and offer one button per agent.
    Show,
    On,
    Off,
}

pub fn parse_command(text: &str) -> Option<ReviewerCommand> {
    let t = text.trim();
    let rest = t.strip_prefix(crate::bot::commands::CommandId::Reviewer.keyword())?;
    // `/reviewerfoo` is not this command.
    let rest = match rest.chars().next() {
        None => "",
        Some(c) if c.is_whitespace() => rest.trim(),
        Some('@') => {
            let after = rest.split_once(char::is_whitespace).map(|(_, r)| r).unwrap_or("");
            after.trim()
        }
        Some(_) => return None,
    };
    match rest.to_ascii_lowercase().as_str() {
        "" => Some(ReviewerCommand::Show),
        "on" | "開" | "打開" => Some(ReviewerCommand::On),
        "off" | "關" | "關掉" => Some(ReviewerCommand::Off),
        _ => None,
    }
}

/// A button press from the `/reviewer` card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewerCallback {
    /// Flip the default that applies to every agent without an override.
    Global(bool),
    /// Flip one agent.
    Agent { name: String, on: bool },
}

const CB_PREFIX: &str = "rvw:";

impl ReviewerCallback {
    pub fn to_data(&self) -> String {
        match self {
            ReviewerCallback::Global(on) => {
                format!("{CB_PREFIX}*:{}", if *on { "on" } else { "off" })
            }
            ReviewerCallback::Agent { name, on } => {
                format!("{CB_PREFIX}{name}:{}", if *on { "on" } else { "off" })
            }
        }
    }

    /// Parse button data.
    ///
    /// The agent name is echoed straight back from a button kage itself sent,
    /// but it is still only a string on the wire, so the caller must look it up
    /// in the real agent list rather than trusting it.
    pub fn from_data(data: &str) -> Option<Self> {
        let rest = data.strip_prefix(CB_PREFIX)?;
        let (name, state) = rest.rsplit_once(':')?;
        let on = match state {
            "on" => true,
            "off" => false,
            _ => return None,
        };
        if name == "*" {
            Some(ReviewerCallback::Global(on))
        } else if name.is_empty() {
            None
        } else {
            Some(ReviewerCallback::Agent { name: name.to_string(), on })
        }
    }
}

#[derive(Debug, Clone)]
struct State {
    /// Applies to any agent without an entry in `per_agent`.
    global: bool,
    per_agent: BTreeMap<String, bool>,
}

/// Written out rather than derived. `#[derive(Default)]` gives `global: false`,
/// which means a missing or unreadable state file turns the reviewer off for
/// every agent — the exact opposite of the fail-open rule, and it got through
/// the first build of this file until `it_fails_open` caught it.
impl Default for State {
    fn default() -> Self {
        Self { global: true, per_agent: BTreeMap::new() }
    }
}

#[derive(Clone, Debug)]
pub struct ReviewerSwitch {
    state: Arc<RwLock<State>>,
    path: Option<PathBuf>,
}

impl Default for ReviewerSwitch {
    fn default() -> Self {
        Self {
            state: Arc::new(RwLock::new(State { global: true, per_agent: BTreeMap::new() })),
            path: None,
        }
    }
}

impl ReviewerSwitch {
    /// In-memory only. Tests, and any process without a data dir.
    pub fn new() -> Self {
        Self::default()
    }

    /// Load from `path`, defaulting to **on** when the file is missing or
    /// unreadable.
    ///
    /// Failing open matters: a corrupt file must not silently disable the
    /// safety layer. The only way it ends up off is somebody turning it off.
    ///
    /// Reads the v0.0.93 format too — a file whose whole contents are `off`
    /// means the global default is off, which is what it meant then.
    pub fn from_file(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let state = std::fs::read_to_string(&path)
            .map(|s| parse_state(&s))
            .unwrap_or_default();
        Self { state: Arc::new(RwLock::new(state)), path: Some(path) }
    }

    /// Whether the semantic pass runs for `agent`.
    ///
    /// An explicit per-agent setting always wins; otherwise the global default.
    pub fn is_on(&self, agent: &str) -> bool {
        let s = self.state.read().unwrap_or_else(|e| e.into_inner());
        *s.per_agent.get(agent).unwrap_or(&s.global)
    }

    /// The default applied to agents with no setting of their own.
    pub fn global_is_on(&self) -> bool {
        self.state.read().unwrap_or_else(|e| e.into_inner()).global
    }

    /// Agents with an explicit setting, in name order.
    pub fn overrides(&self) -> Vec<(String, bool)> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .per_agent
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    /// Set the global default. Returns the new value.
    pub fn set_global(&self, on: bool) -> bool {
        {
            let mut s = self.state.write().unwrap_or_else(|e| e.into_inner());
            s.global = on;
        }
        self.persist();
        on
    }

    /// Set one agent. Returns the new value.
    pub fn set_agent(&self, agent: &str, on: bool) -> bool {
        {
            let mut s = self.state.write().unwrap_or_else(|e| e.into_inner());
            s.per_agent.insert(agent.to_string(), on);
        }
        self.persist();
        on
    }

    fn persist(&self) {
        let Some(p) = &self.path else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let body = {
            let s = self.state.read().unwrap_or_else(|e| e.into_inner());
            render_state(&s)
        };
        if let Err(e) = std::fs::write(p, body) {
            tracing::warn!(
                target: "kage::bot::reviewer_switch",
                error = %e,
                "could not persist the reviewer switch — it will revert on restart"
            );
        }
    }
}

/// `*=on` for the default, then `<agent>=on|off` per override.
fn render_state(s: &State) -> String {
    let mut out = format!("*={}\n", if s.global { "on" } else { "off" });
    for (name, on) in &s.per_agent {
        out.push_str(&format!("{name}={}\n", if *on { "on" } else { "off" }));
    }
    out
}

/// Parse the state file, ignoring anything unrecognised.
///
/// A line that is bare `on` or `off` is the v0.0.93 file: it set the one and
/// only switch, so it maps onto the global default.
fn parse_state(raw: &str) -> State {
    let mut st = State { global: true, per_agent: BTreeMap::new() };
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match line {
            "on" => st.global = true,
            "off" => st.global = false,
            _ => {
                let Some((name, val)) = line.rsplit_once('=') else { continue };
                let on = match val.trim() {
                    "on" => true,
                    "off" => false,
                    _ => continue,
                };
                match name.trim() {
                    "" => {}
                    "*" => st.global = on,
                    n => {
                        st.per_agent.insert(n.to_string(), on);
                    }
                }
            }
        }
    }
    st
}

/// What to say after the switch is read or flipped.
///
/// Always states what is no longer running, even when only one agent changed. A
/// safety layer that is off while nobody remembers turning it off is the
/// failure this wording guards against.
pub fn describe_agent(agent: &str, on: bool) -> String {
    if on {
        format!("✅ [{agent}] 的複審已開啟。")
    } else {
        format!(
            "🔕 [{agent}] 的複審已關閉。\n\n\
             它的回覆會直接送出，不再有語意檢查，也不會出現「🔍 複審」通知。\n\
             **PII／邊界那層仍然在跑**，關掉的只有語意複審。\n\
             其他 agent 不受影響。"
        )
    }
}

/// The `/reviewer` card: the default, then every agent's effective state.
pub fn describe_all(global: bool, agents: &[(String, bool)]) -> String {
    let mut s = String::from("🔍 **複審開關**\n\n");
    s.push_str(&format!("預設：{}\n\n", if global { "開" } else { "關" }));
    if agents.is_empty() {
        s.push_str("（沒有載入任何 agent）\n");
    }
    for (name, on) in agents {
        s.push_str(&format!("{} {}\n", if *on { "✅" } else { "🔕" }, name));
    }
    s.push_str("\n按下面的按鈕切換。關掉的只有語意複審，**PII／邊界那層一直都在跑**。");
    s
}

static GLOBAL: std::sync::OnceLock<ReviewerSwitch> = std::sync::OnceLock::new();

/// Install the persisted switch. Idempotent; first call wins.
pub fn install_global(path: impl Into<PathBuf>) {
    let _ = GLOBAL.set(ReviewerSwitch::from_file(path));
}

/// The installed switch, or an always-on one in processes that never booted.
pub fn global() -> &'static ReviewerSwitch {
    GLOBAL.get_or_init(ReviewerSwitch::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_three_forms() {
        assert_eq!(parse_command("/reviewer"), Some(ReviewerCommand::Show));
        assert_eq!(parse_command("/reviewer on"), Some(ReviewerCommand::On));
        assert_eq!(parse_command("/reviewer off"), Some(ReviewerCommand::Off));
        assert_eq!(parse_command("  /reviewer   OFF  "), Some(ReviewerCommand::Off));
        assert_eq!(parse_command("/reviewer 關"), Some(ReviewerCommand::Off));
    }

    /// Telegram appends `@botname` in groups, and kage lives in a supergroup.
    #[test]
    fn tolerates_the_group_suffix() {
        assert_eq!(parse_command("/reviewer@kagebot off"), Some(ReviewerCommand::Off));
        assert_eq!(parse_command("/reviewer@kagebot"), Some(ReviewerCommand::Show));
    }

    /// A message that merely talks about the command is not the command.
    #[test]
    fn text_about_the_command_is_not_the_command() {
        assert_eq!(parse_command("等等用 /reviewer off 關掉"), None);
        assert_eq!(parse_command("/reviewerfoo"), None);
        assert_eq!(parse_command("/reviewer maybe"), None);
    }

    #[test]
    fn an_agent_setting_beats_the_global_default() {
        let s = ReviewerSwitch::new();
        assert!(s.is_on("財務"), "on by default");

        s.set_agent("健康", false);
        assert!(!s.is_on("健康"), "the noisy one is silenced");
        assert!(s.is_on("財務"), "…and the useful one keeps running");

        s.set_global(false);
        assert!(!s.is_on("財務"), "no override → follows the default");
        s.set_agent("財務", true);
        assert!(s.is_on("財務"), "an override wins over an off default too");
        assert!(!s.is_on("健康"));
    }

    /// A restart must not silently re-enable what he turned off.
    #[test]
    fn per_agent_state_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("reviewer.state");
        let s = ReviewerSwitch::from_file(&p);
        s.set_agent("健康", false);
        s.set_global(true);

        let reloaded = ReviewerSwitch::from_file(&p);
        assert!(!reloaded.is_on("健康"), "off must persist per agent");
        assert!(reloaded.is_on("財務"), "and everyone else stays on");
        assert_eq!(reloaded.overrides(), vec![("健康".to_string(), false)]);
    }

    /// v0.0.93 wrote a bare `off`. Somebody upgrading with the reviewer turned
    /// off must not find it silently back on.
    #[test]
    fn the_old_single_switch_file_still_means_what_it_meant() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("reviewer.state");
        std::fs::write(&p, "off").unwrap();
        let s = ReviewerSwitch::from_file(&p);
        assert!(!s.global_is_on(), "a v0.0.93 'off' file still turns it off");
        assert!(!s.is_on("財務"));
    }

    /// A missing or corrupt file must not disable the safety layer.
    #[test]
    fn it_fails_open() {
        let dir = tempfile::tempdir().unwrap();
        assert!(ReviewerSwitch::from_file(dir.path().join("nope")).is_on("財務"));
        let p = dir.path().join("junk");
        std::fs::write(&p, "\u{0}garbage\n=\n=off\nnonsense").unwrap();
        let s = ReviewerSwitch::from_file(&p);
        assert!(
            s.is_on("財務"),
            "only somebody turning it off may turn it off"
        );
        assert!(s.overrides().is_empty(), "garbage must not become an agent");
    }

    #[test]
    fn button_data_round_trips() {
        for c in [
            ReviewerCallback::Global(true),
            ReviewerCallback::Global(false),
            ReviewerCallback::Agent { name: "故事編輯室".into(), on: false },
            ReviewerCallback::Agent { name: "財務".into(), on: true },
        ] {
            let d = c.to_data();
            assert!(d.len() <= 64, "Telegram caps callback data at 64 bytes: {d}");
            assert_eq!(ReviewerCallback::from_data(&d), Some(c));
        }
        assert_eq!(ReviewerCallback::from_data("mm_done"), None);
        assert_eq!(ReviewerCallback::from_data("rvw:財務:maybe"), None);
        assert_eq!(ReviewerCallback::from_data("rvw::on"), None);
    }

    /// Being off has to be visible every time it is asked about.
    #[test]
    fn off_always_says_what_is_no_longer_running() {
        let m = describe_agent("健康", false);
        assert!(m.contains("健康") && m.contains("關閉"), "got: {m}");
        assert!(
            m.contains("PII") && m.contains("仍然在跑"),
            "he must not think the leak guard went off with it: {m}"
        );
        assert!(m.contains("其他 agent 不受影響"), "per-agent scope must be stated: {m}");
    }

    #[test]
    fn the_card_lists_every_agent_with_its_state() {
        let card = describe_all(
            true,
            &[("財務".into(), true), ("健康".into(), false)],
        );
        assert!(card.contains("預設：開"));
        assert!(card.contains("✅ 財務"), "got: {card}");
        assert!(card.contains("🔕 健康"), "got: {card}");
        assert!(card.contains("PII"), "the card must not imply the leak guard is off");
    }
}

#[cfg(test)]
mod wiring_guard {
    /// Call-site guard: the switch must gate the semantic pass **per agent**,
    /// and must NOT gate the deterministic one.
    ///
    /// Turning off the leak guard because the semantic reviewer was noisy would
    /// be the worst possible reading of 「關掉複審」. A leak cannot be taken back;
    /// a missed semantic nit can.
    #[test]
    fn the_switch_gates_the_semantic_pass_only_and_asks_per_agent() {
        let src = include_str!("pipeline.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        let at = body
            .find("reviewer_switch::global().is_on(")
            .expect("the pipeline must consult the switch");
        let window: String = body[at..].chars().take(400).collect();
        assert!(
            !body[at..].starts_with("reviewer_switch::global().is_on()"),
            "a switch asked with no agent name is the global switch again"
        );
        assert!(
            window.contains("llm_reviewer"),
            "the switch must sit on the LLM pass:\n{window}"
        );
        // The regex/boundary review happens before and unconditionally.
        let regex_at = body
            .find(r#""stage": "regex""#)
            .expect("the deterministic pass must still exist");
        assert!(
            regex_at < at,
            "the deterministic scanner must run before, and independently of, \
             the switch — it is what stops a leak"
        );
    }

    /// Registered as a Telegram command, so the owner can reach it from the chat
    /// on a phone without a shell.
    #[test]
    fn the_command_is_registered_for_the_owner() {
        let main = include_str!("../main.rs");
        assert!(
            main.contains("commands::owner_menu()"),
            "main.rs must build the owner TG menu from the command table"
        );
        assert!(
            crate::bot::commands::owner_menu().iter().any(|(n, _)| *n == "reviewer"),
            "unregistered means it does not appear in the TG command list"
        );
        let runner = include_str!("teloxide_runner.rs");
        let body = &runner[..runner.find("#[cfg(test)]").unwrap_or(runner.len())];
        assert!(
            body.contains("reviewer_switch::parse_command(&text)"),
            "registered but never dispatched is worse than not registered"
        );
        assert!(
            body.contains("reviewer_switch::install_global("),
            "without this the switch is in-memory and forgets on restart"
        );
    }

    /// **A button that nobody handles.**
    ///
    /// v0.0.93 shipped `/reviewer` with a button whose callback data was
    /// `reviewer:on` / `reviewer:off`, and no branch in `handle_callback_query`
    /// ever read it — pressing it fell through to the "unknown button, ignore
    /// silently" arm at the end. The guards written that day asserted the
    /// command was registered, dispatched and persisted. None of them asserted
    /// anyone was listening to the button.
    #[test]
    fn the_buttons_the_card_sends_are_actually_handled() {
        let runner = include_str!("teloxide_runner.rs");
        let body = &runner[..runner.find("#[cfg(test)]").unwrap_or(runner.len())];
        assert!(
            body.contains("ReviewerCallback::from_data(data)"),
            "the callback router must decode the reviewer buttons, or every \
             press is silently discarded"
        );
        assert!(
            body.contains("ReviewerCallback::Agent") || body.contains("handle_reviewer_click"),
            "decoding without acting on it is the same bug one step later"
        );
        // The data the card puts on the wire has to be the data the router
        // decodes — that is exactly what was mismatched before.
        assert!(
            !body.contains("\"reviewer:off\"") && !body.contains("\"reviewer:on\""),
            "the old hand-written callback strings had no handler; button data \
             must come from ReviewerCallback::to_data()"
        );
    }
}
