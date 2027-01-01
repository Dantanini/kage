//! Agent loader — discovers agent repos under `$KAGE_V3_DATA_DIR/agents/`.
//!
//! Each agent repo contains its own `boundary.yaml`, 4-layer memory, skills,
//! and hooks. The framework only needs to know:
//!   - agent name
//!   - filesystem path
//!   - which roles can address it (loaded from `boundary.yaml`)
//!
//! See [`loader`] for the default `FilesystemAgentLoader` impl.

#![allow(dead_code)]

use std::path::PathBuf;

pub mod loader;

pub use loader::{AgentLoader, FilesystemAgentLoader, LoadedAgent};

/// Lightweight handle to an agent on disk.
#[derive(Debug, Clone)]
pub struct AgentHandle {
    /// Agent name (e.g. `"finance"`, `"baby"`). User-defined, no semantic value
    /// to the framework.
    pub name: String,

    /// Absolute filesystem path to this agent's repo.
    pub repo_path: PathBuf,
}

/// Errors emitted by the agent loader.
#[derive(Debug, thiserror::Error)]
pub enum AgentError {
    /// Agent directory missing.
    #[error("agent directory not found: {0}")]
    DirMissing(PathBuf),

    /// `boundary.yaml` missing inside agent repo.
    #[error("agent {name} missing boundary.yaml at {path}")]
    BoundaryMissing {
        /// Agent name.
        name: String,
        /// Expected boundary file path.
        path: PathBuf,
    },

    /// IO error reading agent file.
    #[error("agent {name} IO error: {source}")]
    Io {
        /// Agent name.
        name: String,
        /// Underlying IO error.
        #[source]
        source: std::io::Error,
    },

    /// Boundary YAML parse error.
    #[error("agent {name} boundary.yaml parse error: {source}")]
    Parse {
        /// Agent name.
        name: String,
        /// Underlying serde_yaml error.
        #[source]
        source: serde_yaml::Error,
    },
}
