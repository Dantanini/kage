
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::bot::startup_context::{must_know_card, shared_rules_text};

/// Where kage records, per agent, which version of the rules it last gave.
pub const STATE_FILE: &str = "sessions/rules-delivered.json";

/// Opens the one-time full-rules block.
pub const UPDATE_HEAD: &str = "【kage 規則更新】你的對話開始之後，kage 的共用規則改過；\
下面是現行完整版，跟你系統提示裡的不同時，以這份為準。完整版只附這一次，之後每輪只附必知卡。\n\n";
/// Closes it.
pub const UPDATE_TAIL: &str = "【規則完】\n\n";

/// A short, stable name for one version of the rules text.
pub fn fingerprint(text: &str) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    d.as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// What goes in front of one turn, and what to record once it went through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preamble {
    /// Goes in front of the turn's text.
    pub text: String,
    /// The rules version this turn delivers in full, to hand to
    /// [`mark_delivered`] after the dispatch succeeds; `None` = card only.
    pub delivers: Option<String>,
}

/// Pure core: the card always; the full rules too when `delivered` is not
/// their current fingerprint.
pub fn compose(card: &str, full: &str, delivered: Option<&str>) -> Preamble {
    let fp = fingerprint(full);
    if full.is_empty() || delivered == Some(fp.as_str()) {
        return Preamble { text: card.to_string(), delivers: None };
    }
    Preamble {
        text: format!("{UPDATE_HEAD}{full}{UPDATE_TAIL}{card}"),
        delivers: Some(fp),
    }
}

/// The per-agent record, on disk so a restart does not resend everything.
#[derive(Debug)]
pub struct Delivered {
    path: PathBuf,
    map: BTreeMap<String, String>,
}

impl Delivered {
    /// Load from `path`; a missing or unreadable file is an empty record, which
    /// only means every agent gets the full rules once more.
    pub fn load(path: PathBuf) -> Self {
        let map = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { path, map }
    }

    /// The rules version `agent` was last given, if any.
    pub fn get(&self, agent: &str) -> Option<&str> {
        self.map.get(agent).map(String::as_str)
    }

    /// Record that `agent` now has version `fp`.
    pub fn mark(&mut self, agent: &str, fp: &str) {
        if self.get(agent) == Some(fp) {
            return;
        }
        self.map.insert(agent.to_string(), fp.to_string());
        self.save();
    }

    /// Drop `agent`'s record, so it is given the full rules again.
    pub fn forget(&mut self, agent: &str) {
        if self.map.remove(agent).is_some() {
            self.save();
        }
    }

    /// Best-effort, atomic. A failed save costs one extra full-rules send.
    fn save(&self) {
        let Ok(body) = serde_json::to_string_pretty(&self.map) else { return };
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = self.path.with_extension("json.tmp");
        if std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &self.path)).is_err() {
            tracing::warn!(
                target: "kage::rules_sync",
                path = %self.path.display(),
                "could not save which rules each agent has; the next turns resend them"
            );
        }
    }
}

static STORE: OnceLock<Mutex<Delivered>> = OnceLock::new();
static MAIN_AGENT: OnceLock<String> = OnceLock::new();

/// Called once at startup. `main_agent` is the configured main agent
/// (`RoutingConfig::main_agent`), which the shared rules name.
pub fn init(data_dir: &Path, main_agent: &str) {
    let _ = STORE.set(Mutex::new(Delivered::load(data_dir.join(STATE_FILE))));
    let _ = MAIN_AGENT.set(main_agent.to_string());
}

/// The configured main agent; empty before [`init`] (tests, tools), where only
/// the card is built and the card never names it.
fn main_agent() -> &'static str {
    MAIN_AGENT.get().map(String::as_str).unwrap_or("")
}

fn with_store<T>(f: impl FnOnce(&mut Delivered) -> T) -> Option<T> {
    let store = STORE.get()?;
    let mut guard = store.lock().unwrap_or_else(|e| e.into_inner());
    Some(f(&mut guard))
}

/// For a turn in the agent's own, long-lived conversation — the session that
/// can outlive a rules change.
pub fn turn_preamble(agent: &str) -> Preamble {
    let card = must_know_card(agent, main_agent());
    let full = shared_rules_text(agent, main_agent());
    match with_store(|s| s.get(agent).map(String::from)) {
        Some(delivered) => compose(&card, &full, delivered.as_deref()),
        // Not initialised (tests, tools): the card, nothing to record.
        None => Preamble { text: card, delivers: None },
    }
}

