use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: ServerCfg,
    pub transform: TransformCfg,
    pub memory: MemoryCfg,
    pub providers: BTreeMap<String, ProviderCfg>,
    pub routes: Vec<RouteCfg>,
    /// USD per million tokens, keyed by a lowercase substring of the model id.
    /// No prices are built in: fill in the figures from your provider's page.
    pub pricing: BTreeMap<String, Price>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerCfg {
    pub bind: String,
    /// Default upstream: the real Anthropic API.
    pub upstream: String,
    /// Where `/gemini/*` goes.
    pub gemini_upstream: String,
    /// Where `/openai/v1/*` goes. Any OpenAI-compatible base URL works.
    pub openai_upstream: String,
    /// Used instead when Codex is signed in with a ChatGPT account.
    pub chatgpt_upstream: String,
    /// URL the *agent* uses to reach this proxy (used in retrieval hints).
    pub public_url: String,
    /// Days to keep stored originals of compressed tool output.
    pub blob_ttl_days: u32,
    /// Hard cap on stored originals, in MiB (oldest are evicted first).
    pub blob_max_mb: u64,
    /// Days to keep usage history for `ao gain` (0 = forever).
    pub ledger_ttl_days: u32,
    pub max_body_mb: usize,
    /// Accept loopback clients owned by other users (checked on Linux only).
    pub allow_other_users: bool,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8787".into(),
            upstream: "https://api.anthropic.com".into(),
            gemini_upstream: "https://generativelanguage.googleapis.com".into(),
            openai_upstream: "https://api.openai.com/v1".into(),
            chatgpt_upstream: "https://chatgpt.com/backend-api/codex".into(),
            public_url: "http://127.0.0.1:8787".into(),
            blob_ttl_days: 7,
            blob_max_mb: 512,
            ledger_ttl_days: 365,
            max_body_mb: 128,
            allow_other_users: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransformCfg {
    /// Strip ANSI/progress noise and collapse repeated lines in tool results.
    pub normalize_tool_results: bool,
    /// Replace very large tool results with a head/tail preview; the original
    /// stays retrievable.
    pub ccr: bool,
    pub ccr_min_tokens: u64,
    pub ccr_head_lines: usize,
    pub ccr_tail_lines: usize,
    /// "cli" (`ao show <id>`) or "http" (`curl <public_url>/ao/blob/<id>`).
    pub retrieve_hint: String,
    /// Tools whose results may be compressed. `mcp__*` tools are always eligible.
    /// File-reading/writing tools are deliberately absent: edits need exact bytes.
    pub tools: Vec<String>,
    /// Inject the short efficiency/grounding guideline block.
    pub guidelines: bool,
    /// Inject the verified repo map and notes.
    pub inject_memory: bool,
    pub memory_budget_tokens: u64,
    /// Add cache breakpoints when the client set none.
    pub cache_breakpoints: bool,
}

impl Default for TransformCfg {
    fn default() -> Self {
        Self {
            normalize_tool_results: true,
            ccr: true,
            ccr_min_tokens: 2000,
            ccr_head_lines: 60,
            ccr_tail_lines: 40,
            retrieve_hint: "cli".into(),
            tools: [
                "Bash",
                "Grep",
                "Glob",
                "WebFetch",
                "WebSearch",
                "bash",
                "grep",
                "glob",
                "webfetch",
                "exec",
                "exec_command",
                "write_stdin",
                "shell",
                "shell_command",
                "run_shell_command",
                "grep_search",
                "web_fetch",
                "google_web_search",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            guidelines: true,
            inject_memory: true,
            memory_budget_tokens: 1500,
            cache_breakpoints: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemoryCfg {
    pub max_files: usize,
    pub max_file_kb: u64,
}

impl Default for MemoryCfg {
    fn default() -> Self {
        Self {
            max_files: 5000,
            max_file_kb: 512,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCfg {
    /// Base URL of an Anthropic-compatible API (no trailing `/v1/messages`).
    pub base_url: String,
    /// Environment variable holding this provider's API key.
    pub api_key_env: String,
    /// "bearer" (`Authorization: Bearer`) or "x-api-key".
    #[serde(default = "default_auth")]
    pub auth: String,
}

fn default_auth() -> String {
    "bearer".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteCfg {
    pub name: String,
    #[serde(default)]
    pub when: RouteWhen,
    pub provider: String,
    /// Model id sent to the provider. Defaults to the requested model.
    pub model: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct RouteWhen {
    /// Glob (`*` wildcard) matched against the requested model id.
    pub model: Option<String>,
    /// Estimated input tokens must not exceed this.
    pub max_input_tokens: Option<u64>,
    /// `false`: only requests that define no tools.
    pub has_tools: Option<bool>,
    /// Regex matched against the last user message text.
    pub last_user_regex: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut cfg: Config = match std::fs::read_to_string(path) {
            Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if let Ok(b) = std::env::var("AO_BIND") {
            cfg.server.bind = b;
        }
        if let Ok(u) = std::env::var("AO_UPSTREAM") {
            cfg.server.upstream = u;
        }
        if let Ok(u) = std::env::var("AO_GEMINI_UPSTREAM") {
            cfg.server.gemini_upstream = u;
        }
        if let Ok(u) = std::env::var("AO_OPENAI_UPSTREAM") {
            cfg.server.openai_upstream = u;
        }
        if let Ok(u) = std::env::var("AO_PUBLIC_URL") {
            cfg.server.public_url = u;
        }
        if let Ok(h) = std::env::var("AO_RETRIEVE_HINT") {
            cfg.transform.retrieve_hint = h;
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load_default() -> Result<Self> {
        Self::load(&crate::paths::config_path())
    }

    pub fn validate(&self) -> Result<()> {
        for r in &self.routes {
            anyhow::ensure!(
                r.provider == "anthropic" || self.providers.contains_key(&r.provider),
                "route '{}' references unknown provider '{}'",
                r.name,
                r.provider
            );
            if let Some(re) = &r.when.last_user_regex {
                regex_check(re).with_context(|| format!("route '{}' last_user_regex", r.name))?;
            }
        }
        for (name, p) in &self.providers {
            anyhow::ensure!(
                matches!(p.auth.as_str(), "bearer" | "x-api-key"),
                "provider '{name}': auth must be 'bearer' or 'x-api-key'"
            );
            anyhow::ensure!(
                p.base_url.starts_with("http"),
                "provider '{name}': base_url must be http(s)"
            );
        }
        anyhow::ensure!(
            matches!(self.transform.retrieve_hint.as_str(), "cli" | "http"),
            "transform.retrieve_hint must be 'cli' or 'http'"
        );
        Ok(())
    }
}

fn regex_check(_re: &str) -> Result<()> {
    // Compiled by the proxy router; kept dependency-free here. A cheap sanity
    // check: reject absurdly long patterns.
    anyhow::ensure!(_re.len() < 2000, "pattern too long");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        Config::default().validate().unwrap();
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("[server]\nbogus = 1").is_err());
    }

    #[test]
    fn route_needs_known_provider() {
        let cfg: Config = toml::from_str("[[routes]]\nname='x'\nprovider='nope'\n").unwrap();
        assert!(cfg.validate().is_err());
    }
}
