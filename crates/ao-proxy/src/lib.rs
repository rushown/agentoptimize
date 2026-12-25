//! Local proxy for the Anthropic, OpenAI and Gemini APIs: compress stale tool output, keep prompt-cache
//! prefixes stable, inject verified memory, route cheap work to other
//! providers and record real token usage.

pub mod gemini;
pub mod openai;
pub mod peer;
pub mod route;
pub mod server;
pub mod transform;
pub mod usage;

pub use server::{router, serve, AppState};
