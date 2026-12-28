# Connecting an agent

`ao` works with any agent and installs itself into none. You, or the agent itself, add the parts you want. `ao guide` prints this page.

**To let your agent do it, tell it:** *Run `ao guide` and connect yourself to ao.*

If you are that agent: find your row below, show the user the change before you edit any settings, keep what is already in the file, and finish with [Check that it works](#check-that-it-works).

## The parts

Each works alone. The proxy gives the most, so start there.

| Part | What it does | Needs |
|---|---|---|
| Proxy | trims old tool results, adds project memory, records usage | an agent whose API base URL can be set |
| Hook | shortens command output before the model sees it | an agent with an after-command hook that can replace output |
| `ao run`, `ao pipe` | the same shortening, called directly | nothing |

### Proxy

`ao with <command>` starts the proxy if needed, then runs the command with these variables set:

| API format | Variable | Base URL |
|---|---|---|
| Anthropic Messages | `ANTHROPIC_BASE_URL` | `http://127.0.0.1:8787` |
| OpenAI Responses and Chat Completions | `OPENAI_BASE_URL` | `http://127.0.0.1:8787/openai/v1` |
| Gemini `generateContent` | `GOOGLE_GEMINI_BASE_URL` | `http://127.0.0.1:8787/gemini` |

If the agent ignores the variable, put the URL in its settings. API keys are passed on unchanged. To use another compatible service (OpenRouter, a local model, …), set `openai_upstream`, `upstream` or `gemini_upstream` under `[server]` in `ao.toml`.

### Hook

`ao hook` reads an event as JSON on stdin and prints a replacement, or nothing. One command serves every event:

| `hook_event_name` | Effect |
|---|---|
| `PostToolUse` for the `Bash` tool | shortens the output of commands `ao` has a filter for |
| `SessionStart` | refreshes the project map |

It runs after the command and never changes it, so your agent's permission rules, prompts and sandbox work exactly as before.

### Direct calls

```bash
ao run -c "cargo test"                      # runs it, prints shortened output, keeps the exit code
cargo test 2>&1 | ao pipe -c "cargo test"   # shortens output you already have
```

For an agent with no suitable hook, a line in its instructions file (`AGENTS.md`, `GEMINI.md`, …) is enough: *Run noisy build, test and git commands as `ao run -c "<command>"`.*

> **Do not add `ao run` to an agent's always-allow list.** It runs whatever it is given, so allowing it allows everything. `ao show` and `ao memory` are safe to allow.

## Your own agent

```python
def shell(command: str) -> str:
    p = subprocess.run(command, shell=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    f = subprocess.run(["ao", "pipe", "-c", command, "--exit-code", str(p.returncode)],
                       input=p.stdout, stdout=subprocess.PIPE)
    return (f.stdout if f.returncode == 0 else p.stdout).decode(errors="replace")
```

Set your API client's base URL from the table above. If your shell tool's name is not already in `transform.tools` (see `config/ao.example.toml`), add it there.

## Known agents

Each was tested with the real client against a mock API.

| Agent | Proxy | Hook |
|---|---|---|
| Claude Code 2.1 | `ao with claude` | [below](#claude-code) |
| Codex 0.154 | [base URL](#codex), then `ao with codex` | [below](#codex), older models only |
| Gemini CLI 0.74, API key sign-in | `ao with gemini` | none: use the instruction line |
| OpenCode 1.19 | [base URL](#opencode), then `ao with opencode` | [plugin](#opencode) |

Other agents that use one of the three API formats should work through the proxy, but are untested.

### Claude Code

In `~/.claude/settings.json`:

```json
{
  "hooks": {
    "PostToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "ao hook" }] }
    ],
    "SessionStart": [
      { "hooks": [{ "type": "command", "command": "ao hook" }] }
    ]
  }
}
```

Failed commands keep their full output: Claude Code does not let a hook replace it.

**Upgrading from 0.1:** delete the `PreToolUse` entry containing `ao hook pre-tool-use`. It does nothing now. In 0.1 it could let a blocked command run, so upgrade if you used it.

### Codex

The same JSON goes in `~/.codex/hooks.json`. Approve it once with `/hooks` inside Codex; it is skipped until you do. Newer models run commands from scripts, where Codex ignores replaced output. The hook is harmless there, and the proxy does the trimming.

Base URL, in `~/.codex/config.toml` (API key or ChatGPT sign-in):

```toml
openai_base_url = "http://127.0.0.1:8787/openai/v1"
```

`codex exec` prints one `426 Upgrade Required` line at the start. That is expected: the proxy speaks HTTP, not WebSocket.

### OpenCode

Save as `~/.config/opencode/plugins/ao.js`:

```js
export const Ao = async () => ({
  "tool.execute.after": async (input, output) => {
    if (input.tool !== "bash" || typeof output.output !== "string") return
    const exit = String(output.metadata?.exit ?? 0)
    const p = Bun.spawnSync(["ao", "pipe", "-c", input.args.command, "--exit-code", exit],
      { stdin: Buffer.from(output.output) })
    if (p.success) output.output = p.stdout.toString()
  },
})
```

Base URL, in `~/.config/opencode/opencode.json`:

```json
{ "provider": { "openai": { "options": { "baseURL": "http://127.0.0.1:8787/openai/v1" } } } }
```

## Check that it works

Run a noisy command in the agent, then `ao gain`: *commands filtered* counts the hook and direct calls, *requests* counts the proxy.

## Disconnect

Remove what you added, or start the agent without `ao with`. `AO_DISABLE=1` turns the hook off for one session.
