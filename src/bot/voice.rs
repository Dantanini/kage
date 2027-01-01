
mod pcm;

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::config::schema::{SttMode, TtsMode, VoiceSpec};

/// Prepended to every transcript. Vendor-neutral: it rides in the user text,
/// not in any one vendor's system prompt.
pub const SPOKEN_HINT: &str =
    "【語音訊息（kage 本機轉文字）｜使用者用語音、可能在開車：回答短、口語、不要表格清單】";

/// Appended when the spoken clip stops before the reply does.
pub const READ_THE_REST: &str = "完整內容請看文字。";

/// The model runner consumes mono f32le audio on stdin.
const STT_SCRIPT: &str = include_str!("voice_stt.py");

const STT_TIMEOUT: Duration = Duration::from_secs(180);
const TTS_TIMEOUT: Duration = Duration::from_secs(60);

/// The error when a recording was transcribed and nobody speaks in it.
pub const NOTHING_HEARD: &str = "沒有聽到內容";

/// The text a voice turn hands the pipeline.
pub fn wrap_transcript(transcript: &str, caption: &str) -> String {
    let mut out = format!("{SPOKEN_HINT}\n{}", transcript.trim());
    if !caption.trim().is_empty() {
        out.push_str("\n\n");
        out.push_str(caption.trim());
    }
    out
}

/// Does this (possibly merged) turn text contain a transcribed voice note?
/// Implicit debounce and `/multimsg` merge texts, so the hint survives them.
pub fn is_spoken_turn(text: &str) -> bool {
    text.contains(SPOKEN_HINT)
}

/// Where the voice venv lives.
pub fn venv_dir(spec: &VoiceSpec, data_dir: &Path) -> PathBuf {
    spec.venv
        .clone()
        .unwrap_or_else(|| data_dir.join("voice").join("venv"))
}

/// Should this turn's reply also be spoken?
pub fn wants_spoken_reply(spec: &VoiceSpec, came_in_as_voice: bool) -> bool {
    came_in_as_voice && spec.tts == TtsMode::Edge
}

/// Transcribe `audio` locally. `Err` carries a short reason fit for the
/// sender ("請改打字" is added by the caller).
pub async fn transcribe(
    spec: &VoiceSpec,
    data_dir: &Path,
    audio: &Path,
) -> Result<String, String> {
    let source = pcm::Input::File { path: audio, decoder: Path::new("ffmpeg") };
    transcribe_input(spec, data_dir, source).await
}

/// A call already contains 16 kHz mono PCM. Keep the decoder's handling
/// of malformed, half-sample tails on the file path.
pub(crate) async fn transcribe_pcm(
    spec: &VoiceSpec,
    data_dir: &Path,
    raw: &[u8],
) -> Result<String, String> {
    if !raw.len().is_multiple_of(2) {
        use std::io::Write;
        let mut file = tempfile::Builder::new().suffix(".s16le").tempfile()
            .map_err(|e| e.to_string())?;
        file.write_all(raw).map_err(|e| e.to_string())?;
        return transcribe(spec, data_dir, file.path()).await;
    }
    transcribe_input(spec, data_dir, pcm::Input::Call(raw)).await
}

