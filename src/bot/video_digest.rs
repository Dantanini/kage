//! Make a downloaded video readable for an agent: one line of facts, contact
//! sheets of evenly sampled frames, and the soundtrack for transcription.
//!
//! A video is untrusted input. kage checks the container itself and names it
//! to the tools, which only ever get a path kage saved, are started without a
//! shell and without stdin, may read local files only, run single-threaded at
//! low priority and are killed at a deadline. Whatever goes wrong, the agent
//! still has the original file and a line saying frames could not be taken.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use crate::config::schema::VideoSpec;

/// Frames on one contact sheet (four across, two down).
const FRAMES_PER_SHEET: u32 = 8;
const SHEET_COLUMNS: u32 = 4;
/// Width of one frame on a sheet, in pixels.
const FRAME_WIDTH: u32 = 480;
/// Most frames a configuration may ask for.
const MAX_FRAMES: u32 = 64;
/// Longest stretch of a video scanned for frames, in seconds.
const SCAN_LIMIT_SECS: f64 = 1800.0;
/// Most of a video's saved lines that are read back, in bytes.
const NOTE_LIMIT_BYTES: u64 = 64 * 1024;

/// Extensions listed and prepared as videos. `.ts` and `.mts` are left out:
/// both are TypeScript sources at least as often.
pub const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "3gp", "3g2", "webm", "mkv", "avi", "mpg", "mpeg", "wmv", "flv", "ogv", "m2ts",
];

/// How long each tool may run.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Reading the video's facts.
    pub probe: Duration,
    /// Taking frames, and separately taking the soundtrack.
    pub work: Duration,
    /// One turn's time for all of its videos: once this much has passed, the
    /// videos not yet started are handed over as they are.
    pub turn: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            probe: Duration::from_secs(10),
            work: Duration::from_secs(60),
            turn: Duration::from_secs(240),
        }
    }
}

/// The programs used on a video, found on `PATH`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tools {
    /// Takes frames and the soundtrack.
    pub ffmpeg: PathBuf,
    /// Reads length, size and streams.
    pub ffprobe: PathBuf,
    /// Lowers the tools' priority when present.
    pub nice: Option<PathBuf>,
}

impl Tools {
    /// The tools on this process's `PATH`; `None` when either is missing.
    pub fn detect() -> Option<Self> {
        Self::detect_in(std::env::var_os("PATH").as_deref())
    }

    /// The tools in the given `PATH` value.
    pub fn detect_in(path: Option<&OsStr>) -> Option<Self> {
        let find = |name: &str| {
            std::env::split_paths(path?).map(|dir| dir.join(name)).find(|p| p.is_file())
        };
        Some(Self { ffmpeg: find("ffmpeg")?, ffprobe: find("ffprobe")?, nice: find("nice") })
    }
}

/// What a video is, as read from the file.
#[derive(Debug, Clone, PartialEq)]
pub struct Facts {
    /// Length in seconds; `0.0` when the file does not say.
    pub duration_secs: f64,
    /// Picture width in pixels.
    pub width: u32,
    /// Picture height in pixels.
    pub height: u32,
    /// Whether it has a soundtrack.
    pub has_audio: bool,
}

/// Which frames are taken and how they are laid out.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Frames taken in total.
    pub frames: u32,
    /// Seconds between two frames.
    pub interval_secs: f64,
    /// Contact sheets written.
    pub sheets: u32,
    /// Frames across one sheet.
    pub columns: u32,
    /// Frames down one sheet.
    pub rows: u32,
    /// Seconds of the video that are scanned.
    pub scan_secs: f64,
}

/// What was made from one video.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Digest {
    /// One line for the agent: the facts and what the sheets show, or why
    /// there are none.
    pub note: String,
    /// Contact sheets, in order.
    pub sheets: Vec<PathBuf>,
    /// The soundtrack as 16 kHz mono WAV, when the video has one.
    pub soundtrack: Option<PathBuf>,
    /// The video has a soundtrack that was wanted and could not be taken.
    pub sound_lost: bool,
}

/// Whether a downloaded file is treated as a video, by its extension.
pub fn is_video_path(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    VIDEO_EXTENSIONS.contains(&ext.as_str())
}

/// Where the lines about a video are kept: beside it. They reach the agent
/// with the list of its files and never become part of what the sender
/// wrote, so nothing said in a video can decide where a message is routed.
pub fn note_path(video: &Path) -> PathBuf {
    video.with_file_name(format!("{}-digest.txt", stem(video)))
}

/// Keep `lines` about `video` beside it.
pub fn save_notes(video: &Path, lines: &[String]) -> std::io::Result<()> {
    std::fs::write(note_path(video), lines.join("\n"))
}

/// The lines kept about `video`; `None` for anything that is not a video or
/// was not prepared.
pub fn saved_notes(video: &Path) -> Option<String> {
    use std::io::Read;
    if !is_video_path(video) {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(note_path(video)).ok()?.take(NOTE_LIMIT_BYTES).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// The line for a video that was not prepared because the turn's time for
/// videos ([`Limits::turn`]) was already used by the ones before it.
pub fn out_of_time_note(video: &Path) -> String {
    let name = video.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!("[影片 {name}：這一輪處理影片的時間已經用完，沒有抽畫面；原檔在附件路徑。]")
}

/// The container of a file, from its first bytes, as the demuxer name the
/// tools are told to use. Anything else is not opened at all: left to guess,
/// the tools would also accept playlist and script formats that can name
/// other files on this machine.
pub fn container(header: &[u8]) -> Option<&'static str> {
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        return Some("mov");
    }
    if header.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("matroska");
    }
    if header.len() >= 12 && header.starts_with(b"RIFF") && &header[8..12] == b"AVI " {
        return Some("avi");
    }
    None
}

