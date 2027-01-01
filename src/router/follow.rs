//! Keeps unaddressed-message routing working when the classifier the startup
//! settings name stops answering, and keeps its failures visible.
//!
//! [`Following`] wraps that classifier. After [`STRIKES`] failures in a row it
//! asks which vendor the main agent is on right now and classifies with that
//! vendor's backend instead, for as long as this process lives.
//!
//! Going back: nothing is saved, so a restart tries the configured backend
//! first again; so does the retry button the 分流 screen offers while a
//! stand-in is classifying (it rebuilds the startup setting). There is no
//! background re-probe of the failed backend.
//!
//! A backend chosen with the 分流 button is never wrapped: a pick made by hand
//! stays in force even while it fails (its failures are still logged).
//!
//! A hand-over is also said in the chat, once: [`Notices`] carries it to
//! whoever posts it (the main agent's topic in production). The log line
//! alone would leave the chat showing a backend that is no longer answering.
//! It comes with an [`InForce`], which turns false once the wrapper has been
//! replaced — whoever posts it can tell a notice that is still true from one
//! that would describe routing no longer in force.
//!
//! [`WarnGate`] is the rate limit on the warning a failed classification of a
//! General-topic message leaves behind.

use super::classifier::{Classification, Classifier, ClassifierError};
use crate::bot::vendor::Vendor;
use async_trait::async_trait;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tracing::warn;

/// Which vendor the main agent is on at the moment of asking; `None` when
/// that cannot be told.
pub type MainVendor =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<Vendor>> + Send>> + Send + Sync>;

/// Builds one vendor's classifier (the vendor-contract factory in production).
pub type Build = fn(Vendor) -> anyhow::Result<Arc<dyn Classifier>>;

// Three failures in a row before another vendor takes over. Not one: a single
// timeout would move routing away for the rest of the process. Not a probe at
// boot: it would spend a subscription call on every start and still only
// prove the backend worked at that one moment.
/// Consecutive failures after which the main agent's vendor takes over.
pub const STRIKES: u32 = 3;

/// One hand-over: the backend the startup settings name stopped answering
/// and another vendor classifies in its place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandOver {
    /// The backend the startup settings name.
    pub configured: Vendor,
    /// The vendor classifying in its place.
    pub now: Vendor,
    /// Failures in a row that led here.
    pub failures: u32,
}

/// Whether the hand-over it came with still describes the routing in force.
/// It stops holding when the slot replaces the wrapper (a pick, turning
/// routing off, the retry button); a restart ends the process and it with it.
#[derive(Clone, Default)]
pub struct InForce {
    ended: Arc<AtomicBool>,
}

impl InForce {
    /// `true` until the wrapper has been replaced.
    pub fn holds(&self) -> bool {
        !self.ended.load(Ordering::SeqCst)
    }

    pub(crate) fn end(&self) {
        self.ended.store(true, Ordering::SeqCst);
    }
}

/// Receives each hand-over (production: a message in the main agent's topic).
pub type Notifier = Arc<dyn Fn(HandOver, InForce) + Send + Sync>;

/// Hand-overs on their way to whoever says them in the chat. The receiver is
/// set after boot, once the topic to post in is known.
#[derive(Default)]
pub struct Notices {
    state: Mutex<Outbox>,
}

#[derive(Default)]
struct Outbox {
    notifier: Option<Notifier>,
    // Only the latest is kept while nobody listens: an earlier hand-over was
    // undone by the retry that led to this one, so saying it later would
    // describe a state that no longer holds.
    waiting: Option<(HandOver, InForce)>,
}

impl Notices {
    /// Where hand-overs go from now on. One raised before this was set is
    /// delivered now.
    pub fn set_notifier(&self, notifier: Notifier) {
        let waiting = {
            let mut outbox = self.state.lock().unwrap_or_else(|e| e.into_inner());
            outbox.notifier = Some(notifier.clone());
            outbox.waiting.take()
        };
        if let Some((event, in_force)) = waiting {
            notifier(event, in_force);
        }
    }

    /// Say one hand-over, or keep it until someone listens.
    pub fn raise(&self, event: HandOver, in_force: InForce) {
        let notifier = {
            let mut outbox = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match &outbox.notifier {
                Some(notifier) => notifier.clone(),
                None => {
                    outbox.waiting = Some((event, in_force));
                    return;
                }
            }
        };
        notifier(event, in_force);
    }
}

#[derive(Default)]
struct Watch {
    /// Failures since the configured backend last answered.
    strikes: u32,
    /// The vendor classifying in its place, once it has been handed over.
    stand_in: Option<(Vendor, Arc<dyn Classifier>)>,
    /// "No other vendor to hand over to" has been logged.
    said_stuck: bool,
}

