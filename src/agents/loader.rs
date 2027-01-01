//! Filesystem agent loader.
//!
//! `config.yaml` is the source of truth for agent boundaries. The loader
//! takes `spec.boundary` from the parsed config and ignores any on-disk
//! `boundary.yaml`. If a stale `boundary.yaml` exists with a different
//! shape we emit a `WARN` so the owner notices the drift — but config
//! still wins.

use std::fs;
use std::path::{Path, PathBuf};
use tracing::warn;

use super::{AgentError, AgentHandle};
use crate::config::{AgentRouting, AgentSpec, BoundarySpec};

/// Fully loaded agent — handle + boundary + routing hints, ready for the router.
#[derive(Debug, Clone)]
pub struct LoadedAgent {
    /// Stable handle (name + absolute path).
    pub handle: AgentHandle,

    /// Boundary from `config.yaml.agents[].boundary`, with the skill override
    /// kept optional until the dispatch prompt is built.
    pub boundary: BoundarySpec,

    /// Whether this agent should keep a long-lived session.
    pub persistent_session: bool,

    /// Routing hints copied from config.
    pub routing: AgentRouting,

    /// TG forum thread ID this agent owns. Source: `AgentSpec.thread_id` in
    /// `config.yaml`. Router uses this for priority-1 thread-based routing.
    pub thread_id: i64,
}

/// Anything that can hand back a list of fully-loaded agents.
pub trait AgentLoader {
    /// Load every registered agent. Fails on the first error — partial loads
    /// would silently disable agents and create routing surprises.
    fn load_all(&self) -> Result<Vec<LoadedAgent>, AgentError>;
}

/// Default loader — resolves each agent's `repo_path` against `data_dir` and
/// reads `boundary.yaml` from the resulting directory.
#[derive(Debug, Clone)]
pub struct FilesystemAgentLoader {
    /// Root of `$KAGE_V3_DATA_DIR` (used to resolve relative agent paths).
    pub data_dir: PathBuf,
    /// Agent specs from config (name + repo_path + persistent_session + routing).
    pub agents: Vec<AgentSpec>,
}

impl FilesystemAgentLoader {
    /// Construct from data dir + agent specs.
    pub fn new(data_dir: impl Into<PathBuf>, agents: Vec<AgentSpec>) -> Self {
        Self {
            data_dir: data_dir.into(),
            agents,
        }
    }
}

impl AgentLoader for FilesystemAgentLoader {
    fn load_all(&self) -> Result<Vec<LoadedAgent>, AgentError> {
        let mut out = Vec::with_capacity(self.agents.len());

        for spec in &self.agents {
            let abs_path = resolve_repo_path(&self.data_dir, &spec.repo_path);

            if !abs_path.exists() {
                return Err(AgentError::DirMissing(abs_path));
            }

            warn_on_disk_boundary_drift(&spec.name, &abs_path, &spec.boundary);

            out.push(LoadedAgent {
                handle: AgentHandle {
                    name: spec.name.clone(),
                    repo_path: abs_path,
                },
                boundary: spec.boundary.clone(),
                persistent_session: spec.persistent_session,
                routing: spec.routing.clone(),
                thread_id: spec.thread_id,
            });
        }

        Ok(out)
    }
}

/// Best-effort check for a stale on-disk `boundary.yaml`. Surfaces drift
/// as a `WARN`; never blocks the load. Silent when the file is absent
/// or parses to a `BoundarySpec` equal to the config-side spec.
fn warn_on_disk_boundary_drift(
    agent_name: &str,
    abs_path: &Path,
    config_boundary: &BoundarySpec,
) {
    let boundary_file = abs_path.join("boundary.yaml");
    if !boundary_file.exists() {
        return;
    }
    let raw = match fs::read_to_string(&boundary_file) {
        Ok(s) => s,
        Err(_) => return,
    };
    let disk: BoundarySpec = match serde_yaml::from_str(&raw) {
        Ok(b) => b,
        Err(_) => return,
    };
    let same = disk.allowed_roles == config_boundary.allowed_roles
        && disk.cannot_share_with == config_boundary.cannot_share_with
        && disk.allowed_skills == config_boundary.allowed_skills;
    if !same {
        warn!(
            target: "kage::agents::loader",
            agent = %agent_name,
            config_roles = ?config_boundary.allowed_roles,
            disk_roles = ?disk.allowed_roles,
            "boundary drift detected — config.yaml is source of truth, on-disk boundary.yaml ignored. Delete the file or edit config.yaml to silence this warning."
        );
    }
}

