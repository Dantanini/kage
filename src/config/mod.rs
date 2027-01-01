//! Configuration loader.
//!
//! Reads `$KAGE_V3_DATA_DIR/config.yaml`, validates schema, exposes typed
//! structs to the rest of the framework. **Never** hardcodes user-specific
//! values — chat IDs, role labels, agent names all live in the YAML.
//!
//! Sub-modules:
//! - [`schema`] — typed structs + serde deserialisation
//! - [`source`] — `ConfigSource` trait + `YamlConfigSource` default impl
//! - [`validate`] — cross-field consistency checks beyond what serde catches

pub mod schema;
pub mod source;
pub mod validate;

pub use schema::{
    AdminConfig, AgentDefaults, AgentRouting, AgentSpec, AuditConfig, BoundarySpec, Config,
    DevAgentSpec, DispatcherKind, KokoroConfig, ReviewerConfig, RoleSpec, RoutingConfig,
};
pub use source::{ConfigSource, YamlConfigSource};
pub use validate::{validate_config, ValidationError};

/// Top-level errors emitted by the config layer.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// Config file does not exist at the expected path.
    #[error("config file not found at {0}")]
    NotFound(std::path::PathBuf),

    /// YAML deserialisation failed.
    #[error("failed to parse YAML: {0}")]
    Parse(#[from] serde_yaml::Error),

    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    /// Cross-field validation failed.
    #[error("validation failed: {0:?}")]
    Validation(Vec<ValidationError>),
}
