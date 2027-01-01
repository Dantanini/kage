//! Read-only maintenance yield probe. Does not start the bot or change data.
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use serde_json::Value;
use std::{fs, path::Path};

/// Keep the legacy timestamp normalization, including microsecond truncation.
fn parse_ts(text: &str) -> Option<DateTime<Utc>> {
    let mut text = text.replace('Z', "+00:00");
    if let Some((head, rest)) = text.split_once('.') {
        let (fraction, zone) = rest
            .split_once('+')
            .map_or((rest, None), |(f, z)| (f, Some(z)));
        let fraction: String = fraction.chars().take(6).collect();
        text = match zone {
            Some(zone) => format!("{head}.{fraction}+{zone}"),
            None => format!("{head}.{fraction}"),
        };
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&text) {
        return Some(dt.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(&text, format) {
            return Some(dt.and_utc());
        }
    }
    NaiveDate::parse_from_str(&text, "%Y-%m-%d")
        .ok()?
        .and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc())
}

fn live_inflight(path: &Path, now: DateTime<Utc>) -> bool {
    let started = fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|row| row.get("started_at")?.as_str().and_then(parse_ts))
        .or_else(|| {
            fs::metadata(path)
                .ok()?
                .modified()
                .ok()
                .map(DateTime::<Utc>::from)
        });
    started.is_some_and(|started| now.signed_duration_since(started) < Duration::hours(6))
}

/// Same advisory result as the retained Python CLI. Unreadable records are quiet.
pub fn busy_reason(data: &Path, window_s: i64, now: DateTime<Utc>) -> Option<String> {
    if let Ok(entries) = fs::read_dir(data.join("inflight")) {
        for entry in entries.flatten() {
            if entry.file_name().as_encoded_bytes().ends_with(b".json")
                && live_inflight(&entry.path(), now)
            {
                return Some("inflight 有正在處理的訊息".into());
            }
        }
    }
    // Checked arithmetic keeps unusually large CLI windows from panicking.
    let since = now.checked_sub_signed(Duration::try_seconds(window_s)?)?;
    let future = now + Duration::minutes(1);
    for day in [now, now - Duration::days(1)] {
        let path = data
            .join("audit/raw")
            .join(format!("{}.jsonl", day.format("%Y-%m-%d")));
        let Ok(bytes) = fs::read(path) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines().rev() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if row.get("event_type").and_then(Value::as_str) != Some("inbound") {
                continue;
            }
            let Some(ts) = row.get("ts").and_then(Value::as_str).and_then(parse_ts) else {
                continue;
            };
            if since <= ts && ts <= future {
                return Some(format!(
                    "{} 秒前有人傳訊息",
                    now.signed_duration_since(ts).num_seconds()
                ));
            }
        }
    }
    None
}

fn arguments(
    args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<(std::path::PathBuf, i64), ()> {
    let mut args = args;
    let mut data = None;
    let mut window = 600;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--data-dir") => data = Some(std::path::PathBuf::from(args.next().ok_or(())?)),
            Some("--window") => {
                window = args
                    .next()
                    .ok_or(())?
                    .to_str()
                    .ok_or(())?
                    .parse()
                    .map_err(|_| ())?
            }
            Some(s) if s.starts_with("--data-dir=") => {
                data = Some(std::path::PathBuf::from(&s[11..]))
            }
            Some(s) if s.starts_with("--window=") => window = s[9..].parse().map_err(|_| ())?,
            _ => return Err(()),
        }
    }
    Ok((data.ok_or(())?, window))
}

fn main() -> std::process::ExitCode {
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg == "--help" || arg == "-h")
    {
        println!("usage: kage-busy --data-dir DIR [--window SECONDS]");
        return std::process::ExitCode::SUCCESS;
    }
    let Ok((data, window)) = arguments(std::env::args_os().skip(1)) else {
        eprintln!("usage: kage-busy --data-dir DIR [--window SECONDS]");
        return std::process::ExitCode::from(2);
    };
    match busy_reason(&data, window, Utc::now()) {
        Some(reason) => {
            println!("{reason}");
            std::process::ExitCode::SUCCESS
        }
        None => std::process::ExitCode::from(1),
    }
}
