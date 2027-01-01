//! Read complete records from the end of a UTF-8 log. Keep only the selected
//! results and a scratch window large enough for the longest visited record.
use std::io::{self, Read, Seek, SeekFrom};

pub(super) fn newest<T>(
    mut source: impl Read + Seek,
    limit: usize,
    mut select: impl FnMut(&str) -> Option<T>,
) -> io::Result<Vec<T>> {
    const BLOCK: usize = 16 * 1024;
    let mut found = Vec::new();
    if limit == 0 {
        return Ok(found);
    }
    let mut end = source.seek(SeekFrom::End(0))?;
    let mut size = BLOCK;
    let mut bytes = Vec::new();
    while end > 0 {
        let start = end.saturating_sub(size as u64);
        bytes.resize((end - start) as usize, 0);
        source.seek(SeekFrom::Start(start))?;
        source.read_exact(&mut bytes)?;
        // A leading fragment may even start inside a multibyte character.
        // Include its LF in the next window so CRLF and empty rows behave
        // exactly like str::lines on a contiguous buffer.
        let skip = if start == 0 {
            0
        } else if let Some(i) = bytes.iter().position(|&c| c == b'\n') {
            i + 1
        } else {
            bytes.len()
        };
        if skip == bytes.len() {
            size = size.checked_mul(2).ok_or(io::ErrorKind::InvalidData)?;
            continue;
        }
        let complete =
            std::str::from_utf8(&bytes[skip..]).map_err(|_| io::ErrorKind::InvalidData)?;
        for row in complete.lines().rev() {
            if let Some(item) = select(row) {
                found.push(item);
                if found.len() == limit {
                    return Ok(found);
                }
            }
        }
        end = start + skip as u64;
        size = BLOCK;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, SeekFrom};

    struct Counted {
        inner: Cursor<Vec<u8>>,
        bytes: usize,
    }
    impl Read for Counted {
        fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(dst)?;
            self.bytes += n;
            Ok(n)
        }
    }
    impl Seek for Counted {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }
    #[test]
    fn a_short_tail_never_reads_the_whole_log() {
        let mut data = "older\n".repeat(100_000);
        data.push_str("last\r\n");
        let mut reader = Counted {
            inner: Cursor::new(data.into_bytes()),
            bytes: 0,
        };
        assert!(
            newest(&mut reader, 0, |s| Some(s.to_owned()))
                .unwrap()
                .is_empty()
        );
        assert_eq!(reader.bytes, 0);
        let last = newest(&mut reader, 1, |s| Some(s.to_owned())).unwrap();
        assert_eq!(last, ["last"]);
        assert!(reader.bytes <= 16384, "read {} bytes", reader.bytes);
    }
    #[test]
    fn boundaries_match_lines_in_reverse_including_empty_and_multibyte_rows() {
        for size in [
            0, 1, 2, 8191, 8192, 16381, 16382, 16383, 16384, 16385, 32767, 65536, 135000,
        ] {
            for suffix in ["", "\n", "\r\n", "\n\n", "\r", "\n尾", "\n❄️\n"] {
                let data = format!(
                    "first\n{}\r\n中文\n{}{}",
                    "🍎".repeat(6500),
                    "a".repeat(size),
                    suffix
                );
                for limit in [1, 2, 3, 10, usize::MAX] {
                    let want: Vec<_> = data
                        .lines()
                        .rev()
                        .filter(|s| *s != "中文")
                        .take(limit)
                        .collect();
                    let got = newest(Cursor::new(data.as_bytes()), limit, |s| {
                        (s != "中文").then(|| s.to_owned())
                    })
                    .unwrap();
                    assert_eq!(got, want, "size={size}, suffix={suffix:?}, limit={limit}");
                }
            }
        }
    }
    #[test]
    fn can_skip_more_than_one_window_of_rows() {
        let text = format!("old\nkeep\n{}tail", "skip\n".repeat(12_000));
        let got = newest(Cursor::new(text), 2, |s| {
            (s != "skip").then(|| s.to_string())
        })
        .unwrap();
        assert_eq!(got, ["tail", "keep"]);
        let bad = Cursor::new(b"invalid\xff\n");
        assert!(newest(bad, 1, |s| Some(s.to_owned())).is_err());
        assert!(
            newest(Cursor::new(""), 1, |s| Some(s.to_owned()))
                .unwrap()
                .is_empty()
        );
    }
}

#[cfg(test)]
mod wiring {
    #[test]
    fn both_lookups_start_at_the_tail() {
        let pipeline = include_str!("../pipeline.rs")
            .split("#[cfg(test)]")
            .next()
            .unwrap();
        let needle = ["tail::", "newest("].concat();
        for name in ["read_recent_conversation_turns", "last_user_turn_at"] {
            let signature = format!("pub fn {name}(");
            let body = pipeline
                .split_once(&signature)
                .unwrap()
                .1
                .split_once("\n}")
                .unwrap()
                .0;
            let code = body
                .lines()
                .map(|l| l.split("//").next().unwrap())
                .collect::<String>();
            assert!(
                code.contains(&needle),
                "{name} must use a bounded tail read"
            );
            assert!(!code.contains("read_to_string("));
        }
    }
}
