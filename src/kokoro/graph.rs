
#![allow(dead_code)]

use std::path::Path;

/// Errors emitted by the graph builder.
#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialisation failed.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Rebuild `kokoro/graph.json` from current memory state.
///
/// **Stub** — full implementation in R5.
pub fn rebuild(_kokoro_dir: &Path, _agents_dir: &Path) -> Result<(), GraphError> {
    todo!("R5")
}