/// Arguments for reading a video's facts as JSON.
pub fn probe_args(video: &Path, format: &str) -> Vec<OsString> {
    let mut args = strs(&[
        "-v", "error", "-protocol_whitelist", "file", "-f", format,
        "-show_entries", "format=duration:stream=codec_type,width,height,duration", "-of", "json", "-i",
    ]);
    args.push(video.into());
    args
}

/// Read [`Facts`] from the JSON written for [`probe_args`]. `None` when there
/// is no picture stream.
pub fn parse_facts(json: &[u8]) -> Option<Facts> {
    let value: serde_json::Value = serde_json::from_slice(json).ok()?;
    let streams = value.get("streams")?.as_array()?;
    let kind = |s: &serde_json::Value, want: &str| s.get("codec_type").and_then(|k| k.as_str()) == Some(want);
    let picture = streams.iter().find(|s| kind(s, "video"))?;
    let side = |key: &str| picture.get(key).and_then(|v| v.as_u64()).and_then(|v| u32::try_from(v).ok());
    let secs = |v: Option<&serde_json::Value>| {
        v.and_then(|d| d.as_str()).and_then(|d| d.parse::<f64>().ok()).filter(|d| d.is_finite() && *d > 0.0)
    };
    // The picture's own length when the file states it: frames end there,
    // even when the sound runs on.
    let duration_secs = secs(picture.get("duration"))
        .or_else(|| secs(value.get("format").and_then(|f| f.get("duration"))))
        .unwrap_or(0.0);
    Some(Facts {
        duration_secs,
        width: side("width")?,
        height: side("height")?,
        has_audio: streams.iter().any(|s| kind(s, "audio")),
    })
}

/// Spread at most `max_frames` frames evenly over the video, never closer
/// than a second apart, eight to a sheet.
pub fn plan(duration_secs: f64, max_frames: u32) -> Plan {
    let scan_secs = duration_secs.clamp(1.0, SCAN_LIMIT_SECS);
    let frames = (scan_secs.floor() as u32).clamp(1, max_frames.clamp(1, MAX_FRAMES));
    let (columns, rows) = if frames <= SHEET_COLUMNS {
        (frames, 1)
    } else {
        (SHEET_COLUMNS, FRAMES_PER_SHEET / SHEET_COLUMNS)
    };
    Plan {
        frames,
        interval_secs: scan_secs / f64::from(frames),
        sheets: frames.div_ceil(FRAMES_PER_SHEET),
        columns,
        rows,
        scan_secs,
    }
}

/// How many frames the run for [`sheet_args`] sampled, from its stdout.
pub fn sampled_frames(stdout: &[u8]) -> u32 {
    String::from_utf8_lossy(stdout).lines().filter(|line| line.starts_with("frame:")).count() as u32
}

/// Where in the video the sampled frames start, in seconds, from the same
/// stdout: the time printed with the first frame. Zero for most files; later
/// when the picture starts after the sound does. Zero when no time was printed.
pub fn first_frame_secs(stdout: &[u8]) -> f64 {
    String::from_utf8_lossy(stdout)
        .lines()
        .find(|line| line.starts_with("frame:"))
        .and_then(|line| line.split("pts_time:").nth(1))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|time| time.parse::<f64>().ok())
        .filter(|time| time.is_finite() && *time > 0.0)
        .unwrap_or(0.0)
}

/// Arguments for writing the contact sheets `<stem>-sheet-1.jpg`, `-2.jpg`, …
/// next to the video.
pub fn sheet_args(video: &Path, format: &str, plan: &Plan) -> Vec<OsString> {
    let mut args = input_args(video, format, plan.scan_secs);
    args.extend(strs(&["-an", "-sn", "-dn", "-vf"]));
    // A lone frame is the first one: sampling a clip shorter than a second
    // by rate would round it away. Every sampled frame is announced on
    // stdout as a `frame:` line, which is how kage knows how many there are.
    let sampling = if plan.frames == 1 { String::new() } else { format!("fps=1/{:.3},", plan.interval_secs) };
    args.push(
        format!(
            "{sampling}metadata=mode=add:key=sampled:value=1,metadata=mode=print:file=-,scale={FRAME_WIDTH}:-2,tile={}x{}",
            plan.columns, plan.rows
        )
        .into(),
    );
    args.extend(strs(&["-frames:v", &plan.sheets.to_string(), "-q:v", "4", "-threads", "1", "-y"]));
    args.push(sheet_pattern(video).into());
    args
}

/// Arguments for writing the first `cap_secs` of the soundtrack as 16 kHz
/// mono WAV to `out`.
pub fn soundtrack_args(video: &Path, format: &str, cap_secs: f64, out: &Path) -> Vec<OsString> {
    let mut args = input_args(video, format, cap_secs);
    args.extend(strs(&[
        "-vn", "-sn", "-dn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", "-threads", "1", "-y",
    ]));
    args.push(out.into());
    args
}