async fn transcribe_input(
    spec: &VoiceSpec,
    data_dir: &Path,
    source: pcm::Input<'_>,
) -> Result<String, String> {
    if spec.stt == SttMode::Off {
        return Err("語音輸入已關閉（voice.stt: off）".to_string());
    }
    let python = venv_dir(spec, data_dir).join("bin").join("python");
    if !python.exists() {
        return Err(format!(
            "找不到語音環境 {}（先跑 scripts/voice_setup.sh）",
            python.display()
        ));
    }
    let run = async {
        let mut child = tokio::process::Command::new(&python)
            .args(["-I", "-c", STT_SCRIPT])
            .arg(&spec.stt_model)
            .arg(&spec.stt_language)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().expect("piped model stdin");
        // Drain both output pipes while feeding input. Never accept a transcript
        // of a partial stream, even when the interpreter exits successfully.
        let feed = async {
            match source.write(stdin).await {
                // A model import failure can close stdin first. Prefer its
                // diagnostic, but never accept success after a short write.
                Err(err) if err.kind() != std::io::ErrorKind::BrokenPipe => Err(err),
                result => Ok(result),
            }
        };
        let (written, out) = tokio::try_join!(feed, child.wait_with_output())?;
        if out.status.success() {
            written?;
        }
        Ok::<_, std::io::Error>(out)
    };
    let out = match tokio::time::timeout(STT_TIMEOUT, run).await {
        Err(_) => return Err(format!("轉文字超過 {} 秒", STT_TIMEOUT.as_secs())),
        Ok(Err(e)) => return Err(format!("轉文字程式無法執行：{e}")),
        Ok(Ok(out)) => out,
    };
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.lines().last().unwrap_or("").trim().to_string();
        return Err(format!("轉文字失敗：{last}"));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        return Err(NOTHING_HEARD.to_string());
    }
    Ok(text)
}

/// The part of `reply` worth reading aloud, or `None` when nothing is left.
///
/// Drops kage markers, fenced code, tables, URLs and inline code; strips
/// markdown punctuation; then cuts at the last sentence end within
/// `max_chars` and says the rest is in the text.
pub fn speakable(reply: &str, max_chars: usize) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut in_fence = false;
    for raw in reply.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        // kage markers on their own line ([KAGE_SPLIT], [KAGE_SEND_FILE: …]).
        if line.starts_with("[KAGE_") && line.ends_with(']') {
            continue;
        }
        // Table rows and separators.
        if line.starts_with('|') || line.chars().filter(|c| *c == '|').count() >= 2 {
            continue;
        }
        let mut s = line.to_string();
        // Links first, so the URL pass cannot swallow the closing paren.
        s = LINK_RE.replace_all(&s, "$1").into_owned();
        s = URL_RE.replace_all(&s, "").into_owned();
        s = INLINE_CODE_RE.replace_all(&s, "").into_owned();
        // Leading markdown: headings, quotes, bullets, numbered lists.
        s = LEAD_RE.replace(&s, "").into_owned();
        s = s.replace("**", "").replace("__", "").replace(['*', '`', '#'], "");
        let s = SPACES_RE.replace_all(s.trim(), " ").replace(" 。", "。").replace(" ，", "，");
        if !s.is_empty() {
            lines.push(s);
        }
    }
    let joined = lines.join("\n");
    if joined.trim().is_empty() {
        return None;
    }
    let total = joined.chars().count();
    if total <= max_chars {
        return Some(joined);
    }
    let head: Vec<char> = joined.chars().take(max_chars).collect();
    // Last sentence end inside the window; fall back to a hard cut.
    let cut = head
        .iter()
        .rposition(|c| matches!(c, '。' | '！' | '？' | '!' | '?' | '\n'))
        .filter(|i| *i >= max_chars / 3)
        .map(|i| i + 1)
        .unwrap_or(head.len());
    let mut out: String = head[..cut].iter().collect();
    let out_trim = out.trim_end().to_string();
    out = out_trim;
    if !out.ends_with(['。', '！', '？', '!', '?']) {
        out.push('。');
    }
    out.push_str(READ_THE_REST);
    Some(out)
}

static URL_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"https?://\S+").unwrap());
static SPACES_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\s{2,}").unwrap());
static INLINE_CODE_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"`[^`]*`").unwrap());
static LINK_RE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap());
static LEAD_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"^(#{1,6}\s*|>\s*|[-*•]\s+|\d+[.)、]\s*)+").unwrap()
});

