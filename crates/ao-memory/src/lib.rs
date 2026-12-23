//! Grounded project memory.
//!
//! The goal is to stop an agent from asserting things that are not true of the
//! code *as it is now*. Three mechanisms, none of which needs an LLM:
//!
//! 1. **Repo map** – an index of real file paths and symbols, so names are
//!    looked up rather than guessed.
//! 2. **Sourced notes** – facts the agent saves are bound to a file's content
//!    hash. When the file changes the note is flagged `UNVERIFIED`, not
//!    silently trusted.
//! 3. **Outcome facts** – "tests passed" is only shown while the working tree
//!    is byte-for-byte the state it was observed in.

mod facts;
pub mod graph;
mod index;
mod render;
mod tree;

pub use facts::{forget, list, record_command_outcome, remember, search, Fact, Status};
pub use index::{find_symbols, index_project, IndexStats, SymbolHit};
pub use render::render;
pub use tree::tree_hash;