/// The options every run starts with: no stdin, quiet, local files only, one
/// thread, the container kage identified, a bound on how much is read.
fn input_args(video: &Path, format: &str, read_secs: f64) -> Vec<OsString> {
    let mut args = strs(&[
        "-nostdin", "-hide_banner", "-loglevel", "error", "-protocol_whitelist", "file",
        "-threads", "1", "-f", format, "-t", &format!("{read_secs:.3}"), "-i",
    ]);
    args.push(video.into());
    args
}

fn strs(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

fn stem(video: &Path) -> String {
    video.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "video".into())
}

fn sheet_pattern(video: &Path) -> PathBuf {
    video.with_file_name(format!("{}-sheet-%d.jpg", stem(video)))
}

fn sheet_path(video: &Path, number: u32) -> PathBuf {
    video.with_file_name(format!("{}-sheet-{number}.jpg", stem(video)))
}

/// Where [`digest`] writes the soundtrack of `video`. The file is for the
/// transcriber only; the caller removes it afterwards.
pub(crate) fn soundtrack_path(video: &Path) -> PathBuf {
    video.with_file_name(format!("{}-sound.wav", stem(video)))
}

/// Take frames and the soundtrack from `video`, a file kage downloaded.
/// Never fails: when nothing could be made, the note says why.
pub async fn digest(video: &Path, spec: &VideoSpec, tools: Option<&Tools>, limits: Limits) -> Digest {
    let name = video.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let without = |why: &str| Digest {
        note: format!("[影片 {name}：{why}，沒有抽畫面；原檔在附件路徑。]"),
        ..Digest::default()
    };
    let Some(tools) = tools else {
        return without("這台主機沒有安裝 ffmpeg");
    };
    let Some(format) = read_header(video).as_deref().and_then(container) else {
        return without("不是可處理的影片格式");
    };
    let facts = match run(tools, &tools.ffprobe, &probe_args(video, format), limits.probe).await {
        Ok(json) => parse_facts(&json),
        Err(why) => return without(&format!("讀取影片資訊{why}")),
    };
    let Some(facts) = facts else {
        return without("檔案裡沒有畫面");
    };
    let about = describe(&facts, video);
    let plan = plan(facts.duration_secs, spec.frames);
    // The frames that were really sampled, where in the video they start, and
    // the sheets they fill: a picture that ends before the file says leaves
    // the rest empty, and one that starts after the sound does starts late.
    let (taken, starts_at, sheets): (u32, f64, Vec<PathBuf>) =
        match run(tools, &tools.ffmpeg, &sheet_args(video, format, &plan), limits.work).await {
            Ok(stdout) => {
                let taken = sampled_frames(&stdout).min(plan.frames);
                let filled = taken.div_ceil(FRAMES_PER_SHEET);
                let sheets = (1..=filled).map(|n| sheet_path(video, n)).filter(|p| p.is_file()).collect();
                (taken, first_frame_secs(&stdout), sheets)
            }
            Err(why) => {
                tracing::warn!(target: "kage::bot::video", %why, "taking frames failed");
                (0, 0.0, Vec::new())
            }
        };
    let mut sound_lost = false;
    let soundtrack = if facts.has_audio && spec.transcript_minutes > 0 {
        let out = soundtrack_path(video);
        let cap = f64::from(spec.transcript_minutes) * 60.0;
        let taken = run(tools, &tools.ffmpeg, &soundtrack_args(video, format, cap, &out), limits.work).await;
        if let Err(why) = &taken {
            tracing::warn!(target: "kage::bot::video", %why, "taking the soundtrack failed");
        }
        let sound = taken.is_ok().then_some(out).filter(|out| out.is_file());
        sound_lost = sound.is_none();
        sound
    } else {
        None
    };
    // Only what was sampled is described.
    let shown = taken.min(sheets.len() as u32 * FRAMES_PER_SHEET);
    let note = if shown == 0 {
        format!("[影片 {name}：{about}。抽畫面沒有成功；原檔在附件路徑。]")
    } else {
        format!(
            "[影片 {name}：{about}。附 {} 張拼圖共 {shown} 格，約每 {} 秒取一格，由左到右、由上到下依時間排列（{}）{}；這是取樣畫面，不是完整影片。]",
            sheets.len(),
            seconds(plan.interval_secs),
            frame_times(&plan, shown, starts_at),
            if shown < plan.frames { "；畫面比檔案標示的長度短，後面沒有畫面可取" } else { "" },
        )
    };
    Digest { note, sheets, soundtrack, sound_lost }
}

fn read_header(video: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut header = Vec::with_capacity(16);
    std::fs::File::open(video).ok()?.take(16).read_to_end(&mut header).ok()?;
    Some(header)
}

/// `長度 0:42、1280×720、有聲音、12.3 MB`
fn describe(facts: &Facts, video: &Path) -> String {
    let size = std::fs::metadata(video).map(|m| m.len()).unwrap_or(0);
    format!(
        "長度 {}、{}×{}、{}、{:.1} MB",
        clock(facts.duration_secs),
        facts.width,
        facts.height,
        if facts.has_audio { "有聲音" } else { "沒有聲音" },
        size as f64 / (1024.0 * 1024.0),
    )
}

