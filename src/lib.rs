//! Reusable backend application services for native USDHub hosts.
//!
//! Top-level ownership follows PLAN §3.5.2.

pub(crate) mod animation;
pub(crate) mod api;
pub(crate) mod app;
pub use app::hosts::native;
pub(crate) mod authoring;
pub(crate) mod bim;
pub(crate) mod cache;
pub(crate) mod comparison;
pub(crate) mod diagnostics;
pub(crate) mod document;
pub(crate) mod history;
pub(crate) mod physics;
pub mod project;
pub(crate) mod semantic;
pub(crate) mod transport;
pub(crate) mod viewport;
