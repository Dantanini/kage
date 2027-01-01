//! Memory search: find passages of an agent's own memory repository.
//!
//! Retrieval is offline, with an optional local query encoder. The
//! nightly run keeps a passage store per agent outside the repository
//! ([`store::refresh`]); the `kage-search` command reads it, re-splits the
//! files that changed since, ranks three ways and prints where the best
//! passages are ([`command::run`]).
//!
//! The module uses nothing else of this crate but the list of repository
//! paths (`kokoro::repo_files`), so the command is built from the same files
//! without linking the service.

pub mod command;
pub mod rank;
pub mod search;
pub mod split;
pub mod store;

#[cfg(test)]
mod regress;

pub(crate) mod recall;
mod vector;
#[cfg(test)]
mod recall_tests;
