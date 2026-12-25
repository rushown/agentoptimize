# Guide

## Install

**From source** (Rust 1.89+):
```bash
cargo install --path crates/ao-cli      # installs `ao` into ~/.cargo/bin
```

**Docker / Podman**
```bash
cp config/ao.example.toml config/ao.toml     # optional; defaults work
docker compose up -d --build                 # proxy on 127.0.0.1:8787
```
Repo-aware memory needs the container to see your code. Mount it read-only at its host path:
```bash
AO_PROJECTS=$HOME/code docker compose -f docker-compose.yml -f docker-compose.projects.yml up -d
```
In a container, omitted output is fetched with `curl` against the proxy (`AO_RETRIEVE_HINT=http`, preset in the image) because the agent's `ao` binary cannot see the container's store. The image runs as a non-root user with a read-only root filesystem, all capabilities dropped, and publishes the port on loopback only. **Never publish it to a network**: the proxy forwards whatever credentials the client sends.

## Connect an agent

See [integrations.md](integrations.md), or run `ao guide`. To send one request through the proxy unmodified, add the header `x-ao-bypass: 1`.

## Add another provider (e.g. DeepSeek)

Any provider that speaks the Anthropic Messages API works with no translation layer. DeepSeek documents one at `https://api.deepseek.com/anthropic`; check the provider's current docs for model names.

```toml
# ~/.config/ao/ao.toml
[providers.deepseek]
base_url    = "https://api.deepseek.com/anthropic"
api_key_env = "DEEPSEEK_API_KEY"

[[routes]]                       # first match wins; nothing is routed without rules
name     = "background-haiku-calls"
provider = "deepseek"
model    = "deepseek-v4-flash"
[routes.when]
model            = "claude-haiku*"
has_tools        = false
max_input_tokens = 8000
```
`export DEEPSEEK_API_KEY=…` in the shell that starts the proxy. Rule conditions: `model` (glob), `max_input_tokens`, `has_tools`, `last_user_regex`. Routed requests carry your prompt to that provider. Start narrow, compare quality, widen later; `ao gain` shows routed count and (with prices set) dollars saved.

## Grounded memory

```bash
ao memory index                                   # repo map (also runs at each session start)
ao remember "tokens expire with < not <=" --file src/auth.rs
ao memory list                                    # verified / STALE / unsourced
ao memory symbol parse_config
ao memory render                                  # exactly what the model will see
```
- A note is bound to the file's content hash. Edit the file and the note is shown as **UNVERIFIED**, not trusted.
- The proxy renders memory once per conversation and then freezes it: changing it mid-conversation would make the provider re-bill the whole history. Notes saved now appear in the next conversation (or after compaction or a proxy restart).
- Notes without `--file` are shown as unsourced leads. Keep notes to one claim, ≤600 bytes.
- `ao run` records the exit code of test/build/lint commands against a fingerprint of the working tree (git HEAD + changed files). `ao memory list` shows whether it still holds; it is not injected into the prompt.
- The model is told (in the injected guidelines) how to save notes itself.
- **Dependency graph.** Indexing also records imports (Rust `mod`/`use` incl. workspace crates, Python, JS/TS relative imports) and resolves them to files in the index. Unresolvable/external imports are ignored.
  ```bash
  ao memory impact src/auth.rs        # who depends on it, nearest first, plus tests likely affected
  ao memory deps src/auth.rs          # what it imports
  ao memory graph > deps.mmd          # Mermaid diagram (collapses to directories above 60 nodes)
  ```
  Output is capped (40 lines, default depth 2) so one query can never flood the context; use `--depth 1` to narrow. Docker: `curl 'http://127.0.0.1:8787/ao/impact?project=<root>&file=<path>'`, `/ao/graph?project=<root>`. The agent is told about `impact` in the injected guidelines; the only graph data injected into every request is a one-line list of the most depended-on files.
- Non-git directories get the repo map and notes but no test-result facts.

## Custom filters

Put filters in `~/.config/ao/filters.toml`; they take precedence over built-ins. Stages run in this order: `replace` → `match_output` (success only) → `strip_lines_matching` *or* `keep_lines_matching` → `truncate_lines_at` → `head_lines`/`tail_lines` → `max_lines` → `on_empty`.
```toml
[filters.my-build]
match_command         = '^make\s+release\b'
strip_lines_matching  = ['^\[ *\d+%\]', '^make\[\d+\]:']
max_lines             = 200
on_empty              = "make: ok"
```
Test it: `printf '…' | ao filter test "make release"`. Project-local filter files are intentionally unsupported (a cloned repo must not be able to hide output from your agent). On a non-zero exit code only the strip/truncate stages run with caps ×3.

## Reading `ao gain`

*Command output filtering* compares raw vs. delivered bytes (est.). *API traffic* is what the provider reported, including cache read/write. *Proxy edits* are estimates: *trimmed* counts each block once, *re-sends avoided* counts it again on every later request that would have carried it. With prices set, *net of proxy edits* converts both to dollars, minus injected text: first sends at the cache-write (or input) price, the rest at the cache-read price when the request hit the cache. Failed requests are not counted, and neither are savings from requests recorded before this split existed (they appear under *re-sends avoided*).

Usage history is kept for `ledger_ttl_days` (default 365, `0` = forever).

## Does it save money?

`ao gain` estimates what it trimmed. It cannot see what would have happened without `ao`, including extra turns spent fetching trimmed text. To measure that with Claude Code:

```bash
scripts/compare.py path/to/repo tasks.json --runs 3
```

`tasks.json` is a list like `[{"prompt": "Fix the failing test", "check": "cargo test"}]`. Each task runs on a fresh copy of the repo, once through the proxy and once without it. It reports Claude Code's own cost figure, turns and pass rate. **These are real, billed sessions.** Use several tasks and runs: one pair is mostly noise.

## Troubleshooting

| Symptom | Check |
|---|---|
| Command output is not shortened | the hook is in the agent's settings and the agent was restarted; `ao filter list` shows which commands have a filter |
| 502 `env var … is not set` | export the provider key where the *proxy* runs (compose: `.env` file) |
| Cache hit ratio low | something else rewrites the prefix; try `x-ao-bypass: 1` to compare |
| Need the omitted output | `ao show <id> [--lines A-B]` / `curl -s '127.0.0.1:8787/ao/blob/<id>?lines=A-B'` (kept 7 days after last use, 512 MiB cap) |
| 403 `unexpected Host or Origin header` | the agent reaches the proxy by a host name other than `localhost`: set `server.public_url` to that URL |
| A server started inside a filtered command dies on its next write | `ao run` stops reading once the command itself exits; redirect the server's output to a file |
| Memory block empty in Docker | project not mounted at its host path (see Docker) |
| Proxy log | `~/.local/share/ao/proxy.log` (when started by `ao with`); `RUST_LOG=debug` |

## Uninstall
Stop the proxy, delete `~/.local/share/ao`, `~/.config/ao` and `/tmp/ao-<your user id>`. Remove anything you added to your agents.
