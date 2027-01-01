//! Month-by-month spend of the voice call gateway.
//!
//! One small JSON file per month under `<data_dir>/voice_call/`, rewritten
//! after every usage report from the live model, so a call cut off halfway
//! (restart, crash) has already been counted. New calls are refused once the
//! month's figure reaches `voice_call.monthly_budget_usd`.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Prices;

/// What one month has cost so far.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MonthUsage {
    /// Estimated spend in US dollars, from the model's own token reports.
    pub usd: f64,
    /// Calls started.
    pub calls: u64,
    /// Seconds on the line.
    pub seconds: u64,
}

/// An amount to add to a month.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Delta {
    /// US dollars to add.
    pub usd: f64,
    /// Calls to add.
    pub calls: u64,
    /// Seconds to add.
    pub seconds: u64,
}

impl Delta {
    /// Both amounts together.
    pub fn plus(self, other: Delta) -> Delta {
        Delta {
            usd: self.usd + other.usd,
            calls: self.calls + other.calls,
            seconds: self.seconds + other.seconds,
        }
    }
}

/// `YYYY-MM` in Taipei time — the month a budget belongs to.
pub fn month_now() -> String {
    month_at(chrono::Utc::now())
}

pub(super) fn month_at(now: chrono::DateTime<chrono::Utc>) -> String {
    now.with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).expect("UTC+8"))
        .format("%Y-%m")
        .to_string()
}

/// Where a month's figures live.
pub fn path(data_dir: &Path, month: &str) -> PathBuf {
    data_dir.join("voice_call").join(format!("usage-{month}.json"))
}

/// A month's figures; a month with no file yet has spent nothing. A file
/// that cannot be read is an error, not zero — the caller refuses the call
/// rather than spending blind.
pub fn read(data_dir: &Path, month: &str) -> anyhow::Result<MonthUsage> {
    let file = path(data_dir, month);
    match std::fs::read_to_string(&file) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("{} 不是用量檔格式", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(MonthUsage::default()),
        Err(e) => Err(e).with_context(|| format!("讀不到 {}", file.display())),
    }
}

/// Add to a month and write it back (temp file + rename, so a crash never
/// leaves half a file). Callers serialise through the gateway's lock.
pub fn add(data_dir: &Path, month: &str, delta: Delta) -> anyhow::Result<MonthUsage> {
    let mut usage = read(data_dir, month)?;
    usage.usd += delta.usd;
    usage.calls += delta.calls;
    usage.seconds += delta.seconds;
    let file = path(data_dir, month);
    let dir = file.parent().expect("usage file has a parent");
    std::fs::create_dir_all(dir).with_context(|| format!("建不了 {}", dir.display()))?;
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&usage)?)
        .with_context(|| format!("寫不了 {}", tmp.display()))?;
    std::fs::rename(&tmp, &file).with_context(|| format!("換不了 {}", file.display()))?;
    Ok(usage)
}

/// US dollars for one `usageMetadata` report from the Live API.
///
/// Per-modality rows are priced by modality; tokens in the total that no
/// row accounts for (or a report without rows) are priced at the dearer of
/// the two rates for that direction, and thinking tokens are billed as
/// output — when unsure, estimate high. Each report covers one turn (checked
/// live: the second turn's response count was below the first's), so the
/// reports of a call add up.
pub fn cost_usd(meta: &Value, prices: &Prices) -> f64 {
    let side = |rows_key: &str, total_key: &str, text: f64, audio: f64| -> f64 {
        let dearer = text.max(audio);
        let rows = meta.get(rows_key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let (counted, priced) = rows.iter().fold((0.0, 0.0), |(counted, priced), row| {
            let tokens = row.get("tokenCount").and_then(Value::as_f64).unwrap_or(0.0);
            let rate = match row.get("modality").and_then(Value::as_str) {
                Some("TEXT") => text,
                Some("AUDIO") => audio,
                _ => dearer,
            };
            (counted + tokens, priced + tokens * rate)
        });
        // The rows do not always add up to the total (seen live: 210 of
        // 237); whatever they leave out is priced at the dearer rate.
        let total = meta.get(total_key).and_then(Value::as_f64).unwrap_or(0.0);
        priced + (total - counted).max(0.0) * dearer
    };
    let input = side("promptTokensDetails", "promptTokenCount", prices.input_text, prices.input_audio);
    let output = side(
        "responseTokensDetails",
        "responseTokenCount",
        prices.output_text,
        prices.output_audio,
    );
    let thinking = meta.get("thoughtsTokenCount").and_then(Value::as_f64).unwrap_or(0.0)
        * prices.output_text.max(prices.output_audio);
    (input + output + thinking) / 1_000_000.0
}
