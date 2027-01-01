//! Which routing classifier is live, and the owner's `/model` → 分流 pick.
//!
//! Precedence (highest wins):
//!   1. `<data_dir>/classifier_choice.json` — written by the 分流 button
//!   2. `KAGE_CLASSIFIER` and its sibling environment variables
//!   3. off (ambiguous General messages go to the fallback agent)
//!
//! [`ClassifierSlot`] is what the bot holds instead of a classifier built once
//! at boot: a pick swaps the live classifier for the next message and is
//! written to disk first, so it is still the pick after a restart.
//!
//! A backend that came from 2 (nobody picked it) is handed out wrapped in
//! [`Following`]: when it keeps failing, the main agent's vendor classifies
//! in its place until the next restart, and the hand-over is passed to
//! whoever [`ClassifierSlot::on_hand_over`] named. A pick from 1 is handed
//! out as it is.

use super::follow::{Build, Following, MainVendor, Notices, Notifier};
use super::Classifier;
use crate::bot::vendor::Vendor;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tracing::warn;

/// File name under the data directory.
pub const CHOICE_FILE: &str = "classifier_choice.json";

/// A routing-classifier setting: nobody, or one vendor's subscription CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifierChoice {
    /// No LLM routing.
    Off,
    /// This vendor classifies.
    Vendor(Vendor),
}

impl ClassifierChoice {
    /// Spelling used on disk and in `callback_data` — the same words
    /// `KAGE_CLASSIFIER` takes.
    pub fn token(self) -> &'static str {
        match self {
            ClassifierChoice::Off => "none",
            ClassifierChoice::Vendor(v) => v.key(),
        }
    }

    /// Inverse of [`Self::token`]; derived from `Vendor::ALL` so a new vendor
    /// cannot be written but not read back.
    pub fn from_token(token: &str) -> Option<Self> {
        if token == ClassifierChoice::Off.token() {
            return Some(ClassifierChoice::Off);
        }
        Vendor::ALL
            .iter()
            .copied()
            .find(|v| v.key() == token)
            .map(ClassifierChoice::Vendor)
    }
}

#[derive(Serialize, Deserialize)]
struct Stored {
    backend: String,
}

/// Read the saved pick. No file (or one that cannot be read) → `None`:
/// follow the environment. A file that is there but not understood does the
/// same with a warning, so a damaged file cannot stop boot.
pub fn load_choice(path: &Path) -> Option<ClassifierChoice> {
    let body = std::fs::read_to_string(path).ok()?;
    let choice = serde_json::from_str::<Stored>(&body)
        .ok()
        .and_then(|s| ClassifierChoice::from_token(&s.backend));
    if choice.is_none() {
        warn!(target: "kage::router::selection", path = %path.display(),
            "classifier_choice.json not understood — following the environment");
    }
    choice
}

fn save_choice(path: &Path, choice: ClassifierChoice) -> std::io::Result<()> {
    let body = serde_json::to_string_pretty(&Stored {
        backend: choice.token().to_string(),
    })
    .map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// How a choice becomes a classifier. Function pointers so tests can stand in
/// for the environment and the vendor CLIs without touching either.
#[derive(Clone, Copy)]
pub struct Resolver {
    /// What the environment asks for.
    pub env_choice: fn() -> anyhow::Result<ClassifierChoice>,
    /// Build one vendor's classifier.
    pub build: fn(Vendor) -> anyhow::Result<Arc<dyn Classifier>>,
}

impl Resolver {
    /// The real environment and the vendor-contract factory.
    pub fn production() -> Self {
        Self {
            env_choice: super::factory::env_choice,
            build: super::factory::build,
        }
    }

    fn resolve(&self, choice: ClassifierChoice) -> anyhow::Result<Option<Arc<dyn Classifier>>> {
        match choice {
            ClassifierChoice::Off => Ok(None),
            ClassifierChoice::Vendor(v) => (self.build)(v).map(Some),
        }
    }
}

struct State {
    /// Set from the button (`None` = following the environment).
    picked: Option<ClassifierChoice>,
    /// What is in force right now.
    active: ClassifierChoice,
    live: Option<Arc<dyn Classifier>>,
    /// `live` again, when it is the wrapper that follows the main agent.
    following: Option<Arc<Following>>,
}

/// The state a setting puts in force.
fn in_force(
    picked: Option<ClassifierChoice>,
    active: ClassifierChoice,
    built: Option<Arc<dyn Classifier>>,
    main_vendor: Option<&MainVendor>,
    build: Build,
    notices: &Arc<Notices>,
) -> State {
    // Only a backend nobody picked follows the main agent. One chosen with
    // the button is used as chosen even while it fails: switching away from
    // it would undo a decision made by hand.
    let following = match (picked, active, &built, main_vendor) {
        (None, ClassifierChoice::Vendor(vendor), Some(configured), Some(main_vendor)) => Some(
            Arc::new(Following::new(
                vendor,
                configured.clone(),
                main_vendor.clone(),
                build,
                notices.clone(),
            )),
        ),
        _ => None,
    };
    let live = match &following {
        Some(wrapper) => Some(wrapper.clone() as Arc<dyn Classifier>),
        None => built,
    };
    State {
        picked,
        active,
        live,
        following,
    }
}

/// Put `next` in force. The wrapper it replaces is told, so that a call
/// still waiting on it does not announce a hand-over nobody is served by.
fn replace(state: &mut State, next: State) {
    if let Some(old) = &state.following {
        old.retire();
    }
    *state = next;
}

/// The live routing classifier plus the saved pick behind it.
pub struct ClassifierSlot {
    state: RwLock<State>,
    path: Option<PathBuf>,
    resolver: Resolver,
    /// Set by [`Self::following`]; without it nothing ever stands in.
    main_vendor: Option<MainVendor>,
    /// Where every wrapper this slot builds raises its hand-over.
    notices: Arc<Notices>,
}

/// What the 分流 screen shows as current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotStatus {
    /// The setting in force.
    pub active: ClassifierChoice,
    /// `true` when it came from the button rather than the environment.
    pub picked: bool,
}