/// Resolve `repo_path` against `data_dir`. Absolute paths pass through.
fn resolve_repo_path(data_dir: &Path, repo_path: &Path) -> PathBuf {
    if repo_path.is_absolute() {
        repo_path.to_path_buf()
    } else {
        data_dir.join(repo_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn make_repo(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn spec_with_boundary(
        name: &str,
        repo_path: PathBuf,
        allowed_roles: Vec<&str>,
        cannot_share_with: Vec<&str>,
    ) -> AgentSpec {
        AgentSpec {
            name: name.into(),
            repo_path,
            thread_id: 1,
            persistent_session: false,
            default_effort: 3,
            dispatcher: None,
            model: None,
            routing: AgentRouting::default(),
            boundary: BoundarySpec {
                allowed_roles: allowed_roles.into_iter().map(String::from).collect(),
                cannot_share_with: cannot_share_with.into_iter().map(String::from).collect(),
                allowed_skills: None,
            },
        }
    }

    #[test]
    fn boundary_taken_from_config_spec_not_disk() {
        let dir = TempDir::new().unwrap();
        let path = make_repo(dir.path(), "finance");
        // Stale on-disk file with a different shape — should be ignored.
        fs::write(
            path.join("boundary.yaml"),
            "allowed_roles: [owner]\ncannot_share_with: []\n",
        )
        .unwrap();

        let loader = FilesystemAgentLoader::new(
            dir.path(),
            vec![spec_with_boundary(
                "finance",
                PathBuf::from("finance"),
                vec!["owner", "partner"],
                vec![],
            )],
        );
        let loaded = loader.load_all().unwrap();

        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].handle.name, "finance");
        // Config wins over the on-disk file.
        assert_eq!(loaded[0].boundary.allowed_roles, vec!["owner", "partner"]);
    }

    #[test]
    fn loads_multiple_agents() {
        let dir = TempDir::new().unwrap();
        make_repo(dir.path(), "finance");
        make_repo(dir.path(), "baby");

        let loader = FilesystemAgentLoader::new(
            dir.path(),
            vec![
                spec_with_boundary("finance", PathBuf::from("finance"), vec!["owner"], vec![]),
                spec_with_boundary(
                    "baby",
                    PathBuf::from("baby"),
                    vec!["owner", "partner"],
                    vec![],
                ),
            ],
        );
        let loaded = loader.load_all().unwrap();

        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1].boundary.allowed_roles, vec!["owner", "partner"]);
    }

    #[test]
    fn missing_dir_errors() {
        let dir = TempDir::new().unwrap();
        let loader = FilesystemAgentLoader::new(
            dir.path(),
            vec![spec_with_boundary(
                "ghost",
                PathBuf::from("ghost"),
                vec!["owner"],
                vec![],
            )],
        );
        let err = loader.load_all().unwrap_err();
        assert!(matches!(err, AgentError::DirMissing(_)));
    }

    #[test]
    fn absent_boundary_yaml_is_ok_when_config_provides_boundary() {
        let dir = TempDir::new().unwrap();
        make_repo(dir.path(), "nakedagent");

        let loader = FilesystemAgentLoader::new(
            dir.path(),
            vec![spec_with_boundary(
                "nakedagent",
                PathBuf::from("nakedagent"),
                vec!["owner"],
                vec![],
            )],
        );
        let loaded = loader.load_all().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].boundary.allowed_roles, vec!["owner"]);
    }

    #[test]
    fn malformed_boundary_yaml_is_silently_ignored() {
        // The on-disk file is now advisory only — drift warning logs
        // but the load proceeds using config.yaml.
        let dir = TempDir::new().unwrap();
        let path = make_repo(dir.path(), "broken");
        fs::write(path.join("boundary.yaml"), "allowed_roles: [unterminated\n").unwrap();

        let loader = FilesystemAgentLoader::new(
            dir.path(),
            vec![spec_with_boundary(
                "broken",
                PathBuf::from("broken"),
                vec!["owner"],
                vec![],
            )],
        );
        let loaded = loader.load_all().unwrap();
        assert_eq!(loaded.len(), 1);
    }

    #[test]
    fn absolute_repo_path_bypasses_data_dir() {
        let outer = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        make_repo(other.path(), "external");

        let loader = FilesystemAgentLoader::new(
            outer.path(),
            vec![spec_with_boundary(
                "external",
                other.path().join("external"),
                vec!["owner"],
                vec![],
            )],
        );
        let loaded = loader.load_all().unwrap();
        assert_eq!(loaded.len(), 1);
    }

    #[test]
    fn empty_agents_list_returns_empty_vec() {
        let dir = TempDir::new().unwrap();
        let loader = FilesystemAgentLoader::new(dir.path(), vec![]);
        assert!(loader.load_all().unwrap().is_empty());
    }
}
