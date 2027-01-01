
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::agents::{AgentHandle, LoadedAgent};
use crate::config::{AgentRouting, BoundarySpec, DevAgentSpec, DispatcherKind};

/// Errors raised while loading the dev agent.
#[derive(Debug, Error)]
pub enum DevAgentError {
    /// `dev_agent.repo_path` doesn't exist on disk.
    #[error("dev agent repo_path missing: {0}")]
    PathMissing(PathBuf),
    /// Failed to read `dev_agent/boundary.yaml`.
    #[error("io reading boundary.yaml at {path}: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying error.
        #[source]
        source: std::io::Error,
    },
    /// `boundary.yaml` parse failure.
    #[error("parsing boundary.yaml at {path}: {source}")]
    Parse {
        /// Path that failed.
        path: PathBuf,
        /// Underlying serde error.
        #[source]
        source: serde_yaml::Error,
    },
}

/// Fully resolved dev agent + the (dispatcher, model, auto_mode)
/// settings the runner needs to dispatch to it. Held in `BotServices`
/// so the `/dev` handler can find it without a config re-read.
#[derive(Debug, Clone)]
pub struct LoadedDevAgent {
    /// Underlying agent shape (handle + boundary + routing). Always
    /// `persistent_session: false` for now; a future revision may
    /// expose this knob.
    pub agent: LoadedAgent,
    /// Override dispatcher kind, if the operator pinned one.
    pub dispatcher: Option<DispatcherKind>,
    /// Override model id, if the operator pinned one.
    pub model: Option<String>,
    /// Whether to plumb the dispatcher's auto-mode flag (claude
    /// `--dangerously-skip-permissions`, codex `--full-auto`,
    /// gemini `--yolo`).
    pub auto_mode: bool,
}

/// Load the dev agent if configured + enabled. Resolves `repo_path`
/// against `data_dir` only when it's relative; absolute paths pass
/// through (so `repo_path: ~/code/kage` style works).
///
/// Default boundary used when no `boundary.yaml` exists at the
/// repo_path: `allowed_roles: [owner]`, `cannot_share_with: []`,
/// `allowed_skills: []`. Lets the operator skip the file when the
/// only intended user is themselves.
pub fn load_dev_agent(
    data_dir: &Path,
    spec: &Option<DevAgentSpec>,
) -> Result<Option<LoadedDevAgent>, DevAgentError> {
    let Some(spec) = spec else {
        return Ok(None);
    };
    if !spec.enabled {
        return Ok(None);
    }
    let abs_path = if spec.repo_path.is_absolute() {
        spec.repo_path.clone()
    } else {
        data_dir.join(&spec.repo_path)
    };
    if !abs_path.exists() {
        return Err(DevAgentError::PathMissing(abs_path));
    }
    let boundary_path = abs_path.join("boundary.yaml");
    let boundary: BoundarySpec = if boundary_path.exists() {
        let raw = std::fs::read_to_string(&boundary_path).map_err(|e| DevAgentError::Io {
            path: boundary_path.clone(),
            source: e,
        })?;
        serde_yaml::from_str(&raw).map_err(|e| DevAgentError::Parse {
            path: boundary_path,
            source: e,
        })?
    } else {
        // Permissive default — only owner can talk to dev agent,
        // and any reply may go anywhere (allowed_skills: empty
        // because we don't enforce here; the dispatcher does).
        BoundarySpec {
            allowed_roles: vec!["owner".into()],
            cannot_share_with: vec![],
            allowed_skills: Some(vec![]),
        }
    };
    let agent = LoadedAgent {
        handle: AgentHandle {
            name: "dev".to_string(),
            repo_path: abs_path,
        },
        boundary,
        persistent_session: false,
        routing: AgentRouting::default(),
        thread_id: 0,
    };
    Ok(Some(LoadedDevAgent {
        agent,
        dispatcher: spec.dispatcher,
        model: spec.model.clone(),
        auto_mode: spec.auto_mode,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn returns_none_when_spec_missing() {
        let dir = tempdir().unwrap();
        let out = load_dev_agent(dir.path(), &None).unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn returns_none_when_disabled() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("dev-agent");
        std::fs::create_dir_all(&workspace).unwrap();
        let out = load_dev_agent(
            dir.path(),
            &Some(DevAgentSpec {
                enabled: false,
                repo_path: workspace,
                dispatcher: None,
                model: None,
                auto_mode: true,
            }),
        )
        .unwrap();
        assert!(out.is_none());
    }

    #[test]
    fn missing_repo_path_is_error() {
        let dir = tempdir().unwrap();
        let bad = dir.path().join("does-not-exist");
        let err = load_dev_agent(
            dir.path(),
            &Some(DevAgentSpec {
                enabled: true,
                repo_path: bad,
                dispatcher: None,
                model: None,
                auto_mode: true,
            }),
        )
        .unwrap_err();
        assert!(matches!(err, DevAgentError::PathMissing(_)));
    }

    #[test]
    fn loads_with_default_boundary_when_yaml_absent() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("dev-agent");
        std::fs::create_dir_all(&workspace).unwrap();
        let out = load_dev_agent(
            dir.path(),
            &Some(DevAgentSpec {
                enabled: true,
                repo_path: PathBuf::from("dev-agent"),
                dispatcher: Some(DispatcherKind::Claude),
                model: Some("claude-opus-4-7".into()),
                auto_mode: true,
            }),
        )
        .unwrap()
        .expect("loaded");
        assert_eq!(out.agent.handle.name, "dev");
        assert_eq!(out.agent.boundary.allowed_roles, vec!["owner".to_string()]);
        assert_eq!(out.dispatcher, Some(DispatcherKind::Claude));
        assert!(out.auto_mode);
    }

    #[test]
    fn reads_boundary_yaml_when_present() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("dev-agent");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("boundary.yaml"),
            "allowed_roles: [owner, partner]\ncannot_share_with: []\nallowed_skills: [bash, git]\n",
        )
        .unwrap();
        let out = load_dev_agent(
            dir.path(),
            &Some(DevAgentSpec {
                enabled: true,
                repo_path: PathBuf::from("dev-agent"),
                dispatcher: None,
                model: None,
                auto_mode: true,
            }),
        )
        .unwrap()
        .expect("loaded");
        assert!(out.agent.boundary.allowed_roles.contains(&"partner".to_string()));
        assert_eq!(
            out.agent.boundary.allowed_skills,
            Some(vec!["bash".into(), "git".into()])
        );
    }

    #[test]
    fn absolute_repo_path_bypasses_data_dir() {
        let dir = tempdir().unwrap();
        let workspace = tempdir().unwrap();
        let abs = workspace.path().to_path_buf();
        let out = load_dev_agent(
            dir.path(),
            &Some(DevAgentSpec {
                enabled: true,
                repo_path: abs.clone(),
                dispatcher: None,
                model: None,
                auto_mode: true,
            }),
        )
        .unwrap()
        .expect("loaded");
        assert_eq!(out.agent.handle.repo_path, abs);
    }
}
