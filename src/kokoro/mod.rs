
#![allow(dead_code)]

pub mod consolidate;
pub mod frontmatter;
pub mod graph;
pub mod reader;
pub mod repo_files;
pub mod writer;

/// 4-layer depth selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// L1 — TLDR (≤4KB soft). Always loaded.
    Tldr = 1,
    /// L2 — SUMMARY (≤12KB soft). Always loaded.
    Summary = 2,
    /// L3 — CONTEXT (16KB truncation budget). Selectively loaded.
    Context = 3,
    /// L4 — FULL (entire `memory/` dir). Search-on-demand.
    Full = 4,
}

/// Soft byte budget per layer (None = unlimited).
pub const fn budget(depth: Depth) -> Option<usize> {
    match depth {
        Depth::Tldr => None,
        Depth::Summary => None,
        Depth::Context => Some(16_000),
        Depth::Full => None,
    }
}
