//! MCP tools exposed to agents.
//!
//! Currently only [`cross_domain`] — agents querying memory of other agents
//! they don't normally have direct access to (subject to boundary check).

#![allow(dead_code)]

pub mod cross_domain;

pub use cross_domain::{request, CrossDomainError, CrossDomainRequest, CrossDomainResult};
