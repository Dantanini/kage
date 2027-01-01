//! Audio delivered to the local inference process is always 16 kHz mono f32le.
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncWrite, AsyncWriteExt};

pub(super) enum Input<'a> {
    Call(&'a [u8]),
    File { path: &'a Path, decoder: &'a Path },
}

pub(super) fn floats(input: &[u8], buf: &mut Vec<u8>) {
    buf.clear();
    for pair in input.chunks_exact(2) {
        let sample = i16::from_le_bytes([pair[0], pair[1]]);
        buf.extend_from_slice(&(f32::from(sample) / 32768.0).to_le_bytes());
    }
}

impl Input<'_> {
    pub(super) async fn write(self, mut sink: impl AsyncWrite + Unpin) -> std::io::Result<()> {
        match self {
            Self::Call(raw) => {
                if !raw.len().is_multiple_of(2) {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
                // Reuse a fixed scratch buffer even for the longest recording.
                let mut buf = Vec::with_capacity(32 * 1024);
                for chunk in raw.chunks(16 * 1024) {
                    floats(chunk, &mut buf);
                    sink.write_all(&buf).await?;
                }
            }
            Self::File { path, decoder } => {
                let mut cmd = tokio::process::Command::new(decoder);
                cmd.args(["-nostdin", "-loglevel", "error"]);
                if path.as_os_str().as_encoded_bytes().ends_with(b".s16le") {
                    cmd.args(["-f", "s16le", "-ar", "16000", "-ac", "1"]);
                }
                let mut child = cmd
                    .arg("-i")
                    .arg(path)
                    .args(["-f", "f32le", "-ac", "1", "-ar", "16000", "-"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()?;
                let mut stream = child.stdout.take().expect("piped decoder stdout");
                tokio::io::copy(&mut stream, &mut sink).await?;
                if !child.wait().await?.success() {
                    return Err(std::io::Error::other("音訊解碼失敗"));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn all_signed_samples_in_order_including_chunk_boundaries() {
        let raw: Vec<_> = (i16::MIN..=i16::MAX).flat_map(i16::to_le_bytes).collect();
        let mut out = Vec::new();
        Input::Call(&raw).write(&mut out).await.unwrap();
        assert_eq!(out.len(), 65536 * 4);
        for (i, bytes) in out.chunks_exact(4).enumerate() {
            let actual = f32::from_le_bytes(bytes.try_into().unwrap());
            assert_eq!(actual as f64, (i as f64 - 32768.0) / 32768.0);
        }
        assert!(Input::Call(&[1]).write(Vec::new()).await.is_err());
    }

    #[test]
    fn stt_wiring_uses_the_streamed_input() {
        let handoff = include_str!("../../voice_call/handoff.rs");
        let body = handoff
            .split("#[cfg(test)]")
            .next()
            .unwrap()
            .split("async fn transcribe(")
            .nth(1)
            .unwrap()
            .split("fn save(")
            .next()
            .unwrap();
        let code: String = body
            .lines()
            .map(|l| l.split("//").next().unwrap())
            .collect();
        assert!(code.contains(&["voice::", "transcribe_pcm("].concat()));
        let script = include_str!("../voice_stt.py");
        assert!(script.contains("sys.stdin.buffer.read()"));
        assert!(!script.contains("import subprocess"));
    }
}