impl ClassifierSlot {
    /// A slot with a given classifier and no file behind it (tests, tools).
    pub fn fixed(live: Option<Arc<dyn Classifier>>) -> Self {
        Self {
            state: RwLock::new(State {
                picked: None,
                active: ClassifierChoice::Off,
                live,
                following: None,
            }),
            path: None,
            resolver: Resolver::production(),
            main_vendor: None,
            notices: Arc::default(),
        }
    }

    /// Boot: the saved pick if there is one, the environment otherwise.
    pub fn boot(data_dir: &Path) -> anyhow::Result<Self> {
        Self::boot_with(data_dir.join(CHOICE_FILE), Resolver::production())
    }

    /// [`Self::boot`] with the file path and resolver spelled out.
    pub fn boot_with(path: PathBuf, resolver: Resolver) -> anyhow::Result<Self> {
        let saved = load_choice(&path).and_then(|choice| match resolver.resolve(choice) {
            Ok(live) => Some((choice, live)),
            Err(e) => {
                warn!(target: "kage::router::selection", backend = choice.token(), error = %e,
                    "saved classifier pick cannot be built — following the environment");
                None
            }
        });
        let notices: Arc<Notices> = Arc::default();
        let state = match saved {
            Some((choice, live)) => {
                in_force(Some(choice), choice, live, None, resolver.build, &notices)
            }
            None => {
                let active = (resolver.env_choice)()?;
                in_force(None, active, resolver.resolve(active)?, None, resolver.build, &notices)
            }
        };
        Ok(Self {
            state: RwLock::new(state),
            path: Some(path),
            resolver,
            main_vendor: None,
            notices,
        })
    }

    /// Let a backend that came from the startup settings hand over to the
    /// main agent's vendor when it keeps failing (see [`Following`]). Call
    /// once, right after boot; `main_vendor` is asked at the moment of each
    /// hand-over, not now.
    pub fn following(mut self, main_vendor: MainVendor) -> Self {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        *state = in_force(
            state.picked,
            state.active,
            state.live.take(),
            Some(&main_vendor),
            self.resolver.build,
            &self.notices,
        );
        self.main_vendor = Some(main_vendor);
        self
    }

    /// Who is told when a stand-in takes over (production: a message in the
    /// main agent's topic). A hand-over that happened before this was called
    /// is passed on now.
    pub fn on_hand_over(&self, notifier: Notifier) {
        self.notices.set_notifier(notifier);
    }

    /// The classifier the next message should use.
    pub fn current(&self) -> Option<Arc<dyn Classifier>> {
        self.state.read().unwrap_or_else(|e| e.into_inner()).live.clone()
    }

    /// The setting in force and where it came from.
    pub fn status(&self) -> SlotStatus {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        SlotStatus {
            active: state.active,
            picked: state.picked.is_some(),
        }
    }

