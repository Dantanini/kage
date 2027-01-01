//! One bounded, lazy, process-local offline encoder for all repositories.
//! Operator-supplied executable and model paths never come from the working tree.
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

#[derive(serde::Serialize, Default)]
pub(super) struct Input<'a> {
    pub question: &'a str,
    pub dir: PathBuf,
    pub memory: HashMap<&'a str, Option<String>>,
    pub works: HashMap<&'a str, ()>,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(super) struct Scores {
    pub memory: Vec<(String, f32)>,
    pub works: Vec<(String, f32)>,
    pub scored: usize,
    pub paired: usize,
    pub partial: bool,
    pub(super) error: Option<String>,
}

type Outcome = Result<Scores, &'static str>;
struct Job(Vec<u8>, mpsc::Sender<Outcome>);
struct Worker {
    child: Arc<Mutex<Child>>,
    jobs: mpsc::Sender<Job>,
}

impl Worker {
    fn start(python: &Path, cache: &Path, script: &str) -> Result<Self, &'static str> {
        let mut command = Command::new(python);
        command
            .args(["-I", "-B", "-u", "-c", script])
            .arg(cache)
            .current_dir(cache)
            .env_clear()
            .env("HF_HUB_OFFLINE", "1")
            .env("HF_HUB_DISABLE_TELEMETRY", "1")
            .env("TOKENIZERS_PARALLELISM", "false")
            .env("OPENBLAS_NUM_THREADS", "1")
            .env("OMP_NUM_THREADS", "2")
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        if let Some(dir) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", dir);
        }
        let mut child = command.spawn().map_err(|_| "encoder_start")?;
        let mut writer = child.stdin.take().ok_or("encoder_pipe")?;
        let mut reader = BufReader::new(child.stdout.take().ok_or("encoder_pipe")?);
        let child = Arc::new(Mutex::new(child));
        let reap = child.clone();
        let (jobs, rx) = mpsc::channel::<Job>();
        // One reader owns the pipe. The caller can terminate a stuck worker
        // during either the write or the read. Release idle model memory.
        std::thread::spawn(move || {
            while let Ok(Job(bytes, reply)) = rx.recv_timeout(Duration::from_secs(180)) {
                let mut line = String::new();
                let answer = writer
                    .write_all(&bytes)
                    .and_then(|_| writer.flush())
                    .and_then(|_| Read::by_ref(&mut reader).take(32768).read_line(&mut line))
                    .map_err(|_| "encoder_io")
                    .and_then(|_| decode(&line));
                let failed = answer.is_err();
                if reply.send(answer).is_err() || failed {
                    break;
                }
            }
            stop(&reap);
        });
        Ok(Self { child, jobs })
    }
}
fn stop(child: &Mutex<Child>) {
    if let Ok(mut c) = child.lock() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn decode(line: &str) -> Outcome {
    let scores: Scores = serde_json::from_str(line).map_err(|_| "encoder_output")?;
    match scores.error.as_deref() {
        None => Ok(scores),
        Some("model_missing") => Err("model_missing"),
        Some("invalid_vectors") => Err("invalid_vectors"),
        Some("no_vectors") => Err("no_vectors"),
        _ => Err("encoder_failed"),
    }
}

fn exchange(
    slot: &Mutex<Option<Worker>>,
    mut bytes: Vec<u8>,
    timeout: Duration,
    start: impl FnOnce() -> Result<Worker, &'static str>,
) -> Outcome {
    // Other callers keep their lexical results instead of waiting behind
    // a cold start or loading a second model.
    let mut slot = slot.try_lock().map_err(|_| "encoder_busy")?;
    let (tx, rx) = mpsc::channel();
    bytes.push(b'\n');
    let mut job = Job(bytes, tx);
    if let Some(w) = slot.as_ref() {
        match w.jobs.send(job) {
            Ok(()) => return wait(&mut slot, rx, timeout),
            Err(e) => job = e.0, // idle expiry closed the pipe before this request
        }
    }
    let worker = start()?;
    worker.jobs.send(job).map_err(|_| "encoder_io")?;
    *slot = Some(worker);
    wait(&mut slot, rx, timeout)
}
fn wait(slot: &mut Option<Worker>, rx: mpsc::Receiver<Outcome>, timeout: Duration) -> Outcome {
    let result = rx.recv_timeout(timeout).unwrap_or(Err("timeout"));
    if result.is_err()
        && let Some(worker) = slot.take()
    {
        stop(&worker.child)
    }
    result
}

pub(super) fn score(input: &Input<'_>) -> Outcome {
    static WORKER: Mutex<Option<Worker>> = Mutex::new(None);
    let path = |key| std::env::var_os(key).map(PathBuf::from).filter(|p| p.is_absolute());
    let python = path("KAGE_SEARCH_PYTHON").ok_or("not_configured")?;
    let cache = path("KAGE_SEARCH_MODEL_CACHE")
        .filter(|p| p.is_dir())
        .ok_or("model_missing")?;
    let bytes = serde_json::to_vec(input).map_err(|_| "encoder_input")?;
    exchange(&WORKER, bytes, Duration::from_secs(10), || {
        Worker::start(&python, &cache, include_str!("encoder.py"))
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[test]
    fn hybrid_recall_timeout_reaps_the_worker_and_the_next_request_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let slot = Mutex::new(None);
        let run = |timeout, script| {
            exchange(&slot, b"{}".to_vec(), timeout, || {
                Worker::start(Path::new("/usr/bin/python3"), dir.path(), script)
            })
        };
        assert_eq!(
            run(Duration::from_millis(50), "import time; time.sleep(20)").err(),
            Some("timeout")
        );
        assert!(slot.lock().unwrap().is_none());
        let program = "import sys,json\nfor n,line in enumerate(sys.stdin): print(json.dumps(dict(scored=n+1)))";
        assert_eq!(run(Duration::from_secs(3), program).unwrap().scored, 1);
        assert_eq!(run(Duration::from_secs(3), program).unwrap().scored, 2);
        let guard = slot.lock().unwrap();
        assert_eq!(run(Duration::from_secs(1), program).err(), Some("encoder_busy"));
        drop(guard);
    }
}
