//! Free-space watch: says so the moment free space on the data disk drops
//! below a threshold, instead of leaving it to the nightly report.
//!
//! Every [`TICK`] the loop measures the filesystem holding the data
//! directory. The first reading below the threshold posts one notice into
//! the main agent's topic, and posts it again at every reading until
//! Telegram has taken it. After that nothing more is sent while space stays
//! low; the watch re-arms once free space is back at the threshold plus
//! [`REARM_PERCENT`] of the disk, so a reading that hovers around the
//! threshold does not repeat the notice.
//!
//! Whether a notice is outstanding is kept in memory and in
//! `<data_dir>/disk_watch/warned`, so a restart while space is still low does
//! not repeat it. When that file cannot be written (the disk may be
//! completely full) the in-memory flag still holds for the life of the
//! process.
//!
//! The notice is fixed text with sizes only: no model turn, no paths, and
//! nothing that differs by vendor.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::config::schema::DiskWatchSpec;

/// How often free space is measured.
pub const TICK: Duration = Duration::from_secs(300);
/// Without a configured threshold, the notice is sent below the smaller of
/// this many GiB and [`DEFAULT_WARN_PERCENT`] of the disk.
pub const DEFAULT_WARN_GIB: u64 = 40;
/// See [`DEFAULT_WARN_GIB`].
pub const DEFAULT_WARN_PERCENT: u64 = 15;
/// After a notice, free space must be back at the threshold plus this share
/// of the disk before another one can be sent.
pub const REARM_PERCENT: u64 = 5;

const GIB: u64 = 1024 * 1024 * 1024;

fn percent_of(total_bytes: u64, percent: u64) -> u64 {
    (u128::from(total_bytes) * u128::from(percent) / 100) as u64
}

/// Free space, in bytes, below which the notice is sent; `None` = the watch
/// is off. `Some(0)` turns it off, any other value is that many GiB, and no
/// value is the smaller of [`DEFAULT_WARN_GIB`] GiB and
/// [`DEFAULT_WARN_PERCENT`] of the disk, so a small disk is not permanently
/// below the line.
pub fn warn_threshold_bytes(total_bytes: u64, warn_free_gib: Option<u64>) -> Option<u64> {
    match warn_free_gib {
        Some(0) => None,
        Some(n) => Some(n.saturating_mul(GIB)),
        None => Some((DEFAULT_WARN_GIB * GIB).min(percent_of(total_bytes, DEFAULT_WARN_PERCENT))),
    }
}

/// Free space, in bytes, at which a sent notice stops holding back the next.
pub fn rearm_bytes(total_bytes: u64, threshold_bytes: u64) -> u64 {
    threshold_bytes.saturating_add(percent_of(total_bytes, REARM_PERCENT))
}

