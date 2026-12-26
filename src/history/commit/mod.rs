//! Runtime-memory to Git commit coordination.

mod pipeline;
pub(crate) mod runtime;
mod scope;
mod scope_candidates;
pub(in crate::history) mod scope_paths;
pub(crate) mod scoped_service;
pub(crate) mod service;
pub(in crate::history) mod staging;
mod state;
mod worktree;

#[cfg(test)]
#[path = "../../../tests/unit/project/versioning/commit/tests.rs"]
mod tests;
