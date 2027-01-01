
#![allow(dead_code)]

pub mod active;
pub mod archive;
pub mod notes;
pub mod promote;

pub use active::{ActiveTopic, Registry, RegistryError};
pub use archive::{
    archive_topic, list_archived, read_archived_notes, ArchiveError,
};
pub use notes::{append_note, read_notes, NotesError};
pub use promote::{
    execute_from_plan, plan_promote, promote, read_plan, write_plan, LayerDrafts, PlanFile,
    PlanProposal, PromoteError, PromoteResult,
};

/// Root directory name under `$DATA_DIR` for active topics.
pub const TOPICS_DIR: &str = "topics";

/// Root directory name under `$DATA_DIR` for archived topics.
pub const ARCHIVE_DIR: &str = "topics-archive";

/// Active registry filename inside `topics/`.
pub const ACTIVE_REGISTRY: &str = "active.yaml";

/// Notes filename inside each topic folder.
pub const NOTES_FILE: &str = "notes.md";