/// The time of each of the first `frames` frames, sheet by sheet:
/// `第 1 張 0:02 0:07 …；第 2 張 …`. Each frame is taken from the middle of
/// its stretch of the video, which is where the sampling filter picks it; a
/// lone frame is the first one. The stretches are counted from `starts_at`,
/// the time the sampling printed with its first frame.
fn frame_times(plan: &Plan, frames: u32, starts_at: f64) -> String {
    let frames = frames.min(plan.frames);
    let at = |n: u32| starts_at + if plan.frames == 1 { 0.0 } else { (f64::from(n) + 0.5) * plan.interval_secs };
    (0..frames.div_ceil(FRAMES_PER_SHEET))
        .map(|sheet| {
            let first = sheet * FRAMES_PER_SHEET;
            let last = (first + FRAMES_PER_SHEET).min(frames);
            let times: Vec<String> = (first..last).map(|n| clock(at(n))).collect();
            format!("第 {} 張 {}", sheet + 1, times.join(" "))
        })
        .collect::<Vec<_>>()
        .join("；")
}

fn clock(secs: f64) -> String {
    let secs = secs.max(0.0) as u64;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

fn seconds(secs: f64) -> String {
    if secs >= 10.0 { format!("{secs:.0}") } else { format!("{secs:.1}") }
}

/// Run one tool to completion or to its deadline. No shell, no stdin, killed
/// when the deadline passes. Returns what it wrote to stdout, or a short
/// reason in the note's language.
async fn run(tools: &Tools, program: &Path, args: &[OsString], limit: Duration) -> Result<Vec<u8>, String> {
    let mut command = match &tools.nice {
        Some(nice) => {
            let mut command = tokio::process::Command::new(nice);
            command.args(["-n", "19"]).arg(program);
            command
        }
        None => tokio::process::Command::new(program),
    };
    let child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("無法啟動（{}）", e.kind()))?;
    match tokio::time::timeout(limit, child.wait_with_output()).await {
        Err(_) => Err("逾時".to_string()),
        Ok(Err(e)) => Err(format!("失敗（{}）", e.kind())),
        Ok(Ok(output)) if output.status.success() => Ok(output.stdout),
        Ok(Ok(_)) => Err("失敗".to_string()),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const MP4_HEADER: &[u8] = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00";

    fn spec(frames: u32, transcript_minutes: u32) -> VideoSpec {
        VideoSpec { digest: true, frames, transcript_minutes }
    }

    /// A stand-in for the two tools: one script that answers as `ffprobe`
    /// when asked for JSON, and otherwise writes whatever output file it is
    /// given, recording each call's arguments in `calls.log`.
    pub(crate) fn stand_in_tools(dir: &Path, probe_json: &str, behaviour: &str) -> Tools {
        let script = dir.join("tool.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\n{behaviour}\nfor last; do :; done\ncase \"$*\" in\n  *show_entries*) printf '%s' '{probe_json}' ;;\n  *sheet-%d.jpg) out=\"$last\"; i=0; while [ $i -lt 16 ]; do echo \"frame:$i pts:$i pts_time:$i\"; i=$((i+1)); done; printf x > \"$(printf '%s' \"$out\" | sed 's/%d/1/')\"; printf x > \"$(printf '%s' \"$out\" | sed 's/%d/2/')\" ;;\n  *) printf x > \"$last\" ;;\nesac\n",
            log = dir.join("calls.log").display(),
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Tools { ffmpeg: script.clone(), ffprobe: script, nice: None }
    }

    pub(crate) fn sample_video(dir: &Path) -> PathBuf {
        let video = dir.join("file_7.mp4");
        std::fs::write(&video, MP4_HEADER).unwrap();
        video
    }

    pub(crate) const PROBE: &str = r#"{"streams":[{"codec_type":"video","width":1280,"height":720},{"codec_type":"audio"}],"format":{"duration":"42.500000"}}"#;

    fn text(args: &[OsString]) -> Vec<String> {
        args.iter().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn only_known_containers_are_opened() {
        assert_eq!(container(MP4_HEADER), Some("mov"));
        assert_eq!(container(b"\x1A\x45\xDF\xA3\x9F\x42\x86\x81\x01\x42\xF7\x81"), Some("matroska"));
        assert_eq!(container(b"RIFF\x24\x00\x00\x00AVI LIST"), Some("avi"));
        assert_eq!(container(b"#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:0\n"), None, "a playlist is not a video");
        assert_eq!(container(b"ffconcat version 1.0\nfile /etc/hostname\n"), None);
        assert_eq!(container(b""), None);
        assert!(is_video_path(Path::new("/a/file_1.MP4")) && is_video_path(Path::new("x.webm")));
        assert!(is_video_path(Path::new("clip.3gp")) && is_video_path(Path::new("clip.3G2")));
        assert!(is_video_path(Path::new("clip.wmv")), "listed, though its container is not opened");
        assert!(!is_video_path(Path::new("app.ts")) && !is_video_path(Path::new("vite.config.mts")));
        assert!(!is_video_path(Path::new("/a/file_1.pdf")) && !is_video_path(Path::new("mp4")));
    }

    #[test]
    fn facts_are_read_from_the_probe_output() {
        let facts = parse_facts(PROBE.as_bytes()).unwrap();
        assert_eq!(facts, Facts { duration_secs: 42.5, width: 1280, height: 720, has_audio: true });
        let silent = br#"{"streams":[{"codec_type":"video","width":320,"height":240}],"format":{}}"#;
        assert_eq!(
            parse_facts(silent),
            Some(Facts { duration_secs: 0.0, width: 320, height: 240, has_audio: false })
        );
        assert_eq!(parse_facts(br#"{"streams":[{"codec_type":"audio"}],"format":{"duration":"3"}}"#), None);
        assert_eq!(parse_facts(b"not json"), None);
    }

    #[test]
    fn frames_are_spread_evenly_and_capped() {
        let long = plan(42.5, 16);
        assert_eq!((long.frames, long.sheets, long.columns, long.rows), (16, 2, 4, 2));
        assert!((long.interval_secs - 42.5 / 16.0).abs() < 1e-9);
        let short = plan(3.2, 16);
        assert_eq!((short.frames, short.sheets, short.columns, short.rows), (3, 1, 3, 1));
        let unknown = plan(0.0, 16);
        assert_eq!((unknown.frames, unknown.sheets), (1, 1));
        let nine = plan(60.0, 9);
        assert_eq!((nine.frames, nine.sheets), (9, 2));
        assert_eq!(plan(60.0, 0).frames, 1, "a setting of zero still takes one frame");
        assert_eq!(plan(600.0, 1000).frames, MAX_FRAMES);
        assert_eq!(plan(7200.0, 16).scan_secs, SCAN_LIMIT_SECS);
    }

    #[test]
    fn the_tools_are_confined_by_their_arguments() {
        let video = Path::new("/data/attachments/7/file_7.mp4");
        let plan = plan(42.5, 16);
        let out = Path::new("/data/attachments/7/file_7-sound.wav");
        for args in [
            text(&sheet_args(video, "mov", &plan)),
            text(&soundtrack_args(video, "mov", 600.0, out)),
        ] {
            assert_eq!(&args[..4], ["-nostdin", "-hide_banner", "-loglevel", "error"], "{args:?}");
            let at = |flag: &str| args.iter().position(|a| a == flag).unwrap_or_else(|| panic!("{flag} in {args:?}"));
            let input = at("-i");
            assert_eq!(args[input + 1], "/data/attachments/7/file_7.mp4");
            assert_eq!(args[at("-protocol_whitelist") + 1], "file");
            assert_eq!(args[at("-f") + 1], "mov");
            assert_eq!(args[at("-threads") + 1], "1");
            for confined in ["-protocol_whitelist", "-f", "-t", "-threads"] {
                assert!(at(confined) < input, "{confined} must apply to the input: {args:?}");
            }
        }
        let sheets = text(&sheet_args(video, "mov", &plan));
        assert!(
            sheets.contains(
                &"fps=1/2.656,metadata=mode=add:key=sampled:value=1,metadata=mode=print:file=-,scale=480:-2,tile=4x2"
                    .to_string()
            ),
            "{sheets:?}"
        );
        // A lone frame is the first one, not one picked by rate.
        let lone = text(&sheet_args(Path::new("/a/v.mp4"), "mov", &super::plan(0.4, 16)));
        assert!(
            lone.contains(
                &"metadata=mode=add:key=sampled:value=1,metadata=mode=print:file=-,scale=480:-2,tile=1x1".to_string()
            ),
            "{lone:?}"
        );
        assert_eq!(sampled_frames(b"frame:0    pts:0       pts_time:0\nsampled=1\nframe:1    pts:1  pts_time:10\nsampled=1\n"), 2);
        assert_eq!(sampled_frames(b""), 0);
        // The time printed with the first frame is where the frames start.
        assert_eq!(first_frame_secs(b"frame:0    pts:5       pts_time:1.875\nsampled=1\nframe:1    pts:6  pts_time:2.25\n"), 1.875);
        assert_eq!(first_frame_secs(b"sampled=1\nframe:0    pts:2       pts_time:2\n"), 2.0);
        let from_the_start: [&[u8]; 5] = [
            b"frame:0    pts:0       pts_time:0\nsampled=1\nframe:1    pts:1  pts_time:10\n",
            b"frame:0    pts:NOPTS   pts_time:NOPTS\n",
            b"frame:0    pts:-3      pts_time:-0.1\n",
            b"frame:0\n",
            b"",
        ];
        for printed in from_the_start {
            assert_eq!(first_frame_secs(printed), 0.0, "{}", String::from_utf8_lossy(printed));
        }
        assert_eq!(sheets[sheets.iter().position(|a| a == "-frames:v").unwrap() + 1], "2");
        assert_eq!(sheets.last().unwrap(), "/data/attachments/7/file_7-sheet-%d.jpg");
        let sound = text(&soundtrack_args(video, "mov", 600.0, out));
        assert_eq!(sound[sound.iter().position(|a| a == "-t").unwrap() + 1], "600.000");
        assert!(sound.contains(&"-vn".to_string()));
        let probe = text(&probe_args(video, "mov"));
        assert_eq!(probe[probe.iter().position(|a| a == "-protocol_whitelist").unwrap() + 1], "file");
        assert_eq!(probe[probe.iter().position(|a| a == "-f").unwrap() + 1], "mov");
    }

    #[tokio::test]
    async fn a_video_becomes_sheets_a_soundtrack_and_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, "");
        let video = sample_video(dir.path());
        let digest = digest(&video, &spec(16, 10), Some(&tools), Limits::default()).await;
        assert_eq!(
            digest.sheets,
            vec![dir.path().join("file_7-sheet-1.jpg"), dir.path().join("file_7-sheet-2.jpg")]
        );
        assert_eq!(digest.soundtrack, Some(dir.path().join("file_7-sound.wav")));
        let note = &digest.note;
        assert!(note.starts_with("[影片 file_7.mp4：長度 0:42、1280×720、有聲音、"), "{note}");
        assert!(note.contains("附 2 張拼圖共 16 格，約每 2.7 秒取一格"), "{note}");
        assert!(note.contains("第 1 張 0:01 0:03 0:06"), "frames come from the middle of each stretch: {note}");
        assert!(!digest.sound_lost);
        assert!(note.contains("不是完整影片"), "{note}");
        let calls = std::fs::read_to_string(dir.path().join("calls.log")).unwrap();
        assert_eq!(calls.lines().count(), 3, "facts, frames, soundtrack: {calls}");
    }

    #[tokio::test]
    async fn no_soundtrack_is_taken_when_there_is_none_or_it_is_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let silent = r#"{"streams":[{"codec_type":"video","width":320,"height":240}],"format":{"duration":"5"}}"#;
        let tools = stand_in_tools(dir.path(), silent, "");
        let video = sample_video(dir.path());
        let digest_silent = digest(&video, &spec(16, 10), Some(&tools), Limits::default()).await;
        assert_eq!(digest_silent.soundtrack, None);
        assert!(digest_silent.note.contains("沒有聲音"), "{}", digest_silent.note);

        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, "");
        let video = sample_video(dir.path());
        let off = digest(&video, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert_eq!(off.soundtrack, None);
        assert_eq!(off.sheets.len(), 2);
    }

    #[tokio::test]
    async fn without_the_tools_the_note_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let video = sample_video(dir.path());
        let digest = digest(&video, &spec(16, 10), None, Limits::default()).await;
        assert_eq!(
            digest,
            Digest {
                note: "[影片 file_7.mp4：這台主機沒有安裝 ffmpeg，沒有抽畫面；原檔在附件路徑。]".into(),
                sheets: vec![],
                soundtrack: None,
                sound_lost: false,
            }
        );
        assert_eq!(Tools::detect_in(Some(OsStr::new("/nonexistent-dir"))), None);
        assert_eq!(Tools::detect_in(None), None);
        let found = Tools::detect_in(Some(dir.path().as_os_str()));
        assert_eq!(found, None, "both tools must be present");
        for name in ["ffmpeg", "ffprobe"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let found = Tools::detect_in(Some(dir.path().as_os_str())).unwrap();
        assert_eq!(found.ffmpeg, dir.path().join("ffmpeg"));
        assert_eq!(found.nice, None);
    }

    #[tokio::test]
    async fn a_file_that_is_not_a_video_container_is_never_given_to_the_tools() {
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, "");
        let playlist = dir.path().join("file_9.mp4");
        std::fs::write(&playlist, "#EXTM3U\n#EXTINF:1,\n/etc/hostname\n").unwrap();
        let digest = digest(&playlist, &spec(16, 10), Some(&tools), Limits::default()).await;
        assert!(digest.note.contains("不是可處理的影片格式"), "{}", digest.note);
        assert!(digest.sheets.is_empty() && digest.soundtrack.is_none());
        assert!(!dir.path().join("calls.log").exists(), "no tool was started");
    }

    #[tokio::test]
    async fn a_tool_that_overruns_is_stopped_and_the_note_says_frames_failed() {
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, "case \"$*\" in *show_entries*) ;; *) exec sleep 30 ;; esac");
        let video = sample_video(dir.path());
        let limits = Limits { work: Duration::from_millis(300), ..Limits::default() };
        let started = std::time::Instant::now();
        let digest = digest(&video, &spec(16, 10), Some(&tools), limits).await;
        assert!(started.elapsed() < Duration::from_secs(10), "stopped at the deadline");
        assert!(digest.sheets.is_empty() && digest.soundtrack.is_none());
        assert!(digest.note.contains("長度 0:42") && digest.note.contains("抽畫面沒有成功"), "{}", digest.note);

        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, "exit 3");
        let video = sample_video(dir.path());
        let digest = super::digest(&video, &spec(16, 10), Some(&tools), Limits::default()).await;
        assert!(digest.note.contains("讀取影片資訊失敗"), "{}", digest.note);
    }

    /// A picture that ends before the file says leaves frames out: the note
    /// describes only what was sampled, also when the last sheet is part empty.
    #[tokio::test]
    async fn only_the_frames_that_were_sampled_are_described() {
        let sampled = |frames: u32, sheets: &str| {
            format!(
                "case \"$*\" in *sheet-%d.jpg) for last; do :; done; i=0; while [ $i -lt {frames} ]; do echo \"frame:$i\"; i=$((i+1)); done; for n in {sheets}; do printf x > \"$(printf '%s' \"$last\" | sed \"s/%d/$n/\")\"; done; exit 0 ;; esac"
            )
        };
        // Ten of sixteen frames: two sheets, the second part empty.
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, &sampled(10, "1 2"));
        let video = sample_video(dir.path());
        let digest = digest(&video, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets.len(), 2);
        assert!(digest.note.contains("附 2 張拼圖共 10 格"), "{}", digest.note);
        assert!(digest.note.contains("第 2 張 0:22 0:25）"), "only the two frames on the second sheet: {}", digest.note);
        assert!(digest.note.contains("畫面比檔案標示的長度短"), "{}", digest.note);
        // Five frames: one sheet, and a second file left on disk is not claimed.
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, &sampled(5, "1 2"));
        let video = sample_video(dir.path());
        let digest = super::digest(&video, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets, vec![dir.path().join("file_7-sheet-1.jpg")]);
        assert!(digest.note.contains("附 1 張拼圖共 5 格") && !digest.note.contains("第 2 張"), "{}", digest.note);
        // Nothing sampled: no frames, whatever files exist.
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, &sampled(0, "1"));
        let video = sample_video(dir.path());
        let digest = super::digest(&video, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert!(digest.sheets.is_empty() && digest.note.contains("抽畫面沒有成功"), "{}", digest.note);
    }

    /// A picture that starts after the sound does: the frames are timed from
    /// where the sampling says the first one is, not from zero.
    #[tokio::test]
    async fn frames_are_timed_from_where_the_picture_starts() {
        let late = "case \"$*\" in *sheet-%d.jpg) for last; do :; done; i=0; while [ $i -lt 16 ]; do echo \"frame:$i pts:$((i+2)) pts_time:$((i*3+5))\"; i=$((i+1)); done; for n in 1 2; do printf x > \"$(printf '%s' \"$last\" | sed \"s/%d/$n/\")\"; done; exit 0 ;; esac";
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, late);
        let video = sample_video(dir.path());
        let digest = digest(&video, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert!(digest.note.contains("附 2 張拼圖共 16 格"), "{}", digest.note);
        // Five seconds later than `a_video_becomes_sheets_a_soundtrack_and_a_note`.
        assert!(digest.note.contains("第 1 張 0:06 0:08 0:11"), "{}", digest.note);
    }

    /// A picture that starts later than it is long: still timed from where it
    /// starts. Both lengths the plan can take are covered, several frames and
    /// a lone one.
    #[tokio::test]
    async fn a_picture_that_starts_later_than_it_is_long_keeps_its_times() {
        let probe = |secs: &str| {
            format!(
                r#"{{"streams":[{{"codec_type":"video","width":320,"height":240,"duration":"{secs}"}},{{"codec_type":"audio","duration":"16.0"}}],"format":{{"duration":"16.0"}}}}"#
            )
        };
        let from_ten = |frames: u32| {
            format!(
                "case \"$*\" in *sheet-%d.jpg) for last; do :; done; i=0; while [ $i -lt {frames} ]; do echo \"frame:$i pts:$((i+10)) pts_time:$((i+10))\"; i=$((i+1)); done; printf x > \"$(printf '%s' \"$last\" | sed 's/%d/1/')\"; exit 0 ;; esac"
            )
        };
        for (secs, frames, times) in [
            ("6.0", 6, "（第 1 張 0:10 0:11 0:12 0:13 0:14 0:15）；這是"),
            ("0.5", 1, "（第 1 張 0:10）；這是"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let tools = stand_in_tools(dir.path(), &probe(secs), &from_ten(frames));
            let video = sample_video(dir.path());
            let digest = digest(&video, &spec(16, 0), Some(&tools), Limits::default()).await;
            assert_eq!(digest.sheets.len(), 1, "{secs}: {}", digest.note);
            assert!(digest.note.contains(&format!("共 {frames} 格")), "{secs}: {}", digest.note);
            assert!(digest.note.contains(times), "{secs}: {}", digest.note);
        }
    }

    /// The picture's own length is used when the file states it.
    #[test]
    fn the_length_of_the_picture_outranks_the_length_of_the_file() {
        let longer_sound = br#"{"streams":[{"codec_type":"video","width":320,"height":240,"duration":"20.0"},{"codec_type":"audio","duration":"60.0"}],"format":{"duration":"60.0"}}"#;
        assert_eq!(parse_facts(longer_sound).unwrap().duration_secs, 20.0);
        let unstated = br#"{"streams":[{"codec_type":"video","width":320,"height":240,"duration":"N/A"}],"format":{"duration":"60.0"}}"#;
        assert_eq!(parse_facts(unstated).unwrap().duration_secs, 60.0);
        let args = text(&probe_args(Path::new("/a/v.mp4"), "mov"));
        assert!(args.contains(&"format=duration:stream=codec_type,width,height,duration".to_string()), "{args:?}");
    }

    /// A soundtrack that was wanted and could not be taken is reported.
    #[tokio::test]
    async fn a_soundtrack_that_cannot_be_taken_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let tools = stand_in_tools(dir.path(), PROBE, "case \"$*\" in *sound.wav) exit 1 ;; esac");
        let video = sample_video(dir.path());
        let digest = digest(&video, &spec(16, 5), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets.len(), 2);
        assert!(digest.soundtrack.is_none() && digest.sound_lost);
        let unwanted = super::digest(&video, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert!(unwanted.soundtrack.is_none() && !unwanted.sound_lost);
    }

    /// The lines about a video are kept beside it and read back for videos only.
    #[test]
    fn the_lines_about_a_video_are_kept_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let video = sample_video(dir.path());
        assert_eq!(saved_notes(&video), None);
        save_notes(&video, &["[一]".to_string(), "[二]".to_string()]).unwrap();
        assert_eq!(note_path(&video), dir.path().join("file_7-digest.txt"));
        assert_eq!(saved_notes(&video).as_deref(), Some("[一]\n[二]"));
        let other = dir.path().join("file_7.pdf");
        assert_eq!(saved_notes(&other), None, "only a video has lines");
        std::fs::write(note_path(&video), vec![b'x'; 70 * 1024]).unwrap();
        assert_eq!(saved_notes(&video).unwrap().len(), 64 * 1024, "a bounded read");
    }

    /// The real tools, when this machine has them: a generated clip yields
    /// real sheets and a real soundtrack.
    #[tokio::test]
    async fn the_real_tools_digest_a_generated_clip() {
        let Some(tools) = Tools::detect() else {
            eprintln!("ffmpeg not installed; skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("clip.mp4");
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=6:size=320x240:rate=10"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6", "-shortest", "-pix_fmt", "yuv420p", "-y"])
            .arg(&video)
            .status()
            .unwrap();
        if !made.success() {
            eprintln!("this ffmpeg cannot generate the sample clip; skipped");
            return;
        }
        let digest = digest(&video, &spec(16, 1), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets, vec![dir.path().join("clip-sheet-1.jpg")], "{}", digest.note);
        assert!(std::fs::metadata(&digest.sheets[0]).unwrap().len() > 1000);
        let sound = digest.soundtrack.expect("the clip has a soundtrack");
        assert!(std::fs::metadata(&sound).unwrap().len() > 16000, "about six seconds of 16 kHz audio");
        assert!(digest.note.contains("320×240、有聲音"), "{}", digest.note);
        assert!(digest.note.contains("附 1 張拼圖共 6 格"), "{}", digest.note);
        assert!(digest.note.contains("第 1 張 0:00 0:01 0:02 0:03 0:04 0:05"), "{}", digest.note);

        // Shorter than a second: its first frame is taken.
        let blink = dir.path().join("blink.mp4");
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=0.4:size=160x120:rate=30"])
            .args(["-pix_fmt", "yuv420p", "-y"])
            .arg(&blink)
            .status()
            .unwrap();
        assert!(made.success());
        let digest = super::digest(&blink, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets, vec![dir.path().join("blink-sheet-1.jpg")], "{}", digest.note);
        assert!(digest.note.contains("附 1 張拼圖共 1 格") && digest.note.contains("第 1 張 0:00"), "{}", digest.note);

        // A picture of two seconds under six seconds of sound, in a container
        // that does not state the picture's length: two frames, and said so.
        let uneven = dir.path().join("uneven.mkv");
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=2:size=160x120:rate=10"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=6", "-pix_fmt", "yuv420p", "-y"])
            .arg(&uneven)
            .status()
            .unwrap();
        assert!(made.success());
        let digest = super::digest(&uneven, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets.len(), 1, "{}", digest.note);
        assert!(digest.note.contains("共 2 格"), "{}", digest.note);

        // A picture that starts two seconds after the sound does: its frames
        // are timed from there.
        let late = dir.path().join("late.mkv");
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=8"])
            .args(["-itsoffset", "2", "-f", "lavfi", "-i", "testsrc=duration=6:size=160x120:rate=10"])
            .args(["-map", "1:v", "-map", "0:a", "-pix_fmt", "yuv420p", "-y"])
            .arg(&late)
            .status()
            .unwrap();
        if !made.success() {
            eprintln!("this ffmpeg cannot generate the late-picture clip; skipped");
            return;
        }
        let digest = super::digest(&late, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets.len(), 1, "{}", digest.note);
        assert!(digest.note.contains("第 1 張 0:02 0:03 0:04 0:05 0:06 0:07"), "{}", digest.note);

        // The same with a picture that starts later than it is long, in a
        // container that states the picture's own length. `passthrough` keeps
        // the encoder from filling the ten seconds before it with frames.
        let later = dir.path().join("later.mp4");
        let made = std::process::Command::new(&tools.ffmpeg)
            .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=16"])
            .args(["-itsoffset", "10", "-f", "lavfi", "-i", "testsrc=duration=6:size=160x120:rate=10"])
            .args(["-map", "1:v", "-map", "0:a", "-pix_fmt", "yuv420p", "-fps_mode", "passthrough", "-y"])
            .arg(&later)
            .status()
            .unwrap();
        if !made.success() {
            eprintln!("this ffmpeg cannot generate the later-picture clip; skipped");
            return;
        }
        let digest = super::digest(&later, &spec(16, 0), Some(&tools), Limits::default()).await;
        assert_eq!(digest.sheets.len(), 1, "{}", digest.note);
        assert!(digest.note.contains("第 1 張 0:10 0:11 0:12 0:13 0:14 0:15）；這是"), "{}", digest.note);
    }
}
