//! Output filtering for AI coding agents.
//!
//! * [`text`]: pure, deterministic normalisation (safe for prompt-cache prefixes).
//! * [`engine`]: TOML filter DSL and the built-in command filters.
//! * [`process`]: full pipeline with recoverable truncation.
//! * [`runner`]: the `ao run` command wrapper.

pub mod engine;
pub mod process;
pub mod runner;
pub mod text;

pub use engine::FilterSet;