/// For a one-off turn in a fresh session (a scheduled job, a cross-agent
/// wake): its fixed context was built just now, so the card is enough.
pub fn card_only(agent: &str) -> String {
    must_know_card(agent, main_agent())
}

/// Record that `agent`'s session now has the rules `p` delivered. Call only
/// after the dispatch carrying `p` succeeded.
pub fn mark_delivered(agent: &str, p: &Preamble) {
    if let Some(fp) = &p.delivers {
        with_store(|s| s.mark(agent, fp));
    }
}

/// Forget what `agent` was given — its dispatcher changed, so the session it
/// talks to next may be an older one. The next turn resends the full rules.
pub fn forget(agent: &str) {
    with_store(|s| s.forget(agent));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn fingerprint_is_stable_and_tracks_the_text() {
        assert_eq!(fingerprint("a"), fingerprint("a"));
        assert_ne!(fingerprint("a"), fingerprint("b"));
        assert_eq!(fingerprint("a").len(), 16);
    }

    #[test]
    fn compose_sends_full_rules_when_nothing_was_delivered() {
        let p = compose("CARD\n", "FULL\n", None);
        assert!(p.text.starts_with(UPDATE_HEAD), "{}", p.text);
        assert!(p.text.contains("FULL\n"));
        assert!(p.text.ends_with("CARD\n"), "card stays last: {}", p.text);
        assert_eq!(p.delivers.as_deref(), Some(fingerprint("FULL\n").as_str()));
    }

    #[test]
    fn compose_sends_only_the_card_once_this_version_was_delivered() {
        let fp = fingerprint("FULL\n");
        let p = compose("CARD\n", "FULL\n", Some(&fp));
        assert_eq!(p.text, "CARD\n");
        assert_eq!(p.delivers, None);
    }

    #[test]
    fn compose_resends_when_the_rules_changed_since() {
        let old = fingerprint("OLD\n");
        let p = compose("CARD\n", "NEW\n", Some(&old));
        assert!(p.text.contains("NEW\n"), "{}", p.text);
        assert_eq!(p.delivers.as_deref(), Some(fingerprint("NEW\n").as_str()));
    }

    #[test]
    fn compose_with_no_rules_text_is_just_the_card() {
        let p = compose("CARD\n", "", None);
        assert_eq!(p.text, "CARD\n");
        assert_eq!(p.delivers, None);
    }

    #[test]
    fn record_survives_a_restart_and_forget_clears_one_agent() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(STATE_FILE);
        let mut d = Delivered::load(path.clone());
        assert_eq!(d.get("總管"), None);
        d.mark("總管", "aaaa");
        d.mark("財務", "bbbb");
        let mut again = Delivered::load(path.clone());
        assert_eq!(again.get("總管"), Some("aaaa"));
        assert_eq!(again.get("財務"), Some("bbbb"));
        again.forget("總管");
        let third = Delivered::load(path);
        assert_eq!(third.get("總管"), None);
        assert_eq!(third.get("財務"), Some("bbbb"));
    }

    #[test]
    fn unreadable_record_is_empty_not_an_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("rules.json");
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(Delivered::load(path).get("總管"), None);
    }

    #[test]
    fn uninitialised_turn_preamble_is_the_card_with_nothing_to_record() {
        // STORE is never initialised in unit tests.
        let p = turn_preamble("測試");
        assert_eq!(p.text, must_know_card("測試", "Hub"));
        assert_eq!(p.delivers, None);
    }

    #[test]
    fn mark_delivered_records_only_after_a_full_send() {
        // Guard on the function body: `mark_delivered` must key on
        // `delivers` and write through the store.
        let src = include_str!("rules_sync.rs");
        let body = &src[src.find("pub fn mark_delivered(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("p.delivers"), "{body}");
        assert!(body.contains(&format!("s.{}(agent, fp)", "mark")), "{body}");
    }
}

/// Call-site guards: every path that makes an agent answer in its own session
/// must put the preamble in the text it dispatches and record delivery after;
/// the scheduled-job path must carry the card. Asserted where the call is made,
/// not on the helpers (a helper nobody calls passes its own tests).
#[cfg(test)]
mod call_site_tests {
    /// Production code only: everything before the first test module, with
    /// comment lines removed — a call that was commented out, or a needle that
    /// sits in some test, must not satisfy a guard.
    fn production(src: &str) -> String {
        let cut = src.find("\n#[cfg(test)]").unwrap_or(src.len());
        src[..cut]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Body of `sig` up to the end of its block at `indent`.
    fn body<'a>(src: &'a str, sig: &str, indent: &str) -> &'a str {
        let start = src.find(sig).unwrap_or_else(|| panic!("{sig} not found"));
        let rest = &src[start..];
        let end = rest.find(&format!("\n{indent}}}\n")).unwrap_or(rest.len());
        &rest[..end]
    }

    /// The dispatch call starting at `call`, up to its `.await`.
    fn dispatch_call<'a>(body: &'a str, call: &str) -> &'a str {
        let i = body.find(call).unwrap_or_else(|| panic!("{call} not found"));
        let rest = &body[i..];
        &rest[..rest.find(".await").expect("dispatch awaited")]
    }

    #[test]
    fn conversation_turn_leads_with_the_preamble_and_records_it() {
        let src = &production(include_str!("pipeline.rs"));
        let preamble = format!("rules_sync::{}(&target.handle.name)", "turn_preamble");
        assert!(src.contains(&preamble), "pipeline must build the preamble for the agent");
        assert!(src.contains(&format!("let rules_hint = {}.text", "rules_preamble")));
        let fmt = &src[src.find("let base_text = format!(").expect("base_text")..];
        let literal = fmt.lines().nth(1).unwrap().trim();
        assert!(
            literal.starts_with(&format!("\"{{{}}}", "rules_hint")),
            "rules must lead the turn text: {literal}"
        );
        let first_dispatch = src.find(".dispatch_streaming(").expect("dispatch");
        let mark = src
            .find(&format!("rules_sync::{}(&target.handle.name, &rules_preamble)", "mark_delivered"))
            .expect("pipeline must record delivery");
        assert!(mark > first_dispatch, "record only after the turn was dispatched");
    }

    #[test]
    fn every_runner_path_into_an_agents_session_carries_the_preamble() {
        let src = &production(include_str!("teloxide_runner.rs"));
        // `/broadcast` dispatches nothing itself: each of its turns is a
        // conversation turn, which the test above covers.
        let broadcast = body(src, "async fn handle_broadcast_command(", "");
        assert!(!broadcast.contains(".dispatch_with_effort("), "broadcast grew a dispatch of its own");
        assert!(broadcast.contains(&format!("{}_unit(", "dispatch_inbound")), "broadcast must run conversation turns");
        for sig in [
            "async fn run_job_turn(",
            "async fn handle_menu_click(",
            "async fn handle_xfer_click(",
        ] {
            let b = body(src, sig, "");
            assert!(b.contains(&format!("rules_sync::{}(", "turn_preamble")), "{sig} builds no preamble");
            let call = dispatch_call(b, ".dispatch_with_effort(");
            assert!(call.contains(&format!("{}.text", "rules")), "{sig} dispatches without it:\n{call}");
            let at = b.find(".dispatch_with_effort(").unwrap();
            let mark = b
                .find(&format!("rules_sync::{}(", "mark_delivered"))
                .unwrap_or_else(|| panic!("{sig} never records delivery"));
            assert!(mark > at, "{sig} records before dispatching");
        }
    }

    #[test]
    fn scheduled_job_turn_carries_the_card() {
        let src = &production(include_str!("../cron/scheduler.rs"));
        let b = body(src, "async fn fire_dispatch(", "    ");
        assert!(b.contains(&format!("rules = crate::bot::rules_sync::{}(&agent.handle.name)", "card_only")));
        assert!(b.contains(&format!("\"{{now}}{{limit_line}}{{{}}}{{requested_line}}[cron", "rules")), "card must sit in the job prompt");
    }

    #[test]
    fn switching_an_agents_dispatcher_resends_the_full_rules() {
        let src = &production(include_str!("dispatcher_router.rs"));
        for sig in ["pub async fn swap(", "pub fn remove("] {
            let b = body(src, sig, "    ");
            assert!(b.contains(&format!("rules_sync::{}(agent)", "forget")), "{sig} keeps a stale record");
        }
    }

    #[test]
    fn startup_loads_the_record() {
        let src = &production(include_str!("../main.rs"));
        assert!(src.contains(&format!("rules_sync::{}(&data_dir, cfg.routing.main_agent())", "init")));
    }
}