/// The classifier the startup settings name, with the main agent's vendor
/// standing in once it has failed [`STRIKES`] times in a row.
pub struct Following {
    vendor: Vendor,
    configured: Arc<dyn Classifier>,
    main_vendor: MainVendor,
    build: Build,
    notices: Arc<Notices>,
    /// Holds until another setting replaces this wrapper ([`Self::retire`]).
    in_force: InForce,
    watch: Mutex<Watch>,
}

impl Following {
    /// Wrap `configured`, which is `vendor`'s classifier. A hand-over is
    /// raised on `notices`.
    pub fn new(
        vendor: Vendor,
        configured: Arc<dyn Classifier>,
        main_vendor: MainVendor,
        build: Build,
        notices: Arc<Notices>,
    ) -> Self {
        Self {
            vendor,
            configured,
            main_vendor,
            build,
            notices,
            in_force: InForce::default(),
            watch: Mutex::new(Watch::default()),
        }
    }

    /// The vendor classifying in place of the configured one, if it has been
    /// handed over.
    pub fn standing_in(&self) -> Option<Vendor> {
        self.watch().stand_in.as_ref().map(|(v, _)| *v)
    }

    /// Told by the slot when another setting takes this wrapper's place. A
    /// call still waiting on it is answered as before, but a hand-over it
    /// reaches from then on is not raised on [`Notices`], and one already
    /// raised stops being [`InForce`].
    pub fn retire(&self) {
        self.in_force.end();
    }

    fn watch(&self) -> MutexGuard<'_, Watch> {
        self.watch.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stand_in(&self) -> Option<Arc<dyn Classifier>> {
        self.watch().stand_in.as_ref().map(|(_, c)| c.clone())
    }

    /// Count one failure; `true` once the run is long enough to hand over.
    fn strike(&self) -> bool {
        let mut watch = self.watch();
        watch.strikes = watch.strikes.saturating_add(1);
        watch.strikes >= STRIKES
    }

    /// Put the main agent's vendor in place, saying so once — in the log and
    /// on [`Notices`]. `None` when
    /// there is no other vendor to use — said once as well, and asked again
    /// on the next failure, so a later `/model` switch of the main agent is
    /// picked up.
    async fn hand_over(&self) -> Option<Arc<dyn Classifier>> {
        let main = (self.main_vendor)().await;
        let built = match main {
            None => Err("the main agent's vendor is not known".to_string()),
            Some(v) if v == self.vendor => {
                Err("the main agent is on the same vendor".to_string())
            }
            Some(v) => (self.build)(v).map(|c| (v, c)).map_err(|e| e.to_string()),
        };
        let mut watch = self.watch();
        if let Some((_, c)) = &watch.stand_in {
            // Another message got here first; it has already said so.
            return Some(c.clone());
        }
        match built {
            Ok((v, c)) => {
                warn!(target: "kage::router", configured = self.vendor.key(), now = v.key(),
                    failures = watch.strikes,
                    "configured classifier keeps failing — the main agent's vendor classifies until restart");
                let failures = watch.strikes;
                watch.stand_in = Some((v, c.clone()));
                drop(watch);
                // On purpose not said once replaced: the setting in force is
                // the one just chosen by hand, and the chat would be told of a
                // stand-in (and a retry button) the screen no longer shows.
                if self.in_force.holds() {
                    self.notices.raise(
                        HandOver { configured: self.vendor, now: v, failures },
                        self.in_force.clone(),
                    );
                }
                Some(c)
            }
            Err(why) => {
                if !watch.said_stuck {
                    watch.said_stuck = true;
                    warn!(target: "kage::router", configured = self.vendor.key(), reason = %why,
                        failures = watch.strikes,
                        "configured classifier keeps failing and no other vendor can take over");
                }
                None
            }
        }
    }
}

#[async_trait]
impl Classifier for Following {
    async fn classify(
        &self,
        text: &str,
        candidates: &[&str],
    ) -> Result<Classification, ClassifierError> {
        if let Some(stand_in) = self.stand_in() {
            // Handed over: the configured backend is not asked again in this
            // process. If the stand-in fails too, its error goes to the
            // router like any other; there is no third backend.
            return stand_in.classify(text, candidates).await;
        }
        let failure = match self.configured.classify(text, candidates).await {
            // A name that is not a candidate is still an answer: the backend
            // ran. Only calls that got no answer count towards the limit.
            answered @ (Ok(_) | Err(ClassifierError::UnknownAgent(_))) => {
                self.watch().strikes = 0;
                return answered;
            }
            Err(failure) => failure,
        };
        if !self.strike() {
            return Err(failure);
        }
        match self.hand_over().await {
            // The message that reached the limit is classified by the
            // stand-in straight away instead of being the last one lost.
            Some(stand_in) => stand_in.classify(text, candidates).await,
            None => Err(failure),
        }
    }
}

/// Lets one warning through per [`WarnGate::EVERY`] and counts the ones it
/// held back, so a backend that fails on every message writes a line now and
/// then instead of one per message.
pub struct WarnGate {
    state: Mutex<Gate>,
}

