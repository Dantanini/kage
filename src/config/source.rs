//! Config source — `ConfigSource` trait + default `YamlConfigSource`.

use std::fs;
use std::path::{Path, PathBuf};

use super::schema::Config;
use super::validate::validate_config;
use super::ConfigError;

/// Anything that can supply a fully-validated [`Config`].
pub trait ConfigSource {
    /// Load + validate config. Returns `Err` on file-missing, parse error,
    /// or validation failure.
    fn load(&self) -> Result<Config, ConfigError>;
}

/// Default impl — reads `<data_dir>/config.yaml` from disk.
#[derive(Debug, Clone)]
pub struct YamlConfigSource {
    /// Path to the config file (typically `$KAGE_V3_DATA_DIR/config.yaml`).
    pub path: PathBuf,
}

impl YamlConfigSource {
    /// Construct from data dir; appends `config.yaml`.
    pub fn from_data_dir(data_dir: impl AsRef<Path>) -> Self {
        Self {
            path: data_dir.as_ref().join("config.yaml"),
        }
    }

    /// Construct from explicit file path.
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl ConfigSource for YamlConfigSource {
    fn load(&self) -> Result<Config, ConfigError> {
        if !self.path.exists() {
            return Err(ConfigError::NotFound(self.path.clone()));
        }
        let raw = fs::read_to_string(&self.path)?;
        let cfg: Config = serde_yaml::from_str(&raw)?;
        let errors = validate_config(&cfg);
        if !errors.is_empty() {
            return Err(ConfigError::Validation(errors));
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    const VALID_YAML: &str = r#"
version: 1
roles:
  owner: { chat_id: 1, full_access: true }
  partner: { chat_id: 2, scope: ["family"] }
agents:
  - name: finance
    repo_path: ./agents/finance
    thread_id: 12
    boundary:
      allowed_roles: [owner]
      cannot_share_with: [partner]
  - name: baby
    repo_path: ./agents/baby
    thread_id: 13
    boundary:
      allowed_roles: [owner, partner]
kokoro:
  path: ./kokoro
  origin_field_required: true
routing:
  classifier_model: gpt-5-mini
  reviewer_model: o3
  fallback_agent: finance
reviewer:
  pii_patterns_file: ./reviewer/pii_patterns.yaml
audit: {}
admin:
  enabled_actions: [add_agent, status]
"#;

    #[test]
    fn load_valid_config_succeeds() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("config.yaml"), VALID_YAML).unwrap();
        let cfg = YamlConfigSource::from_data_dir(dir.path()).load().unwrap();
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.roles.len(), 2);
        assert_eq!(cfg.agents.len(), 2);
        assert!(cfg.agent_defaults.allowed_skills.is_empty());
        assert_eq!(cfg.agents[0].boundary.allowed_skills, None);
        assert_eq!(cfg.routing.classifier_model, "gpt-5-mini");
        assert_eq!(cfg.routing.fallback_agent, "finance");
    }

    /// A tier setting that could not work stops the config from loading, with
    /// its key; one that says nothing about tiers loads as before.
    #[test]
    fn a_tier_setting_that_cannot_work_is_named_when_the_config_loads() {
        let load = |extra: &str| {
            let dir = TempDir::new().unwrap();
            fs::write(dir.path().join("config.yaml"), format!("{VALID_YAML}{extra}")).unwrap();
            YamlConfigSource::from_data_dir(dir.path()).load()
        };
        let plain = load("").unwrap();
        assert_eq!(plain.schedule_tiers, Default::default());
        let set = load("schedule_tiers:\n  claude:\n    heavy: { model: opus }\n").unwrap();
        assert_eq!(set.schedule_tiers.claude.heavy.model.as_deref(), Some("opus"));

        let refused = load("schedule_tiers:\n  claude:\n    heavy: { model: opuss, effort: 9 }\n").unwrap_err();
        let ConfigError::Validation(problems) = refused else { panic!("{refused:?}") };
        let paths: Vec<&str> = problems.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(paths, ["schedule_tiers.claude.heavy.model", "schedule_tiers.claude.heavy.effort"]);
        assert!(problems[0].message.contains("opuss"), "{}", problems[0]);
        let misspelt = load("schedule_tiers:\n  claude:\n    heavvy: { model: opus }\n").unwrap_err();
        assert!(matches!(&misspelt, ConfigError::Parse(e) if e.to_string().contains("heavvy")), "{misspelt:?}");
    }

    #[test]
    fn repository_config_example_loads() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("config.yaml"),
            include_str!("../../examples/config.yaml"),
        )
        .unwrap();
        let cfg = YamlConfigSource::from_data_dir(dir.path()).load().unwrap();
        assert_eq!(cfg.agents[0].boundary.allowed_skills, None);
    }

    #[test]
    fn missing_file_returns_not_found() {
        let dir = TempDir::new().unwrap();
        let err = YamlConfigSource::from_data_dir(dir.path()).load().unwrap_err();
        assert!(matches!(err, ConfigError::NotFound(_)));
    }

    #[test]
    fn malformed_yaml_returns_parse_error() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("config.yaml"), "this: is: not: yaml: [").unwrap();
        let err = YamlConfigSource::from_data_dir(dir.path()).load().unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn missing_required_field_returns_parse_error() {
        let dir = TempDir::new().unwrap();
        // missing `agents` field entirely
        let bad = r#"
version: 1
roles: {}
kokoro: { path: ./kokoro }
routing:
  classifier_model: gpt-5-mini
  reviewer_model: o3
  fallback_agent: x
reviewer:
  pii_patterns_file: ./x.yaml
audit: {}
admin: {}
"#;
        fs::write(dir.path().join("config.yaml"), bad).unwrap();
        let err = YamlConfigSource::from_data_dir(dir.path()).load().unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }
}