    /// The vendor classifying in place of the configured backend right now,
    /// if that one kept failing. The setting itself ([`Self::status`]) does
    /// not change, and nothing is saved.
    pub fn standing_in(&self) -> Option<Vendor> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        state.following.as_ref().and_then(|wrapper| wrapper.standing_in())
    }

    /// Switch to `choice`: build, save, then swap. All or nothing — on `Err`
    /// neither the file nor the live classifier has changed.
    pub fn set(&self, choice: ClassifierChoice) -> Result<(), String> {
        let live = self.resolver.resolve(choice).map_err(|e| e.to_string())?;
        // Save and swap under one lock, so two clicks cannot leave the file
        // naming one pick and the live classifier being the other.
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = &self.path {
            save_choice(path, choice).map_err(|e| format!("存檔失敗：{e}"))?;
        }
        let next = in_force(
            Some(choice),
            choice,
            live,
            self.main_vendor.as_ref(),
            self.resolver.build,
            &self.notices,
        );
        replace(&mut state, next);
        Ok(())
    }

    /// Forget the pick and follow the environment again. Returns what the
    /// environment selects. On `Err` nothing has changed.
    pub fn clear(&self) -> Result<ClassifierChoice, String> {
        let active = (self.resolver.env_choice)().map_err(|e| e.to_string())?;
        let live = self.resolver.resolve(active).map_err(|e| e.to_string())?;
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(path) = &self.path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("刪除存檔失敗：{e}")),
            }
        }
        let next = in_force(
            None,
            active,
            live,
            self.main_vendor.as_ref(),
            self.resolver.build,
            &self.notices,
        );
        replace(&mut state, next);
        Ok(active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::MockClassifier;

    const NAMES: &[&str] = &["claude", "codex", "gemini"];

    fn env_gemini() -> anyhow::Result<ClassifierChoice> {
        Ok(ClassifierChoice::Vendor(Vendor::Gemini))
    }
    fn env_off() -> anyhow::Result<ClassifierChoice> {
        Ok(ClassifierChoice::Off)
    }
    fn env_broken() -> anyhow::Result<ClassifierChoice> {
        anyhow::bail!("unknown KAGE_CLASSIFIER: bogus")
    }
    /// A mock that answers with its own vendor's name, so a test can ask the
    /// live classifier who it is.
    fn build_named(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
        Ok(Arc::new(MockClassifier::returning(v.key(), 1.0)))
    }
    fn build_all_but_codex(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
        if v == Vendor::Codex {
            anyhow::bail!("classifier unavailable: test");
        }
        build_named(v)
    }
    fn resolver(env_choice: fn() -> anyhow::Result<ClassifierChoice>) -> Resolver {
        Resolver {
            env_choice,
            build: build_named,
        }
    }
    async fn who(slot: &ClassifierSlot) -> Option<String> {
        match slot.current() {
            None => None,
            Some(c) => Some(c.classify("x", NAMES).await.unwrap().agent),
        }
    }
    fn write(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn tokens_round_trip_for_off_and_every_vendor() {
        assert_eq!(ClassifierChoice::from_token("none"), Some(ClassifierChoice::Off));
        for v in Vendor::ALL {
            let choice = ClassifierChoice::Vendor(*v);
            assert_eq!(ClassifierChoice::from_token(choice.token()), Some(choice));
            assert_ne!(choice.token(), "none");
        }
        assert_eq!(ClassifierChoice::from_token("bogus"), None);
        assert_eq!(ClassifierChoice::from_token(""), None);
    }

    #[tokio::test]
    async fn without_a_saved_pick_the_environment_decides() {
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(dir.path().join(CHOICE_FILE), resolver(env_gemini)).unwrap();
        assert_eq!(who(&slot).await.as_deref(), Some("gemini"));
        assert_eq!(
            slot.status(),
            SlotStatus { active: ClassifierChoice::Vendor(Vendor::Gemini), picked: false }
        );
    }

    #[tokio::test]
    async fn a_saved_pick_beats_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        write(&path, r#"{"backend":"claude"}"#);
        let slot = ClassifierSlot::boot_with(path, resolver(env_gemini)).unwrap();
        assert_eq!(who(&slot).await.as_deref(), Some("claude"));
        assert_eq!(
            slot.status(),
            SlotStatus { active: ClassifierChoice::Vendor(Vendor::Claude), picked: true }
        );
    }

    #[tokio::test]
    async fn a_saved_off_beats_an_environment_that_enables_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        write(&path, r#"{"backend":"none"}"#);
        let slot = ClassifierSlot::boot_with(path, resolver(env_gemini)).unwrap();
        assert!(slot.current().is_none());
        assert_eq!(slot.status(), SlotStatus { active: ClassifierChoice::Off, picked: true });
    }

    #[tokio::test]
    async fn a_saved_pick_means_a_broken_environment_value_is_never_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        assert!(ClassifierSlot::boot_with(path.clone(), resolver(env_broken)).is_err());
        write(&path, r#"{"backend":"codex"}"#);
        let slot = ClassifierSlot::boot_with(path, resolver(env_broken)).unwrap();
        assert_eq!(who(&slot).await.as_deref(), Some("codex"));
    }

    #[tokio::test]
    async fn a_damaged_or_unknown_file_follows_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        for body in ["{not json", r#"{"backend":"grok"}"#, r#"{"other":1}"#] {
            write(&path, body);
            let slot = ClassifierSlot::boot_with(path.clone(), resolver(env_gemini)).unwrap();
            assert_eq!(who(&slot).await.as_deref(), Some("gemini"), "{body}");
            assert!(!slot.status().picked, "{body}");
        }
    }

    #[tokio::test]
    async fn a_saved_pick_that_cannot_be_built_follows_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        write(&path, r#"{"backend":"codex"}"#);
        let slot = ClassifierSlot::boot_with(
            path,
            Resolver { env_choice: env_gemini, build: build_all_but_codex },
        )
        .unwrap();
        assert_eq!(who(&slot).await.as_deref(), Some("gemini"));
        assert!(!slot.status().picked);
    }

    #[tokio::test]
    async fn a_pick_is_live_at_once_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = ClassifierSlot::boot_with(path.clone(), resolver(env_gemini)).unwrap();
        slot.set(ClassifierChoice::Vendor(Vendor::Codex)).unwrap();
        assert_eq!(who(&slot).await.as_deref(), Some("codex"));
        assert_eq!(
            slot.status(),
            SlotStatus { active: ClassifierChoice::Vendor(Vendor::Codex), picked: true }
        );
        assert_eq!(load_choice(&path), Some(ClassifierChoice::Vendor(Vendor::Codex)));
        // "Restart": a fresh slot on the same file, environment still gemini.
        let again = ClassifierSlot::boot_with(path, resolver(env_gemini)).unwrap();
        assert_eq!(who(&again).await.as_deref(), Some("codex"));
    }

    #[tokio::test]
    async fn switching_off_is_live_at_once_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = ClassifierSlot::boot_with(path.clone(), resolver(env_gemini)).unwrap();
        slot.set(ClassifierChoice::Off).unwrap();
        assert!(slot.current().is_none());
        assert_eq!(slot.status(), SlotStatus { active: ClassifierChoice::Off, picked: true });
        let again = ClassifierSlot::boot_with(path, resolver(env_gemini)).unwrap();
        assert!(again.current().is_none());
    }

    #[tokio::test]
    async fn clearing_goes_back_to_the_environment_now_and_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = ClassifierSlot::boot_with(path.clone(), resolver(env_gemini)).unwrap();
        slot.set(ClassifierChoice::Vendor(Vendor::Claude)).unwrap();
        assert_eq!(slot.clear(), Ok(ClassifierChoice::Vendor(Vendor::Gemini)));
        assert_eq!(who(&slot).await.as_deref(), Some("gemini"));
        assert!(!slot.status().picked);
        assert!(!path.exists(), "the saved pick must be gone");
        let again = ClassifierSlot::boot_with(path, resolver(env_gemini)).unwrap();
        assert_eq!(who(&again).await.as_deref(), Some("gemini"));
        // Clearing when nothing is saved is not an error.
        assert_eq!(again.clear(), Ok(ClassifierChoice::Vendor(Vendor::Gemini)));
    }

    #[tokio::test]
    async fn clearing_to_an_environment_that_is_off_turns_routing_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = ClassifierSlot::boot_with(path, resolver(env_off)).unwrap();
        slot.set(ClassifierChoice::Vendor(Vendor::Claude)).unwrap();
        assert_eq!(slot.clear(), Ok(ClassifierChoice::Off));
        assert!(slot.current().is_none());
        assert_eq!(slot.status(), SlotStatus { active: ClassifierChoice::Off, picked: false });
    }

    #[tokio::test]
    async fn a_pick_that_cannot_be_built_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = ClassifierSlot::boot_with(
            path.clone(),
            Resolver { env_choice: env_gemini, build: build_all_but_codex },
        )
        .unwrap();
        let err = slot.set(ClassifierChoice::Vendor(Vendor::Codex)).unwrap_err();
        assert!(err.contains("classifier unavailable"), "{err}");
        assert_eq!(who(&slot).await.as_deref(), Some("gemini"));
        assert!(!slot.status().picked);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_pick_that_cannot_be_saved_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // The parent directory does not exist, so the write fails.
        let path = dir.path().join("missing").join(CHOICE_FILE);
        let slot = ClassifierSlot::boot_with(path, resolver(env_gemini)).unwrap();
        assert!(slot.set(ClassifierChoice::Vendor(Vendor::Claude)).is_err());
        assert_eq!(who(&slot).await.as_deref(), Some("gemini"));
        assert!(!slot.status().picked);
    }

    #[tokio::test]
    async fn clearing_with_a_broken_environment_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        write(&path, r#"{"backend":"claude"}"#);
        let slot = ClassifierSlot::boot_with(path.clone(), resolver(env_broken)).unwrap();
        let err = slot.clear().unwrap_err();
        assert!(err.contains("bogus"), "{err}");
        assert_eq!(who(&slot).await.as_deref(), Some("claude"));
        assert!(slot.status().picked);
        assert_eq!(load_choice(&path), Some(ClassifierChoice::Vendor(Vendor::Claude)));
    }

    #[tokio::test]
    async fn a_saved_pick_that_cannot_be_removed_stays_in_force() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be: removing it as a file fails
        // with something other than "not found".
        let path = dir.path().join(CHOICE_FILE);
        std::fs::create_dir(&path).unwrap();
        let slot = ClassifierSlot::fixed(Some(Arc::new(MockClassifier::returning("codex", 1.0))));
        let slot = ClassifierSlot { path: Some(path.clone()), resolver: resolver(env_gemini), ..slot };
        let err = slot.clear().unwrap_err();
        assert!(err.contains("刪除存檔失敗"), "{err}");
        assert_eq!(who(&slot).await.as_deref(), Some("codex"), "nothing may change");
        assert!(path.is_dir());
    }

    #[tokio::test]
    async fn a_fixed_slot_hands_out_what_it_was_given_and_can_still_switch() {
        assert!(ClassifierSlot::fixed(None).current().is_none());
        let slot = ClassifierSlot::fixed(Some(Arc::new(MockClassifier::returning("codex", 1.0))));
        assert_eq!(who(&slot).await.as_deref(), Some("codex"));
        // No file behind it: a switch is in memory only, and still works.
        slot.set(ClassifierChoice::Off).unwrap();
        assert!(slot.current().is_none());
    }

    // ── following the main agent when the configured backend keeps failing ──

    use crate::router::follow::{HandOver, STRIKES};
    use crate::router::{Classification, ClassifierError};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    thread_local! {
        /// What the next calls to the scripted Gemini backend do: `true`
        /// answers, `false` fails. Once the script runs out it fails.
        static SCRIPT: RefCell<VecDeque<bool>> = const { RefCell::new(VecDeque::new()) };
        /// How many times the scripted backend has been asked.
        static ASKED: Cell<u32> = const { Cell::new(0) };
        /// When set, the next call to the scripted backend waits for it.
        static HOLD: RefCell<Option<Arc<tokio::sync::Notify>>> = const { RefCell::new(None) };
    }
    fn script(steps: &[bool]) {
        SCRIPT.with(|s| *s.borrow_mut() = steps.iter().copied().collect());
        ASKED.with(|n| n.set(0));
    }
    fn asked() -> u32 {
        ASKED.with(|n| n.get())
    }
    struct Scripted;
    #[async_trait::async_trait]
    impl Classifier for Scripted {
        async fn classify(&self, _: &str, _: &[&str]) -> Result<Classification, ClassifierError> {
            ASKED.with(|n| n.set(n.get() + 1));
            // A call told to wait stays unanswered until it is let go.
            if let Some(hold) = HOLD.with(|h| h.borrow_mut().take()) {
                hold.notified().await;
            }
            if SCRIPT.with(|s| s.borrow_mut().pop_front()).unwrap_or(false) {
                Ok(Classification { agent: "gemini".into(), confidence: 1.0 })
            } else {
                Err(ClassifierError::Api("backend down".into()))
            }
        }
    }
    /// Gemini follows the script; the others answer with their own name.
    fn build_scripted_gemini(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
        match v {
            Vendor::Gemini => Ok(Arc::new(Scripted)),
            Vendor::Claude | Vendor::Codex => build_named(v),
        }
    }
    /// Gemini answers, but with a name that is not a candidate.
    fn build_gemini_names_a_stranger(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
        match v {
            Vendor::Gemini => Ok(Arc::new(MockClassifier::returning("stranger", 1.0))),
            Vendor::Claude | Vendor::Codex => build_named(v),
        }
    }
    fn main_on(vendor: Option<Vendor>) -> MainVendor {
        Arc::new(move || Box::pin(async move { vendor }))
    }
    /// A slot whose environment names the scripted Gemini backend.
    fn scripted_slot(path: PathBuf, main: Option<Vendor>) -> ClassifierSlot {
        ClassifierSlot::boot_with(path, Resolver { env_choice: env_gemini, build: build_scripted_gemini })
            .unwrap()
            .following(main_on(main))
    }
    /// Ask the classifier the router would get; `Err` = it failed.
    async fn ask(slot: &ClassifierSlot) -> Result<String, String> {
        let live = slot.current().expect("a classifier is in force");
        live.classify("x", NAMES).await.map(|c| c.agent).map_err(|e| e.to_string())
    }
    async fn fail_times(slot: &ClassifierSlot, times: u32) {
        for n in 0..times {
            assert!(ask(slot).await.is_err(), "call {n} should have failed");
        }
    }

    #[tokio::test]
    async fn an_unpicked_backend_that_keeps_failing_hands_over_to_the_main_agents_vendor() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = scripted_slot(path.clone(), Some(Vendor::Claude));
        // One short of the limit: still the configured backend, still failing.
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(slot.standing_in(), None);
        // The failure that reaches the limit is answered by the main agent's vendor.
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        assert_eq!(slot.standing_in(), Some(Vendor::Claude));
        assert_eq!(asked(), STRIKES);
        // From here on the failing backend is not asked again.
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        assert_eq!(asked(), STRIKES);
        // The setting is untouched and nothing was saved.
        assert_eq!(
            slot.status(),
            SlotStatus { active: ClassifierChoice::Vendor(Vendor::Gemini), picked: false }
        );
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn the_hand_over_is_logged_once() {
        script(&[]);
        let (logs, _guard) = crate::bot::stream::test_support::capture_logs();
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        fail_times(&slot, STRIKES - 1).await;
        assert!(!logs.take().contains("until restart"), "not before the limit");
        for _ in 0..4 {
            assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        }
        let out = logs.take();
        assert_eq!(out.matches("until restart").count(), 1, "{out}");
        assert!(out.contains("gemini") && out.contains("claude"), "{out}");
    }

    /// Collects what the slot passes to its hand-over listener.
    fn listen(slot: &ClassifierSlot) -> Arc<std::sync::Mutex<Vec<HandOver>>> {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        slot.on_hand_over(Arc::new(move |event, _| sink.lock().unwrap().push(event)));
        seen
    }

    /// A notice that could not be posted at once is tried again later; by
    /// then the routing may have been changed by hand. What comes with the
    /// hand-over has to say so, or the late notice would name a stand-in and
    /// a retry button that are gone.
    #[tokio::test]
    async fn what_comes_with_a_hand_over_stops_holding_once_the_routing_is_changed_by_hand() {
        type Switch = fn(&ClassifierSlot);
        let switches: [(&str, Switch); 3] = [
            ("turned off", |slot| slot.set(ClassifierChoice::Off).unwrap()),
            ("another vendor picked", |slot| slot.set(ClassifierChoice::Vendor(Vendor::Codex)).unwrap()),
            ("startup setting retried", |slot| drop(slot.clear().unwrap())),
        ];
        for (what, switch) in switches {
            script(&[]);
            let dir = tempfile::tempdir().unwrap();
            let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
            let got = Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = got.clone();
            slot.on_hand_over(Arc::new(move |_, in_force| sink.lock().unwrap().push(in_force)));
            fail_times(&slot, STRIKES - 1).await;
            assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
            let in_force = got.lock().unwrap().pop().expect("the hand-over was passed on");
            // Still true while the stand-in answers, however many messages.
            assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
            assert!(in_force.holds(), "{what}");
            switch(&slot);
            assert!(!in_force.holds(), "{what}");
        }
    }

    #[tokio::test]
    async fn the_hand_over_is_passed_to_the_listener_once_naming_both_vendors() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        let seen = listen(&slot);
        fail_times(&slot, STRIKES - 1).await;
        assert!(seen.lock().unwrap().is_empty(), "nothing is said before the limit");
        for _ in 0..4 {
            assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        }
        assert_eq!(
            *seen.lock().unwrap(),
            vec![HandOver { configured: Vendor::Gemini, now: Vendor::Claude, failures: STRIKES }],
            "said when it happens, not again for each message the stand-in answers"
        );
    }

    #[tokio::test]
    async fn a_hand_over_before_anyone_listens_is_passed_on_when_someone_does() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Codex));
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("codex"));
        let seen = listen(&slot);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![HandOver { configured: Vendor::Gemini, now: Vendor::Codex, failures: STRIKES }]
        );
    }

    #[tokio::test]
    async fn a_hand_over_after_a_retry_is_said_again() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        let seen = listen(&slot);
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        // The retry button: the configured backend is tried afresh, fails
        // again, and is replaced again — a new hand-over, said like the first.
        slot.clear().unwrap();
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(seen.lock().unwrap().len(), 1, "not before the second limit");
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    /// The routing is switched by hand while the call that reaches the limit
    /// is still waiting for its backend. The wrapper that call belongs to is
    /// no longer the one in force, so its hand-over is not news: the chat
    /// would be told a vendor stands in when the screen shows the new setting.
    #[tokio::test]
    async fn a_wrapper_replaced_while_its_last_call_waited_says_nothing() {
        type Switch = fn(&ClassifierSlot);
        let switches: [(&str, Switch); 3] = [
            ("turned off", |slot| slot.set(ClassifierChoice::Off).unwrap()),
            ("another vendor picked", |slot| slot.set(ClassifierChoice::Vendor(Vendor::Codex)).unwrap()),
            ("startup setting retried", |slot| drop(slot.clear().unwrap())),
        ];
        for (what, switch) in switches {
            script(&[]);
            let dir = tempfile::tempdir().unwrap();
            let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
            let seen = listen(&slot);
            fail_times(&slot, STRIKES - 1).await;
            let let_go = Arc::new(tokio::sync::Notify::new());
            HOLD.with(|h| *h.borrow_mut() = Some(let_go.clone()));
            let live = slot.current().expect("a classifier is in force");
            let call = live.classify("x", NAMES);
            let by_hand = async {
                tokio::task::yield_now().await;
                assert_eq!(asked(), STRIKES, "{what}: the call is waiting on its backend");
                switch(&slot);
                let_go.notify_one();
            };
            let (answer, ()) = tokio::join!(call, by_hand);
            // The message in flight is still routed by the stand-in.
            assert_eq!(answer.map(|c| c.agent).ok().as_deref(), Some("claude"), "{what}");
            assert!(seen.lock().unwrap().is_empty(), "{what}: {:?}", seen.lock().unwrap());
            assert_eq!(slot.standing_in(), None, "{what}: the setting in force has no stand-in");
        }
    }

    /// Two messages reach the limit at the same moment: one of them hands
    /// over, the other finds the stand-in already in place. That is one
    /// hand-over, and it is said once.
    #[tokio::test]
    async fn two_calls_reaching_the_limit_together_are_one_hand_over() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        let seen = listen(&slot);
        fail_times(&slot, STRIKES - 1).await;
        let let_go = Arc::new(tokio::sync::Notify::new());
        HOLD.with(|h| *h.borrow_mut() = Some(let_go.clone()));
        let live = slot.current().expect("a classifier is in force");
        // The first call is still waiting on the backend…
        let first = live.classify("x", NAMES);
        // …when a second one fails at once, reaches the limit and hands over.
        let second = async {
            tokio::task::yield_now().await;
            let answer = ask(&slot).await;
            assert_eq!(seen.lock().unwrap().len(), 1, "the second call handed over");
            let_go.notify_one();
            answer
        };
        let (first, second) = tokio::join!(first, second);
        assert_eq!(second.as_deref(), Ok("claude"));
        // The first call fails after that and finds the stand-in in place.
        assert_eq!(first.map(|c| c.agent).ok().as_deref(), Some("claude"));
        assert_eq!(asked(), STRIKES + 1, "both calls went to the configured backend");
        assert_eq!(seen.lock().unwrap().len(), 1, "one hand-over, said once");
    }

    #[tokio::test]
    async fn nothing_is_passed_to_the_listener_when_no_vendor_takes_over() {
        // No other vendor to use.
        for main in [Some(Vendor::Gemini), None] {
            script(&[]);
            let dir = tempfile::tempdir().unwrap();
            let slot = scripted_slot(dir.path().join(CHOICE_FILE), main);
            let seen = listen(&slot);
            fail_times(&slot, STRIKES + 2).await;
            assert!(seen.lock().unwrap().is_empty(), "{main:?}");
        }
        // A backend picked with the button stays, however often it fails.
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        let seen = listen(&slot);
        slot.set(ClassifierChoice::Vendor(Vendor::Gemini)).unwrap();
        fail_times(&slot, STRIKES + 2).await;
        assert!(seen.lock().unwrap().is_empty());
        // A backend that answers before the limit is still the one in place.
        let mut steps = vec![false; (STRIKES - 1) as usize];
        steps.push(true);
        script(&steps);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        let seen = listen(&slot);
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("gemini"));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_backend_picked_with_the_button_is_never_replaced() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = scripted_slot(path.clone(), Some(Vendor::Claude));
        slot.set(ClassifierChoice::Vendor(Vendor::Gemini)).unwrap();
        fail_times(&slot, STRIKES + 2).await;
        assert_eq!(slot.standing_in(), None);
        assert_eq!(asked(), STRIKES + 2, "every message still goes to the picked backend");
        // The same after a restart: the pick comes back from the file.
        let again = scripted_slot(path, Some(Vendor::Claude));
        assert!(again.status().picked);
        fail_times(&again, STRIKES + 2).await;
        assert_eq!(again.standing_in(), None);
    }

    #[tokio::test]
    async fn a_pick_made_after_the_hand_over_wins_at_once_and_clearing_follows_again() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        slot.set(ClassifierChoice::Vendor(Vendor::Codex)).unwrap();
        assert_eq!(ask(&slot).await.as_deref(), Ok("codex"));
        assert_eq!(slot.standing_in(), None);
        // Back to the startup setting: the configured backend is tried afresh
        // and, still failing, is replaced again.
        slot.clear().unwrap();
        assert_eq!(slot.standing_in(), None);
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        assert_eq!(slot.standing_in(), Some(Vendor::Claude));
    }

    #[tokio::test]
    async fn an_answer_in_between_starts_the_count_over() {
        // Two failures, one answer, two failures: never three in a row.
        let mut steps = vec![false; (STRIKES - 1) as usize];
        steps.push(true);
        steps.extend(vec![false; (STRIKES - 1) as usize]);
        script(&steps);
        let dir = tempfile::tempdir().unwrap();
        let slot = scripted_slot(dir.path().join(CHOICE_FILE), Some(Vendor::Claude));
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("gemini"));
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(slot.standing_in(), None);
        // The next failure is the third in a row.
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
    }

    #[tokio::test]
    async fn naming_an_agent_that_is_not_a_candidate_is_an_answer_not_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(
            dir.path().join(CHOICE_FILE),
            Resolver { env_choice: env_gemini, build: build_gemini_names_a_stranger },
        )
        .unwrap()
        .following(main_on(Some(Vendor::Claude)));
        for _ in 0..STRIKES + 2 {
            let err = ask(&slot).await.unwrap_err();
            assert!(err.contains("stranger"), "{err}");
        }
        assert_eq!(slot.standing_in(), None);
    }

    #[tokio::test]
    async fn with_no_other_vendor_to_use_it_stays_put_and_says_so_once() {
        for main in [Some(Vendor::Gemini), None] {
            script(&[]);
            let (logs, _guard) = crate::bot::stream::test_support::capture_logs();
            let dir = tempfile::tempdir().unwrap();
            let slot = scripted_slot(dir.path().join(CHOICE_FILE), main);
            fail_times(&slot, STRIKES + 3).await;
            assert_eq!(slot.standing_in(), None, "{main:?}");
            assert_eq!(asked(), STRIKES + 3, "{main:?}");
            let out = logs.take();
            assert_eq!(out.matches("no other vendor can take over").count(), 1, "{main:?}: {out}");
        }
    }

    #[tokio::test]
    async fn a_stand_in_that_cannot_be_built_leaves_the_configured_backend_in_place() {
        fn build_only_gemini(v: Vendor) -> anyhow::Result<Arc<dyn Classifier>> {
            match v {
                Vendor::Gemini => Ok(Arc::new(Scripted)),
                Vendor::Claude | Vendor::Codex => anyhow::bail!("classifier unavailable: test"),
            }
        }
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(
            dir.path().join(CHOICE_FILE),
            Resolver { env_choice: env_gemini, build: build_only_gemini },
        )
        .unwrap()
        .following(main_on(Some(Vendor::Claude)));
        fail_times(&slot, STRIKES + 2).await;
        assert_eq!(slot.standing_in(), None);
    }

    #[tokio::test]
    async fn the_main_agents_vendor_is_asked_at_the_moment_of_the_hand_over() {
        // The main agent moves to another vendor after boot; the stand-in is
        // the vendor it is on when the limit is reached.
        script(&[]);
        let now_on = Arc::new(std::sync::Mutex::new(Vendor::Claude));
        let read = now_on.clone();
        let main: MainVendor = Arc::new(move || {
            let vendor = *read.lock().unwrap();
            Box::pin(async move { Some(vendor) })
        });
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(
            dir.path().join(CHOICE_FILE),
            Resolver { env_choice: env_gemini, build: build_scripted_gemini },
        )
        .unwrap()
        .following(main);
        *now_on.lock().unwrap() = Vendor::Codex;
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("codex"));
    }

    #[tokio::test]
    async fn a_restart_tries_the_configured_backend_first_again() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CHOICE_FILE);
        let slot = scripted_slot(path.clone(), Some(Vendor::Claude));
        fail_times(&slot, STRIKES - 1).await;
        assert_eq!(ask(&slot).await.as_deref(), Ok("claude"));
        // "Restart" with the backend working again: it is asked, and answers.
        script(&[true]);
        let again = scripted_slot(path, Some(Vendor::Claude));
        assert_eq!(again.standing_in(), None);
        assert_eq!(ask(&again).await.as_deref(), Ok("gemini"));
        assert_eq!(asked(), 1);
    }

    #[tokio::test]
    async fn a_slot_that_was_not_told_to_follow_never_hands_over() {
        script(&[]);
        let dir = tempfile::tempdir().unwrap();
        let slot = ClassifierSlot::boot_with(
            dir.path().join(CHOICE_FILE),
            Resolver { env_choice: env_gemini, build: build_scripted_gemini },
        )
        .unwrap();
        fail_times(&slot, STRIKES + 2).await;
        assert_eq!(slot.standing_in(), None);
    }

    /// The slot only follows when `main` tells it who the main agent is, and
    /// that has to be the same live source scheduled jobs read (the `/model`
    /// override, then the configuration, then the environment) — bridged to a
    /// vendor in one place.
    #[test]
    fn main_tells_the_slot_which_vendor_the_main_agent_is_on() {
        let main: String = include_str!("../main.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = main.find(&["let main_agent", "_vendor"].concat()).expect("main.rs 沒有算主 agent 的廠商");
        let wiring = &main[start..];
        let wiring = &wiring[..wiring.find(&["FileAudit", "Writer::new"].concat()).expect("audit writer")];
        for needle in [
            ["model_admin::", "current_kind(&overrides, &baseline, fallback, &agent)"].concat(),
            ["Vendor::", "of"].concat(),
            ["main_agent_name", ".clone()"].concat(),
            [".following(", "main_agent_vendor)"].concat(),
        ] {
            assert!(wiring.contains(&needle), "main.rs 的分流接線少了 `{needle}`");
        }
    }

    /// `needle` appears as code: on its line, nothing quoted comes before it.
    fn has_call(src: &str, needle: &str) -> bool {
        src.lines().any(|l| l.find(needle).is_some_and(|at| !l[..at].contains('"')))
    }

    #[test]
    fn a_call_inside_a_string_does_not_count_as_wiring() {
        assert!(has_call("    send(&bot, 1, 2, &text).await;", "send("));
        assert!(!has_call("    info!(\"send(\");", "send("));
    }

    /// A hand-over nobody is told about only reaches the log. `main` has to
    /// name a listener on the slot the bot uses, turn the event into the
    /// notice text, and post it through the loop that looks at whether the
    /// hand-over still holds before every try. Each try has to be one plain
    /// attempt: a send that waits out a rate limit, retries or queues on its
    /// own would post the notice after the routing changed, or after a
    /// restart undid the stand-in.
    #[test]
    fn main_posts_a_hand_over_in_the_main_agents_topic() {
        let main: String = include_str!("../main.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let listen = ["services.classifier", ".on_hand_over("].concat();
        let at = main.find(&listen).unwrap_or_else(|| panic!("main.rs 沒有 `{listen}`"));
        let wiring = &main[at..];
        let wiring = &wiring[..wiring.find("}));").expect("listener closure") + 4];
        for needle in [
            ["router_admin::", "hand_over_notice(&event)"].concat(),
            ["router_admin::", "post_hand_over(&in_force, pause, send)"].concat(),
            ["router_admin::", "hand_over_retry_pause;"].concat(),
            ["startup_notify::", "send_once(&bot, chat_id, thread_id, &text)"].concat(),
        ] {
            assert!(has_call(wiring, &needle), "換手通知的接線少了 `{needle}`：{wiring}");
        }
        for banned in [["tg_", "sender"].concat(), [".send_", "single("].concat()] {
            assert!(!wiring.contains(&banned), "每一次嘗試只能是單純的一次送出，不能用 `{banned}`：{wiring}");
        }
    }

    /// The one attempt really is one: a single request, with no sleep, no
    /// retry and no queue inside it.
    #[test]
    fn one_attempt_at_a_notice_neither_waits_nor_retries_nor_queues() {
        let src: String = include_str!("../startup_notify.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let start = src.find(&["pub async fn send_", "once("].concat()).expect("startup_notify 沒有單次送出");
        let body = &src[start..];
        let body = &body[..body.find("\n}\n").expect("end of the function")];
        assert_eq!(body.matches(".await").count(), 1, "一次送出只有一個請求：{body}");
        assert!(has_call(body, &["bot", ".send("].concat()), "{body}");
        for banned in ["sleep", "loop", "for ", "while ", "outbox", "park"] {
            assert!(!body.contains(banned), "單次送出裡不能有 `{banned}`：{body}");
        }
        assert!(body.contains("-> bool"), "要回報有沒有送出去：{body}");
        let said = body.replace(char::is_whitespace, "");
        assert!(said.contains("Ok(_)=>true") && said.contains("false}"), "拒收要回報成沒送出去：{body}");
    }

    /// Boot must go through the saved pick. A `main` that builds the
    /// classifier from the environment alone would make every pick last only
    /// until the next restart — with every test in this file still green.
    #[test]
    fn main_boots_the_slot_from_the_data_directory() {
        let main: String = include_str!("../main.rs")
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let needle = ["ClassifierSlot::", "boot(&data_dir)"].concat();
        assert!(main.contains(&needle), "main.rs 沒有用 {needle} 建立分流器");
    }
}
