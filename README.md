# ao: cost optimizer for AI coding agents

`ao` reduces the tokens a coding agent sends and pays for, and gives it checked facts about your repository. It is one Rust binary with three parts: an output filter, a local API proxy and a project memory.

It works with any agent that uses the Anthropic, OpenAI or Gemini API format, including your own, and installs itself into none of them. An agent can [connect itself](docs/integrations.md).

**Status: beta.** It is tested against mock APIs with the real Claude Code, Codex, Gemini CLI and OpenCode clients. It has not yet had a long session against a live API, so check `ao gain` on your own work before relying on it. Developed and tested on Linux. macOS should work but is untested; Windows is not supported.

**Contents:** [Quick start](#quick-start) · [What it does](#what-it-does) · [How it works](#how-it-works) · [Commands](#commands) · [Configuration](#configuration) · [Safety](#safety) · [Limits](#limits) · [Development](#development)

## Quick start

You need [Rust](https://rustup.rs) 1.89 or newer and git.

```bash
git clone https://github.com/rushown/agentoptimize
cd agentoptimize
cargo install --locked --path crates/ao-cli   # installs `ao` into ~/.cargo/bin

ao doctor    # checks the setup
```

Nothing is connected yet, and `ao` changes no agent's settings. Tell your agent:

> Run `ao guide` and connect yourself to ao.

Or try the proxy by hand:

```bash
ao with claude      # or codex, gemini, opencode, or any command
```

Some agents also need a base URL in their settings: see [docs/integrations.md](docs/integrations.md). After working for a while:

```bash
ao gain      # usage, cache hit ratio and estimated savings
```

To undo everything, remove what you added to your agent, stop the proxy, and delete `~/.local/share/ao`, `~/.config/ao` and `/tmp/ao-<your user id>` (Linux paths).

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
agent ── command output ──► ao hook / ao pipe / ao run ──► shorter output
     │                              └─ original kept for `ao show <id>`
     │
     └─ API request ──► ao proxy ──► trim large tool results
                                     add output rules and project memory
                                     apply routing rules
                                        │
                                        ▼
                     Anthropic, OpenAI, Gemini or a provider you chose
                                        │
                        reply streamed back unchanged, usage recorded
```

## Commands

| Command | Purpose |
|---|---|
| `ao guide` | Print how to connect an agent |
| `ao with <command>` | Start any agent through the proxy |
| `ao hook` | Agent hook: shorten command output, refresh the project map |
| `ao run -c "<cmd>"` | Run a command and print its filtered output |
| `ao pipe -c "<cmd>"` | Filter output you already captured (stdin to stdout) |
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

To turn the hook off for one session, start the agent with `AO_DISABLE=1`. To skip the proxy, start the agent without `ao with`, or remove the base URL if you put it in the agent's settings.

## Safety

- **Errors don't block you.** If a hook or request rewrite fails, the original goes through untouched.
- **File contents are never changed.** `Read`, `Edit` and `Write` results are left alone, and so are shell commands that print a file in OpenAI- and Gemini-format requests. Failed tool results are never cut.
- **Your permission rules still apply.** The hook runs after a command and never changes one, so it cannot allow what you blocked. Do not put `ao run` on an always-allow list: it runs whatever it is given.
- **Cuts can be undone.** Long output is only cut when the original could be stored, even inside an agent's sandbox. Filters also drop known noise, such as compile progress and passing tests, without a marker.
- **Credentials stay put.** Your Anthropic key is never sent to another provider, and upstream redirects are not followed.
- **Local only.** The proxy listens on loopback and refuses requests from web pages. Its database is readable only by you.

`ao` stores trimmed tool output (7 days after last use) and command lines (365 days) in that local database. Whatever those contain is stored too.

## Limits

- The proxy has no password. On Linux it refuses local connections from other users of the machine (`server.allow_other_users = true` turns that off); on macOS they can reach it. Never expose it to a network.
- Routing rules and cache breakpoints apply to Anthropic-format requests only.
- Routing sends your prompts to the provider you pick. Check its data terms first.
- The hook skips failed commands, pipes, redirects, `cd`, background and multi-line commands.
- A server left running by a filtered command may die on its next write unless its output goes to a file.
- The symbol map and dependency graph use patterns, not a real parser, so they can miss things. Go imports are not graphed.
- Notes catch outdated facts about your repository. They don't make the model's reasoning correct.

## Where to go next

| I want to… | Read |
|---|---|
| Connect an agent | [docs/integrations.md](docs/integrations.md) |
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
| `crates/ao-cli` | The `ao` binary: hook, launcher, reports |
| `crates/ao-proxy` | Request rewriting (Anthropic, OpenAI and Gemini formats), routing, streaming |
| `crates/ao-filters` | Output filters, `ao run` and `ao pipe` |
| `crates/ao-memory` | File and symbol index, notes, dependency graph |
| `crates/ao-core` | Config, SQLite storage, usage records, pricing |
| `examples` | Two pages from one prompt, made with and without `ao` |

Pushing a tag such as `v0.2.0` builds binaries into a draft release.

## License

[MIT](LICENSE)
