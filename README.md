# ao: cost optimizer for AI coding agents

`ao` reduces the tokens Claude Code sends and pays for, and gives it checked facts about your repository. It is one Rust binary that works as a Claude Code hook, a local API proxy and a project memory.

**Status: beta.** It is tested against a mock API with the real Claude Code client. It has not yet had a long session against the live API, so check `ao gain` on your own work before relying on it. Developed and tested on Linux. macOS should work but is untested; Windows is not supported.

**Contents:** [Quick start](#quick-start) · [What it does](#what-it-does) · [How it works](#how-it-works) · [Commands](#commands) · [Configuration](#configuration) · [Safety](#safety) · [Limits](#limits) · [Development](#development)

## Quick start

You need [Rust](https://rustup.rs) 1.89 or newer, git, and [Claude Code](https://claude.com/claude-code).

```bash
git clone https://github.com/rushown/agentoptimize
cd agentoptimize
cargo install --locked --path crates/ao-cli   # installs `ao` into ~/.cargo/bin

ao init      # adds the hooks to ~/.claude/settings.json (a backup is made)
ao doctor    # checks the setup
ao claude    # starts the proxy if needed, then Claude Code through it
```

Restart any Claude Code session that was already open. After working for a while:

```bash
ao gain      # usage, cache hit ratio and estimated savings
```

You can use either half alone. `ao init` with plain `claude` only filters command output; `ao claude` without `ao init` only uses the proxy.

To undo everything, run `ao init --uninstall`, stop the proxy, and delete `~/.local/share/ao` and `~/.config/ao` (Linux paths).

Prefer a container? See [Docker](docs/guide.md#install).

## What it does

| Problem | What `ao` does |
|---|---|
| Long build, test and git output is re-sent on every turn | Filters it before the agent sees it, and trims oversized tool results in API requests. The original stays available through `ao show <id>`. |
| Changing earlier text loses the prompt cache | Rewrites are repeatable and injected text is fixed for the whole conversation, so the cached prefix stays valid. |
| The agent guesses names and paths | Injects a short map of real files and symbols, plus notes that are marked `UNVERIFIED` when their source file has changed. |
| The agent greps around to find what depends on a file | `ao memory impact <file>` answers in one short call. |
| Replies are wordy | Injects a short block of output rules. |
| Simple work goes to an expensive model | Optional rules route requests to another Anthropic-compatible provider. Off until you add rules. |
| You can't see where tokens go | `ao gain` shows usage reported by the provider. Savings are labelled as estimates. |

In a small early test (two runs each, Claude Sonnet, about 20k tokens of noisy test output), the hook and proxy together cost about 30% less than plain Claude Code. On a tiny task there was no saving. Both predate the current version.

## How it works

```
Claude Code ── Bash command ──► ao hook ──► ao run ──► filtered output ──► agent
     │                                         └─ original kept for `ao show <id>`
     │
     └─ API request ──► ao proxy ──► trim large tool results
                                     add output rules and project memory
                                     apply routing rules
                                        │
                                        ▼
                             Anthropic (or a provider you chose)
                                        │
                        reply streamed back unchanged, usage recorded
```

## Commands

| Command | Purpose |
|---|---|
| `ao init [--uninstall]` | Add or remove the Claude Code hooks |
| `ao claude [args]` | Start Claude Code through the proxy |
| `ao gain [--days N] [--json]` | Usage and savings |
| `ao doctor` | Check the installation |
| `ao show <id> [--lines A-B] [--grep RE]` | Print output that was trimmed |
| `ao remember "<fact>" --file <path>` | Save a note tied to a file |
| `ao memory index\|list\|search\|symbol\|forget\|render\|graph\|deps\|impact` | Inspect project memory |
| `ao filter list` / `ao filter test "<cmd>"` | Inspect or try output filters |
| `ao proxy` | Run the proxy in the foreground |

`ao <command> --help` lists every option.

## Configuration

The defaults work without a config file. To change them:

```bash
mkdir -p ~/.config/ao
cp config/ao.example.toml ~/.config/ao/ao.toml
```

On macOS the folder is `~/Library/Application Support/ao`; `ao doctor` prints the exact path. No prices are built in, so `ao gain` shows dollars only after you fill in `[pricing.*]`.

To turn it off for one session, start plain `claude` with `AO_DISABLE=1`.

## Safety

- **Errors don't block you.** If a hook or request rewrite fails, the original goes through untouched.
- **File contents are never changed.** `Read`, `Edit` and `Write` results are left alone, and failed tool results are never cut.
- **Your permission rules still apply.** The hook never allows a command you had not allowed.
- **Credentials stay put.** Your Anthropic key is never sent to another provider, and upstream redirects are not followed.
- **Local only.** The proxy listens on loopback and refuses requests from web pages. Its database is readable only by you.

`ao` stores trimmed tool output (7 days after last use) and command lines (365 days) in that local database. Whatever those contain is stored too.

## Limits

- The proxy has no login, so other users on the same machine can reach it. Never expose it to a network.
- Routing sends your prompts to the provider you pick. Check its data terms first.
- The hook skips pipes, redirects, `cd`, background and multi-line commands.
- A server left running by a filtered command may die on its next write unless its output goes to a file.
- The symbol map and dependency graph use patterns, not a real parser, so they can miss things. Go imports are not graphed.
- Notes catch outdated facts about your repository. They don't make the model's reasoning correct.

## Where to go next

| I want to… | Read |
|---|---|
| Set up Docker, add a provider or write a filter | [docs/guide.md](docs/guide.md) |
| Fix a problem | [Troubleshooting](docs/guide.md#troubleshooting) |
| See every setting | [config/ao.example.toml](config/ao.example.toml) |
| Understand the design and its rules | [docs/architecture.md](docs/architecture.md) |

## Development

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Run these before pushing: CI does not run automatically. It can be started by hand from the Actions tab.

| Path | Contents |
|---|---|
| `crates/ao-cli` | The `ao` binary: hooks, installer, launcher, reports |
| `crates/ao-proxy` | Request rewriting, routing, streaming |
| `crates/ao-filters` | Output filters and `ao run` |
| `crates/ao-memory` | File and symbol index, notes, dependency graph |
| `crates/ao-core` | Config, SQLite storage, usage records, pricing |
| `examples` | Two pages from one prompt, made with and without `ao` |

Pushing a tag such as `v0.1.0` builds binaries into a draft release.

## License

[MIT](LICENSE)