/// `bytes` in GiB with one decimal, rounded down.
fn gib_floor(bytes: u64) -> String {
    let tenths = u128::from(bytes) * 10 / u128::from(GIB);
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// `bytes` in GiB with one decimal, rounded up.
fn gib_ceil(bytes: u64) -> String {
    let tenths = (u128::from(bytes) * 10).div_ceil(u128::from(GIB));
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// The notice. Free space is rounded down and both lines are rounded up, so
/// a reading just under the threshold never prints as equal to it. Sizes
/// only: no path, no host name.
pub fn notice_text(free_bytes: u64, threshold_bytes: u64, rearm_bytes: u64) -> String {
    format!(
        "⚠️ 磁碟剩 {} GiB，低於警告門檻 {} GiB，請清理空間。這則只通知一次：可用空間回到 {} GiB 以上之後，再低於門檻才會再通知。",
        gib_floor(free_bytes),
        gib_ceil(threshold_bytes),
        gib_ceil(rearm_bytes),
    )
}

/// `<data_dir>/disk_watch/warned`: present while a notice is outstanding.
pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("disk_watch").join("warned")
}

/// Posts a line into the main agent's topic. Resolves to whether Telegram
/// took it: `false` means it is not on screen and nothing is queued to put it
/// there, so the watch has to post it again.
pub type Poster = Arc<dyn Fn(String) -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// Measures the disk: `(free, total)` bytes, or why it could not be read.
pub type Probe =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(u64, u64), String>> + Send>> + Send + Sync>;

/// What the watch remembers between readings.
#[derive(Debug)]
pub struct Watch {
    state: PathBuf,
    warned: bool,
}

impl Watch {
    /// Picks up where the last process left off: a notice sent before a
    /// restart is still outstanding after it.
    pub fn load(data_dir: &Path) -> Self {
        let state = state_path(data_dir);
        let warned = state.exists();
        Self { state, warned }
    }

    /// Whether a notice has been sent and space has not recovered since.
    pub fn warned(&self) -> bool {
        self.warned
    }

    /// The flag in memory is what the loop goes by. A state file that cannot
    /// be written costs at most one repeated notice after a restart, never
    /// one every tick.
    fn mark_warned(&mut self) {
        self.warned = true;
        let written = match self.state.parent() {
            Some(dir) => std::fs::create_dir_all(dir),
            None => Ok(()),
        }
        .and_then(|()| std::fs::write(&self.state, b"1\n"));
        if let Err(e) = written {
            warn!(target: "kage::disk", "low-space notice state kept in memory only: {e}");
        }
    }

    /// The file is missing here only when it could not be written earlier
    /// or was removed by hand; either way the flag in memory is cleared.
    fn rearm(&mut self) {
        self.warned = false;
        if let Err(e) = std::fs::remove_file(&self.state) {
            warn!(target: "kage::disk", "low-space notice state not cleared: {e}");
        }
    }
}

/// One reading. Below the threshold with no notice outstanding: post one and
/// remember it only once Telegram took it, so a notice that did not go out
/// is posted again on the next tick, for as long as space stays low. With a notice outstanding: nothing is sent, and the watch
/// re-arms when space is back at the re-arm line. A reading that fails is
/// logged and changes nothing.
pub async fn wake(watch: &mut Watch, warn_free_gib: Option<u64>, probe: &Probe, post: &Poster) {
    let (free, total) = match probe().await {
        Ok(reading) => reading,
        Err(e) => {
            warn!(target: "kage::disk", "free space not readable: {e}");
            return;
        }
    };
    let Some(threshold) = warn_threshold_bytes(total, warn_free_gib) else { return };
    let rearm = rearm_bytes(total, threshold);
    if watch.warned {
        if free >= rearm {
            info!(target: "kage::disk", free, rearm, "free space recovered; low-space notice re-armed");
            watch.rearm();
        }
        return;
    }
    if free >= threshold {
        return;
    }
    if !post(notice_text(free, threshold, rearm)).await {
        warn!(target: "kage::disk", free, threshold, "low-space notice not sent; will try again");
        return;
    }
    info!(target: "kage::disk", free, threshold, "low-space notice sent");
    watch.mark_warned();
}

/// [`run`] with the measurement spelled out. Returns at once when the watch
/// is turned off; otherwise measures now and then every [`TICK`], forever.
/// Turned off, an earlier notice is forgotten: nothing watched the disk in
/// between, so turning the watch back on starts from the disk as it is then.
pub async fn run_with(data_dir: PathBuf, spec: DiskWatchSpec, probe: Probe, post: Poster) {
    let mut watch = Watch::load(&data_dir);
    if spec.warn_free_gib == Some(0) {
        if watch.warned() {
            watch.rearm();
        }
        info!(target: "kage::disk", "free-space watch is off (disk_watch.warn_free_gib: 0)");
        return;
    }
    loop {
        wake(&mut watch, spec.warn_free_gib, &probe, &post).await;
        tokio::time::sleep(TICK).await;
    }
}

/// Watch the filesystem holding `data_dir`. The measurement runs off the
/// async workers: a filesystem that stops answering stalls this loop only.
pub async fn run(data_dir: PathBuf, spec: DiskWatchSpec, post: Poster) {
    let dir = data_dir.clone();
    let probe: Probe = Arc::new(move || {
        let dir = dir.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || super::disk_cleanup::free_space(&dir))
                .await
                .unwrap_or_else(|e| Err(format!("measurement did not finish: {e}")))
        })
    });
    run_with(data_dir, spec, probe, post).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// A 400 GiB disk: threshold 40 GiB, re-arm line 60 GiB.
    const TOTAL: u64 = 400 * GIB;

    type Reading = Result<(u64, u64), String>;

    /// Hands out `readings` in order, then repeats the last one; counts calls.
    fn probe_of(readings: Vec<Reading>, calls: &Arc<AtomicUsize>) -> Probe {
        let queue = Arc::new(Mutex::new(VecDeque::from(readings)));
        let calls = calls.clone();
        Arc::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            let mut q = queue.lock().unwrap();
            let reading = if q.len() > 1 { q.pop_front().unwrap() } else { q.front().cloned().unwrap() };
            Box::pin(async move { reading })
        })
    }

    /// `gib` GiB free on the [`TOTAL`] disk. Use halves and quarters: they
    /// are exact in binary, so the byte count is too.
    fn free(gib: f64) -> Reading {
        Ok(((gib * GIB as f64) as u64, TOTAL))
    }

    fn poster(out: &Arc<Mutex<Vec<String>>>) -> Poster {
        let out = out.clone();
        Arc::new(move |text| {
            let out = out.clone();
            Box::pin(async move {
                out.lock().unwrap().push(text);
                true
            })
        })
    }

    fn sent() -> Arc<Mutex<Vec<String>>> {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn calls() -> Arc<AtomicUsize> {
        Arc::new(AtomicUsize::new(0))
    }

    /// Feeds the readings through one `Watch`, one `wake` each.
    async fn feed(watch: &mut Watch, warn_free_gib: Option<u64>, readings: Vec<Reading>, post: &Poster) {
        let n = readings.len();
        let probe = probe_of(readings, &calls());
        for _ in 0..n {
            wake(watch, warn_free_gib, &probe, post).await;
        }
    }

    // a — the loop really measures: once at start, then once per tick.
    #[tokio::test(start_paused = true)]
    async fn the_loop_measures_at_start_and_then_every_tick() {
        let dir = tempfile::tempdir().unwrap();
        let n = calls();
        let out = sent();
        let task = tokio::spawn(run_with(
            dir.path().to_path_buf(),
            DiskWatchSpec::default(),
            probe_of(vec![free(39.5)], &n),
            poster(&out),
        ));
        tokio::time::sleep(TICK * 3 + Duration::from_secs(1)).await;
        assert_eq!(n.load(Ordering::SeqCst), 4, "at start and after each of three ticks");
        assert_eq!(out.lock().unwrap().len(), 1, "four low readings, one notice");
        assert!(state_path(dir.path()).exists(), "the loop keeps its state under the data dir");
        task.abort();
    }

    // b — low three times in a row is one notice; the threshold itself is not low.
    #[tokio::test]
    async fn three_low_readings_in_a_row_send_one_notice() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let mut watch = Watch::load(dir.path());
        feed(&mut watch, None, vec![free(39.5), free(38.0), free(35.0)], &poster(&out)).await;
        let got = out.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("磁碟剩 39.5 GiB"), "{}", got[0]);
        assert!(got[0].contains("門檻 40.0 GiB"), "{}", got[0]);
        assert!(got[0].contains("回到 60.0 GiB"), "{}", got[0]);
        assert!(watch.warned());
    }

    #[tokio::test]
    async fn a_reading_equal_to_the_threshold_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let mut watch = Watch::load(dir.path());
        feed(&mut watch, None, vec![free(40.0), free(100.0)], &poster(&out)).await;
        assert!(out.lock().unwrap().is_empty());
        assert!(!watch.warned());
        assert!(!state_path(dir.path()).exists());
    }

    // c — a partial recovery does not re-arm; reaching the re-arm line does.
    #[tokio::test]
    async fn a_partial_recovery_does_not_rearm_and_a_full_one_does() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let post = poster(&out);
        let mut watch = Watch::load(dir.path());
        // Low, back above the threshold but short of 60, low again.
        feed(&mut watch, None, vec![free(39.0), free(59.75), free(39.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 1, "still the first notice");
        assert!(state_path(dir.path()).exists());
        // Exactly at the re-arm line: armed again, the file is gone.
        feed(&mut watch, None, vec![free(60.0)], &post).await;
        assert!(!watch.warned());
        assert!(!state_path(dir.path()).exists());
        assert_eq!(out.lock().unwrap().len(), 1, "recovering sends nothing");
        feed(&mut watch, None, vec![free(39.0), free(38.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 2, "the second drop is a second notice");
    }

    // d — a disk that cannot be read sends nothing and does not panic.
    #[tokio::test]
    async fn an_unreadable_disk_sends_nothing_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let post = poster(&out);
        let mut watch = Watch::load(dir.path());
        feed(&mut watch, None, vec![Err("no such device".into()), Err("no such device".into())], &post).await;
        assert!(out.lock().unwrap().is_empty());
        assert!(!watch.warned());
        // The next good reading is acted on as usual.
        feed(&mut watch, None, vec![free(39.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 1);
        // And a failed reading while a notice is outstanding does not re-arm.
        feed(&mut watch, None, vec![Err("no such device".into()), free(39.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 1);
    }

    // e — a notice that was not sent is not remembered and is tried again.
    #[tokio::test]
    async fn a_notice_that_was_not_sent_is_tried_again_on_the_next_tick() {
        let dir = tempfile::tempdir().unwrap();
        let mut watch = Watch::load(dir.path());
        let attempts = calls();
        let refuse: Poster = {
            let attempts = attempts.clone();
            Arc::new(move |_| {
                attempts.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { false })
            })
        };
        feed(&mut watch, None, vec![free(39.0)], &refuse).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(!watch.warned(), "not remembered after a failed post");
        assert!(!state_path(dir.path()).exists());
        let out = sent();
        feed(&mut watch, None, vec![free(39.0), free(39.0)], &poster(&out)).await;
        assert_eq!(out.lock().unwrap().len(), 1, "sent on the next tick, then once only");
    }

    // f — a restart while space is still low does not repeat the notice.
    #[tokio::test]
    async fn a_restart_while_still_low_does_not_repeat_the_notice() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let post = poster(&out);
        let mut before = Watch::load(dir.path());
        feed(&mut before, None, vec![free(39.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 1);
        // New process, same data dir.
        let mut after = Watch::load(dir.path());
        assert!(after.warned());
        feed(&mut after, None, vec![free(38.0), free(10.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 1);
        // It still re-arms from the remembered state.
        feed(&mut after, None, vec![free(70.0), free(39.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 2);
    }

    // g — a state file that cannot be written still means one notice only.
    #[tokio::test]
    async fn an_unwritable_state_file_still_sends_only_once() {
        let dir = tempfile::tempdir().unwrap();
        // A plain file where the state directory should be: nothing can be
        // created under it, whoever runs the test.
        std::fs::write(dir.path().join("disk_watch"), b"in the way").unwrap();
        let out = sent();
        let post = poster(&out);
        let mut watch = Watch::load(dir.path());
        assert!(!watch.warned());
        feed(&mut watch, None, vec![free(39.0), free(38.0), free(37.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 1, "memory is what the loop goes by");
        assert!(watch.warned());
        assert!(!state_path(dir.path()).exists(), "the file really was not written");
        // Recovery and a second drop still work without the file.
        feed(&mut watch, None, vec![free(60.0), free(39.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 2);
    }

    // h — thresholds and the setting.
    #[test]
    fn the_default_threshold_is_the_smaller_of_40_gib_and_15_percent() {
        assert_eq!(warn_threshold_bytes(439 * GIB, None), Some(40 * GIB));
        let small = warn_threshold_bytes(29 * GIB, None).unwrap();
        let expected = 29 * GIB / 100 * 15; // 4.35 GiB
        assert!(small.abs_diff(expected) < 1024, "{small} vs {expected}");
        assert_eq!(gib_floor(small), "4.3");
        assert_eq!(warn_threshold_bytes(TOTAL, Some(50)), Some(50 * GIB));
        assert_eq!(warn_threshold_bytes(TOTAL, Some(1)), Some(1_073_741_824), "the unit is GiB");
        assert_eq!(warn_threshold_bytes(29 * GIB, Some(50)), Some(50 * GIB), "a set value is taken as is");
        assert_eq!(warn_threshold_bytes(TOTAL, Some(0)), None);
    }

    #[test]
    fn the_rearm_line_is_the_threshold_plus_5_percent_of_the_disk() {
        assert_eq!(rearm_bytes(TOTAL, 40 * GIB), 60 * GIB);
        assert_eq!(rearm_bytes(TOTAL, 50 * GIB), 70 * GIB);
        assert_eq!(rearm_bytes(u64::MAX, u64::MAX), u64::MAX, "saturates");
    }

    #[tokio::test]
    async fn zero_turns_the_notice_off_and_a_set_value_replaces_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let post = poster(&out);
        let mut off = Watch::load(dir.path());
        feed(&mut off, Some(0), vec![free(0.0), free(0.25)], &post).await;
        assert!(out.lock().unwrap().is_empty(), "0 = off, however little is left");
        assert!(!off.warned());
        let mut set = Watch::load(dir.path());
        // 45 GiB: fine by default, low when the threshold is 50.
        feed(&mut set, None, vec![free(45.0)], &post).await;
        assert!(out.lock().unwrap().is_empty());
        feed(&mut set, Some(50), vec![free(45.0)], &post).await;
        let got = out.lock().unwrap().clone();
        assert_eq!(got.len(), 1);
        assert!(got[0].contains("門檻 50.0 GiB") && got[0].contains("回到 70.0 GiB"), "{}", got[0]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_watch_that_is_off_does_not_measure() {
        let dir = tempfile::tempdir().unwrap();
        let n = calls();
        let off = DiskWatchSpec { warn_free_gib: Some(0) };
        let done = tokio::time::timeout(
            TICK * 2,
            run_with(dir.path().to_path_buf(), off, probe_of(vec![free(0.0)], &n), poster(&sent())),
        )
        .await;
        assert!(done.is_ok(), "returns instead of looping");
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn turning_the_watch_off_forgets_an_outstanding_notice() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let post = poster(&out);
        let mut watch = Watch::load(dir.path());
        feed(&mut watch, None, vec![free(39.0)], &post).await;
        assert!(state_path(dir.path()).exists());
        // Started again with the watch turned off.
        let off = DiskWatchSpec { warn_free_gib: Some(0) };
        let done = tokio::time::timeout(
            TICK * 2,
            run_with(dir.path().to_path_buf(), off, probe_of(vec![free(39.0)], &calls()), post.clone()),
        )
        .await;
        assert!(done.is_ok(), "returns instead of looping");
        assert!(!state_path(dir.path()).exists());
        // Turned back on while space is still low: said again.
        let mut again = Watch::load(dir.path());
        feed(&mut again, None, vec![free(39.0)], &post).await;
        assert_eq!(out.lock().unwrap().len(), 2);
    }

    #[test]
    fn the_setting_is_optional_at_every_level() {
        let absent: DiskWatchSpec = serde_yaml::from_str("{}").unwrap();
        assert_eq!(absent.warn_free_gib, None);
        let off: DiskWatchSpec = serde_yaml::from_str("warn_free_gib: 0").unwrap();
        assert_eq!(off.warn_free_gib, Some(0));
        // A whole configuration file without the section still loads.
        let minimal = "\
version: 1
roles:
  owner: {chat_id: -100000001, user_id: 100000001, full_access: true}
agents:
  - name: Alpha
    repo_path: ./agents/alpha
    thread_id: 4
    boundary: {allowed_roles: [owner]}
kokoro: {path: ./agents/alpha}
routing: {classifier_model: unused, reviewer_model: unused, fallback_agent: Alpha}
reviewer: {pii_patterns_file: ./reviewer/pii.yaml}
audit: {}
admin: {enabled_actions: []}
";
        let cfg: crate::config::schema::Config = serde_yaml::from_str(minimal).unwrap();
        assert_eq!(cfg.disk_watch, DiskWatchSpec::default());
        let with = format!("{minimal}disk_watch:\n  warn_free_gib: 25\n");
        let cfg: crate::config::schema::Config = serde_yaml::from_str(&with).unwrap();
        assert_eq!(cfg.disk_watch.warn_free_gib, Some(25));
    }

    #[test]
    fn the_notice_has_sizes_only_and_never_reads_as_equal_to_the_threshold() {
        // One byte under a threshold that is not a round tenth.
        let threshold = 29 * GIB / 100 * 15;
        let text = notice_text(threshold - 1, threshold, rearm_bytes(29 * GIB, threshold));
        assert!(text.contains("磁碟剩 4.3 GiB") && text.contains("門檻 4.4 GiB"), "{text}");
        assert!(text.contains("回到 5.8 GiB"), "{text}");
        assert!(!text.contains('/') && !text.contains('\n'), "{text}");
        assert_eq!(gib_floor(40 * GIB - 1), "39.9");
        assert_eq!(gib_ceil(40 * GIB), "40.0");
        assert_eq!(gib_ceil(40 * GIB + 1), "40.1");
    }

    // The real measurement, end to end: a threshold no disk can meet makes
    // the first reading of this machine's own filesystem a low one.
    #[tokio::test]
    async fn the_real_measurement_reaches_the_notice() {
        let dir = tempfile::tempdir().unwrap();
        let out = sent();
        let never_enough = DiskWatchSpec { warn_free_gib: Some(1 << 30) };
        let task = tokio::spawn(run(dir.path().to_path_buf(), never_enough, poster(&out)));
        for _ in 0..500 {
            if !out.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        let got = out.lock().unwrap().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("低於警告門檻 1073741824.0 GiB"), "{}", got[0]);
        assert!(state_path(dir.path()).exists());
    }

    fn production(src: &str) -> String {
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        body.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n")
    }

    // i — wired in: startup runs the watch with the configured section and
    // sends through the main agent's topic; the watch measures the real disk.
    #[test]
    fn startup_runs_the_watch_with_its_setting_and_posts_to_the_main_topic() {
        let main = production(include_str!("../main.rs"));
        let poster_type = ["disk_watch::", "Poster"].concat();
        let spawn = ["tokio::spawn(kage::cron::disk_watch::", "run("].concat();
        let from = main.find(&poster_type).expect("nothing builds the watch's poster");
        let to = main.find(&spawn).expect("nothing spawns the free-space watch");
        assert!(from < to);
        let send = [".post_notice_delivered(&agent, &text)", ".await"].concat();
        assert!(main[from..to].contains(&send), "the notice must go to the main agent's topic through the send that reports whether Telegram took it");
        let agent = ["let agent = main_agent", "_name.clone();"].concat();
        let named = main[..from].rfind(&agent).expect("no agent name before the poster");
        assert!(from - named < 120, "the topic is the main agent's, taken from configuration");
        let call = main[to..].lines().next().unwrap();
        let setting = ["cfg.", "disk_watch"].concat();
        assert!(call.contains(&setting), "the watch must be given the configured section: {call}");
        assert!(call.contains("data_dir"), "{call}");
    }

    #[test]
    fn the_watch_measures_the_real_disk_and_runs_the_loop() {
        let code = production(include_str!("disk_watch.rs"));
        let at = code.find("pub async fn run(").expect("run");
        let body = &code[at..];
        let measure = ["disk_cleanup::", "free_space(&dir)"].concat();
        assert!(body.contains(&measure), "{body}");
        let looped = ["run_with(data_dir, spec, ", "probe, post).await"].concat();
        assert!(body.contains(&looped), "{body}");
        let module = production(include_str!("mod.rs"));
        assert!(module.contains(&["pub mod disk", "_watch;"].concat()));
    }
}
