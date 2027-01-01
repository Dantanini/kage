
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{ACTIVE_REGISTRY, TOPICS_DIR};

/// One active ephemeral topic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTopic {
    /// Topic display name (used as folder name).
    pub name: String,
    /// TG forum thread ID this topic owns.
    pub thread_id: i32,
    /// When the topic was created.
    pub created_at: DateTime<Utc>,
}

/// Registry root file structure.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    topics: Vec<ActiveTopic>,
}

/// In-memory registry — mirrors `topics/active.yaml`. All mutations persist.
#[derive(Debug, Clone)]
pub struct Registry {
    data_dir: PathBuf,
    topics: Vec<ActiveTopic>,
}

/// Errors from registry operations.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// IO error reading or writing the registry file.
    #[error("IO error: {0}")]
    Io(#[from] io::Error),
    /// YAML parse error in active.yaml.
    #[error("active.yaml parse error: {0}")]
    Parse(#[from] serde_yaml::Error),
    /// Topic name already exists in registry.
    #[error("topic {0:?} already registered")]
    Duplicate(String),
    /// thread_id already in use by another topic.
    #[error("thread_id {0} already registered for another topic")]
    ThreadIdInUse(i32),
}

impl Registry {
    /// Load registry from `$data_dir/topics/active.yaml`. Missing file = empty.
    pub fn load(data_dir: impl Into<PathBuf>) -> Result<Self, RegistryError> {
        let data_dir = data_dir.into();
        let path = data_dir.join(TOPICS_DIR).join(ACTIVE_REGISTRY);
        let topics = if path.exists() {
            let raw = fs::read_to_string(&path)?;
            if raw.trim().is_empty() {
                Vec::new()
            } else {
                serde_yaml::from_str::<RegistryFile>(&raw)?.topics
            }
        } else {
            Vec::new()
        };
        Ok(Self { data_dir, topics })
    }

    /// Snapshot of all active topics (in registration order).
    pub fn list(&self) -> &[ActiveTopic] {
        &self.topics
    }

    /// Find by name.
    pub fn find_by_name(&self, name: &str) -> Option<&ActiveTopic> {
        self.topics.iter().find(|t| t.name == name)
    }

    /// Find by TG thread_id (used by router for priority-1 thread routing
    /// fallback when the agent registry doesn't already cover the thread).
    pub fn find_by_thread(&self, thread_id: i32) -> Option<&ActiveTopic> {
        self.topics.iter().find(|t| t.thread_id == thread_id)
    }

    /// Register a new ephemeral topic. Persists immediately. Also creates the
    /// per-topic folder so the notes file has somewhere to live.
    pub fn add(&mut self, name: impl Into<String>, thread_id: i32) -> Result<(), RegistryError> {
        let name = name.into();
        if self.find_by_name(&name).is_some() {
            return Err(RegistryError::Duplicate(name));
        }
        if self.find_by_thread(thread_id).is_some() {
            return Err(RegistryError::ThreadIdInUse(thread_id));
        }
        let topic = ActiveTopic {
            name: name.clone(),
            thread_id,
            created_at: Utc::now(),
        };
        // Create folder for the topic before persisting registry, so notes can
        // be written immediately.
        let folder = self.data_dir.join(TOPICS_DIR).join(&name);
        fs::create_dir_all(&folder)?;
        self.topics.push(topic);
        self.persist()?;
        Ok(())
    }

    /// Remove an active topic from the registry. Returns the removed entry,
    /// or `None` if the name was not present. Does NOT delete the folder —
    /// archive / promote moves it instead.
    pub fn remove(&mut self, name: &str) -> Result<Option<ActiveTopic>, RegistryError> {
        let pos = self.topics.iter().position(|t| t.name == name);
        if let Some(idx) = pos {
            let removed = self.topics.remove(idx);
            self.persist()?;
            Ok(Some(removed))
        } else {
            Ok(None)
        }
    }

    /// Path to a registered topic's folder under `topics/`.
    pub fn topic_dir(&self, name: &str) -> PathBuf {
        self.data_dir.join(TOPICS_DIR).join(name)
    }

    /// Direct read of the underlying data dir.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    fn persist(&self) -> Result<(), RegistryError> {
        let path = self.data_dir.join(TOPICS_DIR).join(ACTIVE_REGISTRY);
        let parent = path.parent().expect("topics path must have parent");
        fs::create_dir_all(parent)?;
        let file = RegistryFile {
            topics: self.topics.clone(),
        };
        let yaml = serde_yaml::to_string(&file)?;
        fs::write(&path, yaml)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn load_missing_file_returns_empty_registry() {
        let dir = TempDir::new().unwrap();
        let reg = Registry::load(dir.path()).unwrap();
        assert!(reg.list().is_empty());
    }

    #[test]
    fn add_persists_and_round_trips() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        reg.add("travel_planning", 47).unwrap();

        // Reload from disk and check we see it.
        let reg2 = Registry::load(dir.path()).unwrap();
        assert_eq!(reg2.list().len(), 1);
        let t = &reg2.list()[0];
        assert_eq!(t.name, "travel_planning");
        assert_eq!(t.thread_id, 47);
    }

    #[test]
    fn add_creates_topic_folder() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        reg.add("代號討論", 99).unwrap();
        let folder = dir.path().join(TOPICS_DIR).join("代號討論");
        assert!(folder.is_dir());
    }

    #[test]
    fn duplicate_name_errors() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        reg.add("同名", 10).unwrap();
        let err = reg.add("同名", 20).unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate(_)));
    }

    #[test]
    fn duplicate_thread_id_errors() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        reg.add("a", 10).unwrap();
        let err = reg.add("b", 10).unwrap_err();
        assert!(matches!(err, RegistryError::ThreadIdInUse(_)));
    }

    #[test]
    fn remove_persists_and_returns_entry() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        reg.add("alpha", 10).unwrap();
        reg.add("beta", 20).unwrap();
        let removed = reg.remove("alpha").unwrap();
        assert_eq!(removed.unwrap().thread_id, 10);

        let reg2 = Registry::load(dir.path()).unwrap();
        assert_eq!(reg2.list().len(), 1);
        assert_eq!(reg2.list()[0].name, "beta");
    }

    #[test]
    fn remove_missing_returns_none() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        assert!(reg.remove("nope").unwrap().is_none());
    }

    #[test]
    fn lookup_methods_find_topic() {
        let dir = TempDir::new().unwrap();
        let mut reg = Registry::load(dir.path()).unwrap();
        reg.add("alpha", 42).unwrap();

        assert!(reg.find_by_name("alpha").is_some());
        assert!(reg.find_by_name("missing").is_none());
        assert_eq!(reg.find_by_thread(42).unwrap().name, "alpha");
        assert!(reg.find_by_thread(99).is_none());
    }
}