/// Render `text` to an OGG/Opus voice note in `dir`; returns its path.
pub async fn synthesize(
    spec: &VoiceSpec,
    data_dir: &Path,
    text: &str,
    dir: &Path,
) -> Result<PathBuf, String> {
    if spec.tts == TtsMode::Off {
        return Err("語音回覆已關閉".to_string());
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("建目錄失敗：{e}"))?;
    let mp3 = dir.join("reply.mp3");
    let ogg = dir.join("reply.ogg");
    let edge = venv_dir(spec, data_dir).join("bin").join("edge-tts");
    run_step(
        tokio::process::Command::new(&edge)
            .arg("--voice")
            .arg(&spec.tts_voice)
            .arg("--text")
            .arg(text)
            .arg("--write-media")
            .arg(&mp3),
        "edge-tts",
    )
    .await?;
    run_step(
        tokio::process::Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-i"])
            .arg(&mp3)
            .args(["-c:a", "libopus", "-b:a", "32k", "-ac", "1", "-ar", "48000"])
            .arg(&ogg),
        "ffmpeg",
    )
    .await?;
    let _ = std::fs::remove_file(&mp3);
    Ok(ogg)
}

async fn run_step(cmd: &mut tokio::process::Command, what: &str) -> Result<(), String> {
    let run = cmd.kill_on_drop(true).output();
    match tokio::time::timeout(TTS_TIMEOUT, run).await {
        Err(_) => Err(format!("{what} 逾時")),
        Ok(Err(e)) => Err(format!("{what} 無法執行：{e}")),
        Ok(Ok(out)) if !out.status.success() => {
            let err = String::from_utf8_lossy(&out.stderr);
            Err(format!(
                "{what} 失敗：{}",
                err.lines().last().unwrap_or("").trim()
            ))
        }
        Ok(Ok(_)) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_bin(dir: &Path, name: &str, body: &str) {
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let p = bin.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn spec_with_venv(venv: &Path) -> VoiceSpec {
        VoiceSpec {
            venv: Some(venv.to_path_buf()),
            ..VoiceSpec::default()
        }
    }

    #[test]
    fn defaults_are_local_stt_and_edge_tts_in_taiwanese_mandarin() {
        let d = VoiceSpec::default();
        assert_eq!(d.stt, SttMode::Local);
        assert_eq!(d.tts, TtsMode::Edge);
        assert!(d.tts_voice.starts_with("zh-TW-"), "{}", d.tts_voice);
        assert_eq!(d.stt_model, "small");
        assert_eq!(d.stt_language, "zh");
    }

    #[test]
    fn config_without_voice_section_parses_to_defaults_and_off_parses() {
        let on: VoiceSpec = serde_yaml::from_str("{}").unwrap();
        assert_eq!(on, VoiceSpec::default());
        let off: VoiceSpec = serde_yaml::from_str("stt: off\ntts: off\n").unwrap();
        assert_eq!(off.stt, SttMode::Off);
        assert_eq!(off.tts, TtsMode::Off);
    }

    #[test]
    fn venv_defaults_under_data_dir() {
        let d = VoiceSpec::default();
        assert_eq!(
            venv_dir(&d, Path::new("/data")),
            PathBuf::from("/data/voice/venv")
        );
    }

    #[test]
    fn transcript_carries_the_driving_hint_then_the_words_then_any_caption() {
        let t = wrap_transcript("  明天幾點出發 ", "");
        assert_eq!(t, format!("{SPOKEN_HINT}\n明天幾點出發"));
        assert!(SPOKEN_HINT.contains("可能在開車"));
        assert!(SPOKEN_HINT.contains("不要表格清單"));
        let c = wrap_transcript("聽這個", "附註");
        assert!(c.ends_with("\n\n附註"), "{c}");
    }

    #[test]
    fn a_merged_turn_with_a_voice_note_in_it_is_still_spoken() {
        let merged = format!("先打一句\n\n{}", wrap_transcript("再講一句", ""));
        assert!(is_spoken_turn(&merged));
        assert!(!is_spoken_turn("全部用打的"));
    }

    #[test]
    fn spoken_reply_only_for_voice_turns_with_tts_on() {
        let on = VoiceSpec::default();
        assert!(wants_spoken_reply(&on, true));
        assert!(!wants_spoken_reply(&on, false));
        let off = VoiceSpec {
            tts: TtsMode::Off,
            ..VoiceSpec::default()
        };
        assert!(!wants_spoken_reply(&off, true));
    }

    #[test]
    fn speakable_drops_code_urls_tables_and_markers() {
        let reply = "## 結論\n**明天 11 點**出發，看 https://example.com/x 。\n```\ncargo test\n```\n| a | b |\n|---|---|\n- 帶 `id.txt` 身分證\n[KAGE_SPLIT]\n[地圖](https://maps.example)在這";
        let s = speakable(reply, 300).unwrap();
        assert!(!s.contains("http"), "{s}");
        assert!(!s.contains("cargo"), "{s}");
        assert!(!s.contains('|'), "{s}");
        assert!(!s.contains("KAGE"), "{s}");
        assert!(!s.contains('*') && !s.contains('#') && !s.contains('`'), "{s}");
        assert!(s.contains("結論") && s.contains("明天 11 點出發"), "{s}");
        assert!(s.contains("帶 身分證"), "{s}");
        assert!(s.contains("看。"), "{s}");
        assert!(s.contains("地圖在這"), "{s}");
    }

    #[test]
    fn speakable_cuts_long_replies_at_a_sentence_and_points_to_the_text() {
        let long = "第一句很長。".repeat(100);
        let s = speakable(&long, 50).unwrap();
        assert!(s.ends_with(READ_THE_REST), "{s}");
        let spoken = s.trim_end_matches(READ_THE_REST);
        assert!(spoken.chars().count() <= 50, "{}", spoken.chars().count());
        assert!(spoken.ends_with('。'), "{spoken}");
    }

    #[test]
    fn speakable_returns_none_when_nothing_is_readable() {
        assert_eq!(speakable("```\nfn x() {}\n```\nhttps://a.b", 300), None);
        assert_eq!(speakable("", 300), None);
    }

    #[test]
    fn short_reply_is_read_whole_without_the_pointer() {
        let s = speakable("好，十一點出發。", 300).unwrap();
        assert_eq!(s, "好，十一點出發。");
    }

    #[tokio::test]
    async fn transcribe_runs_the_venv_python_and_returns_its_output() {
        let dir = tempfile::tempdir().unwrap();
        // The mock interpreter consumes the stream before returning its args.
        fake_bin(dir.path(), "python", r#"shift 3; echo " 你好 $1 $2 $(wc -c) ""#);
        let spec = spec_with_venv(dir.path());
        let voice = vec![0u8; 128 * 1024];
        let got = transcribe_pcm(&spec, Path::new("/unused"), &voice).await.unwrap();
        assert_eq!(got, "你好 small zh 262144");
    }

    #[tokio::test]
    async fn file_decoder_arguments_and_failed_partial_stream() {
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path(), "python", "cat");
        let spec = spec_with_venv(dir.path());
        let decoder = dir.path().join("bin/decoder");
        let run = |name: &'static str| transcribe_input(&spec, dir.path(), pcm::Input::File {
            path: Path::new(name), decoder: &decoder,
        });
        fake_bin(dir.path(), "decoder", r#"echo "$@""#);
        assert_eq!(run("a.ogg").await.unwrap(),
            "-nostdin -loglevel error -i a.ogg -f f32le -ac 1 -ar 16000 -");
        assert_eq!(run("a.s16le").await.unwrap(),
            "-nostdin -loglevel error -f s16le -ar 16000 -ac 1 -i a.s16le -f f32le -ac 1 -ar 16000 -");
        fake_bin(dir.path(), "decoder", "echo partial; exit 2");
        assert!(run("a.ogg").await.unwrap_err().contains("音訊解碼失敗"));
    }

    #[tokio::test]
    async fn pcm_half_sample_tail_keeps_the_file_decoder_compatibility() {
        // The decoder is an optional voice dependency. Exercise the real
        // boundary when it is installed, without loading an inference model.
        if std::process::Command::new("ffmpeg").arg("-version").output()
            .is_err()
        {
            eprintln!("ffmpeg not installed; half-sample decoder check skipped");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path(), "python", r#"printf 'bytes '; wc -c"#);
        let spec = spec_with_venv(dir.path());
        let got = transcribe_pcm(&spec, dir.path(), &[0, 64, 1]).await.unwrap();
        assert_eq!(got, "bytes 4", "one full sample must survive the half-sample tail");
    }

    #[tokio::test]
    async fn model_failure_keeps_its_diagnostic_after_closing_input_early() {
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path(), "python", "echo model-import-failed >&2; exit 3");
        let spec = spec_with_venv(dir.path());
        // Larger than a pipe so the producer must see the early close.
        let raw = vec![0u8; 512 * 1024];
        let err = transcribe_pcm(&spec, dir.path(), &raw).await.unwrap_err();
        assert!(err.contains("model-import-failed"), "{err}");
        fake_bin(dir.path(), "python", "echo partial-success; exit 0");
        assert!(transcribe_pcm(&spec, dir.path(), &raw).await.is_err(),
            "an early successful exit must not accept a partial transcript");
    }

    #[tokio::test]
    async fn decoder_failure_is_kept_when_the_model_also_fails() {
        let dir = tempfile::tempdir().unwrap();
        fake_bin(dir.path(), "python", "cat >/dev/null; echo model-failed >&2; exit 3");
        fake_bin(dir.path(), "decoder", "echo partial; exit 2");
        let spec = spec_with_venv(dir.path());
        let decoder = dir.path().join("bin/decoder");
        let err = transcribe_input(&spec, dir.path(), pcm::Input::File {
            path: Path::new("a.ogg"), decoder: &decoder,
        }).await.unwrap_err();
        assert!(err.contains("音訊解碼失敗"), "{err}");
    }

    #[tokio::test]
    async fn transcribe_reports_missing_venv_off_failure_and_silence() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec_with_venv(&dir.path().join("nope"));
        let e = transcribe(&spec, Path::new("/x"), Path::new("/a")).await.unwrap_err();
        assert!(e.contains("voice_setup.sh"), "{e}");

        let off = VoiceSpec {
            stt: SttMode::Off,
            ..spec_with_venv(dir.path())
        };
        let e = transcribe(&off, Path::new("/x"), Path::new("/a")).await.unwrap_err();
        assert!(e.contains("關閉"), "{e}");

        fake_bin(dir.path(), "python", "echo boom >&2; exit 3");
        let e = transcribe_pcm(&spec_with_venv(dir.path()), Path::new("/x"), &[0, 0])
            .await
            .unwrap_err();
        assert!(e.contains("boom"), "{e}");

        fake_bin(dir.path(), "python", "cat >/dev/null; echo '   '");
        let e = transcribe_pcm(&spec_with_venv(dir.path()), Path::new("/x"), &[0, 0])
            .await
            .unwrap_err();
        assert!(e.contains("沒有聽到"), "{e}");
    }

    #[tokio::test]
    async fn synthesize_fails_cleanly_when_edge_tts_is_missing_or_off() {
        let dir = tempfile::tempdir().unwrap();
        let spec = spec_with_venv(&dir.path().join("nope"));
        let out = dir.path().join("out");
        let e = synthesize(&spec, Path::new("/x"), "你好", &out).await.unwrap_err();
        assert!(e.contains("edge-tts"), "{e}");
        let off = VoiceSpec {
            tts: TtsMode::Off,
            ..spec
        };
        assert!(synthesize(&off, Path::new("/x"), "你好", &out).await.is_err());
    }

    #[tokio::test]
    async fn synthesize_passes_voice_and_text_to_edge_tts() {
        let dir = tempfile::tempdir().unwrap();
        // Fake edge-tts: record argv, write a dummy mp3. ffmpeg is real or
        // missing — either way the edge-tts step must have run with the
        // configured voice and the exact text.
        let log = dir.path().join("argv.txt");
        fake_bin(
            dir.path(),
            "edge-tts",
            &format!(r#"echo "$@" > {}; touch "$6""#, log.display()),
        );
        let spec = spec_with_venv(dir.path());
        let _ = synthesize(&spec, Path::new("/x"), "明天見", &dir.path().join("o")).await;
        let argv = std::fs::read_to_string(&log).unwrap();
        assert!(argv.contains("--voice zh-TW-HsiaoChenNeural"), "{argv}");
        assert!(argv.contains("--text 明天見"), "{argv}");
    }
}