struct Gate {
    last: Option<Instant>,
    skipped: u64,
}

impl WarnGate {
    // One line per ten minutes, carrying how many were held back. Not every
    // failure: a dead backend fails on each General message. Not once per
    // process: a second outage hours later has to show up too.
    /// Shortest time between two lines.
    pub const EVERY: Duration = Duration::from_secs(600);

    /// A gate that lets the first warning through.
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(Gate { last: None, skipped: 0 }),
        }
    }

    /// `Some(n)` when a line may be written at `now`; `n` is how many were
    /// held back since the last one. `None` = hold this one back.
    pub fn admit(&self, now: Instant) -> Option<u64> {
        let mut gate = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let open = gate
            .last
            .is_none_or(|last| now.saturating_duration_since(last) >= Self::EVERY);
        if !open {
            gate.skipped += 1;
            return None;
        }
        gate.last = Some(now);
        Some(std::mem::take(&mut gate.skipped))
    }
}

impl Default for WarnGate {
    fn default() -> Self {
        Self::new()
    }
}

/// The gate every production [`super::Router`] shares. Routers are built per
/// message, so the limit has to live outside them.
pub static GENERAL_FAILURES: WarnGate = WarnGate::new();

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_gate_lets_one_line_through_per_interval_and_counts_the_rest() {
        let gate = WarnGate::new();
        let t0 = Instant::now();
        assert_eq!(gate.admit(t0), Some(0), "the first failure is always written");
        assert_eq!(gate.admit(t0 + Duration::from_secs(1)), None);
        assert_eq!(gate.admit(t0 + WarnGate::EVERY - Duration::from_secs(1)), None);
        assert_eq!(gate.admit(t0 + WarnGate::EVERY), Some(2), "the next line says how many were held back");
        assert_eq!(gate.admit(t0 + WarnGate::EVERY + Duration::from_secs(1)), None);
        assert_eq!(gate.admit(t0 + WarnGate::EVERY * 2), Some(1));
    }

    fn hand_over(now: Vendor) -> HandOver {
        HandOver { configured: Vendor::Gemini, now, failures: STRIKES }
    }

    fn listener() -> (Notifier, Arc<Mutex<Vec<HandOver>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        (Arc::new(move |event, _| sink.lock().unwrap().push(event)), seen)
    }

    #[test]
    fn a_hand_over_raised_before_anyone_listens_is_delivered_once_someone_does() {
        let notices = Notices::default();
        notices.raise(hand_over(Vendor::Claude), InForce::default());
        let (notifier, seen) = listener();
        notices.set_notifier(notifier);
        assert_eq!(*seen.lock().unwrap(), vec![hand_over(Vendor::Claude)]);
        notices.raise(hand_over(Vendor::Codex), InForce::default());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![hand_over(Vendor::Claude), hand_over(Vendor::Codex)],
            "later ones go straight through, and the early one is not said twice"
        );
    }

    #[test]
    fn what_tells_a_notice_is_still_true_reaches_the_listener_with_it() {
        let notices = Notices::default();
        let in_force = InForce::default();
        let got = Arc::new(Mutex::new(Vec::new()));
        let sink = got.clone();
        notices.raise(hand_over(Vendor::Claude), in_force.clone());
        notices.set_notifier(Arc::new(move |_, in_force| sink.lock().unwrap().push(in_force)));
        notices.raise(hand_over(Vendor::Codex), in_force.clone());
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 2, "the one that waited and the one that went straight through");
        assert!(got.iter().all(InForce::holds));
        in_force.end();
        assert!(!got.iter().any(InForce::holds), "the same flag, not a copy of its value");
    }

    #[test]
    fn only_the_latest_hand_over_waits_for_a_listener() {
        let notices = Notices::default();
        notices.raise(hand_over(Vendor::Claude), InForce::default());
        notices.raise(hand_over(Vendor::Codex), InForce::default());
        let (notifier, seen) = listener();
        notices.set_notifier(notifier);
        assert_eq!(*seen.lock().unwrap(), vec![hand_over(Vendor::Codex)]);
    }

    #[test]
    fn a_new_listener_does_not_hear_what_the_last_one_was_told() {
        let notices = Notices::default();
        notices.raise(hand_over(Vendor::Claude), InForce::default());
        let (first, heard_first) = listener();
        notices.set_notifier(first);
        let (second, heard_second) = listener();
        notices.set_notifier(second);
        assert_eq!(heard_first.lock().unwrap().len(), 1);
        assert!(heard_second.lock().unwrap().is_empty());
    }

    #[test]
    fn a_clock_reading_from_before_the_last_line_is_held_back_not_a_panic() {
        let gate = WarnGate::new();
        let t0 = Instant::now();
        assert_eq!(gate.admit(t0 + Duration::from_secs(5)), Some(0));
        assert_eq!(gate.admit(t0), None);
    }
}
