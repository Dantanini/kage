//! Daily / weekly / monthly summary consolidation.
//!
//! Cron-driven (default `"0 21 * * *"` from `config.yaml.kokoro.consolidation_cron`).
//! Reads recent memory entries across all agents, produces consolidated
//! summaries into `$KAGE_V3_DATA_DIR/kokoro/consolidated/`.
//!
//! Implementation lands in R4.

#![allow(dead_code)]

use std::path::Path;

/// Summary granularity.
#[derive(Debug, Clone, Copy)]
pub enum Window {
    /// Yesterday.
    Daily,
    /// Last 7 days.
    Weekly,
    /// Last 30 days.
    Monthly,
}

/// Run a consolidation pass for the given window.
///
/// **Stub** — full implementation in R4.
pub fn run(_kokoro_dir: &Path, _window: Window) -> anyhow::Result<()> {
    todo!("R4")
}
