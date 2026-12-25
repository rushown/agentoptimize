# Architecture

```
crates/
  ao-core     config (strict TOML), SQLite (WAL, 0600), blobs, ledger, pricing, token estimate
  ao-filters  text normalisation, TOML filter engine + built-ins, process pipeline, `ao run`
  ao-memory   repo index (ignore + per-language regexes), sourced facts, tree fingerprint, renderer
  ao-proxy    axum/tokio proxy: transform (Anthropic), openai, gemini, route, usage tap, admin endpoints
  ao-cli      `ao` binary: run/pipe, hook, launcher, guide, gain, doctor
```
Dependencies point one way: `cli → proxy → {filters, memory} → core`. The hook path (`ao hook`, `ao run`) never starts an async runtime.

## Agents are optional

The core knows wire formats, not agents. An agent connects through any of these, each usable alone:

| Point | Contract |
|---|---|
| `ao run -c CMD` | runs CMD, prints filtered output, keeps its exit code |
| `ao pipe -c CMD --exit-code N` | captured output on stdin, filtered output on stdout |
| `ao hook` | event as JSON on stdin, replacement output as JSON on stdout, or nothing |
| `<proxy>/v1/messages` | Anthropic Messages |
| `<proxy>/openai/v1/{responses,chat/completions}` | OpenAI formats |
| `<proxy>/gemini/…:{generateContent,streamGenerateContent}` | Gemini format |

Other paths pass through unchanged. There are no installers and no per-agent commands: supporting another agent should need documentation (`docs/integrations.md`, also built in as `ao guide`), not code.

## Request flow (`POST /v1/messages`)

1. Buffer body (≤128 MiB), parse JSON. **On any error forward the original bytes.**
2. Map `tool_use_id → tool name`. Only results of allow-listed tools (`Bash`, `Grep`, `Glob`, `WebFetch`, `WebSearch`, `mcp__*`) are eligible; `Read/Edit/Write` are excluded, and so are calls that fetch an omitted original (`ao show <id>`, `/ao/blob/<id>`).
3. For each eligible result: strip ANSI/OSC, collapse `\r` progress redraws, collapse ≥3 identical lines. If still ≥ `ccr_min_tokens`, store the normalised original in the blob store (id = SHA-256 prefix) and replace it with head + tail + a retrieval marker. Error results are normalised, never cut.
4. If the request defines tools, append `<ao-guidelines>` and `<ao-memory>` blocks to `system` (skipped if already present). The client's cache breakpoints are left where they are. The project comes from the working directory in `system` or in the messages before the first assistant turn.
5. If the client set no `cache_control`, add breakpoints on tools, system and the last message.
6. Evaluate routing rules; rewrite `model` and choose the provider. Client credentials are dropped for non-Anthropic providers.
7. Stream the response back **byte-for-byte** while a tap parses SSE `message_start`/`message_delta` (or the JSON `usage`) and writes the ledger row when the stream ends.

### OpenAI and Gemini formats

Steps 1, 3 and 7 are the same. Differences:

- Trimmed: `function_call_output` / `custom_tool_call_output` items and `role: "tool"` messages, and Gemini `functionResponse` outputs, for tools in `transform.tools`.
- These agents read files through the shell, so a call that prints a file (`cat`, `sed`, `head`, …) is exempt like `Read`. There is no error flag; an exit code stated at the top or end of the output is used instead.
- The injected text is a `developer` item before the first user item (Responses), or is appended to the system message (Chat) or `systemInstruction` (Gemini). Nothing is injected with `previous_response_id` or `conversation`, where it would accumulate, or with Gemini's `cachedContent`, which already fixes the system text.
- WebSocket upgrades get 426, on which Codex falls back to HTTP. zstd bodies are decompressed.
- A request with a `chatgpt-account-id` header only ever goes to `chatgpt_upstream`.
- Steps 5 and 6 (cache breakpoints, routing) do not apply.

## Invariants

- **Cache stability.** Step 3 is a pure function of one block's text and its tool call. The same block yields identical bytes on every later turn, so the cached prefix is not invalidated. (`transform_is_stable_across_turns` guards this.) The memory block is rendered once per conversation (client metadata + first message) and frozen until idle for 2 h. (`memory_is_frozen_per_conversation_and_found_in_messages` guards this.)
- **Recoverable.** Output is cut only after its original is stored. Where an agent's sandbox makes the data directory read-only, `ao run` stores it in a private directory under the temp directory; if that fails too, the output is not cut.
- **Idempotence.** Re-running the transform on its own output is a no-op (`[ao:` marker and sentinel tags).
- **Truth over cost.** Billing figures come from provider usage, never from our estimates; estimates are labelled.
- **Commands are never changed.** The hook acts after a command has run. Rewriting a command beforehand (as 0.1 did) hides it from permission rules: agents match the rewritten text, and `ao` cannot see every rule (flags, managed policy, other hooks). Do not reintroduce it.
- **Unknown is failure.** Without an exit code, output is never summarised as a success.

## Memory model

| Store | Provenance | Shown to the model when |
|---|---|---|
| repo map | file path + mtime/size, rebuilt incrementally at session start | always, within a token budget, newest files first |
| note + `--file` | SHA-256 of the file at save time | file hash matches at conversation start → *Verified*; else *UNVERIFIED* |
| note, no file | none | *UNVERIFIED* (lead only) |
| dependency edges | imports captured when a file is (re)indexed; edges rebuilt from stored imports + file set | on demand only (`impact`/`deps`/`graph`); hubs as one line |
| command outcome | exit code + working-tree fingerprint (git HEAD + path/size/mtime of changed files) | never injected; `ao memory list` shows it as verified while the fingerprint is unchanged |

**Cost discipline for memory.** The injected block is paid on every request (cached reads are cheaper but not free), so it is budgeted (default 1500 tokens), excludes test code from the map, and everything relational (graph, search) is pull-based. Measured on this repo: 32 files index in ~0.1 s; the block is ~1.1k tokens.

The fingerprint is deliberately coarse: it can only err toward *invalidating* a result, never toward trusting a stale one (same-size same-mtime edits within a clock tick are the one theoretical gap).

## What was borrowed from prior art

Studied: RTK (hook rewrite, TOML filter stages, tee/recover, cache-stable proxy rules), Caveman (terse-output discipline, fail-closed compression with recoverable originals), RouteLLM (threshold-based strong/weak routing), LLMLingua (budgeted token pruning), GPTCache (embedding cache; rejected here — semantic hits are unsafe for code with changing state), mem0 (fact extraction; replaced by explicit, sourced facts). The implementation is independent: RTK's engine and proxy are BUSL-1.1 and no code was copied from any of them.

## Threat model

Local single-user tool. The proxy trusts its clients (it forwards their credentials), so it binds to loopback; do not expose it. Web pages can reach loopback too, so requests with a foreign `Origin`, or a `Host` that is neither an IP address, `localhost` nor the host of `public_url` (DNS rebinding), get a 403. Upstream redirects are returned to the client, never followed, so an API key cannot be carried to another host. `ao with` only uses a server that identifies itself as ao. On Linux, a loopback client owned by another user (read from `/proc/net/tcp`) gets a 403; elsewhere there is no protection against other local users, and non-loopback clients are never checked. Tool output and repo files are treated as data: nothing in them is executed, filters are regex-only with size limits, project-local filter files are not loaded, and the memory renderer never follows symlinks out of the project root (`remember` rejects paths outside it).

## Crate dependencies (from the Cargo manifests)

```mermaid
graph LR
  cli[ao-cli] --> proxy[ao-proxy]
  cli --> filters[ao-filters]
  cli --> memory[ao-memory]
  cli --> core[ao-core]
  proxy --> filters
  proxy --> memory
  proxy --> core
  filters --> memory
  filters --> core
  memory --> core
```

Note: `ao memory graph` is derived from `use`/`mod`/`import` statements, so a call written fully qualified without a `use` (e.g. `ao_proxy::serve(..)`) creates no edge. The graph is a cheap, conservative aid — treat a missing edge as "unknown", and use grep when it matters.

## Roadmap (not implemented)

Escalation (retry on a stronger model when a cheaper one fails verification), routing for OpenAI-format requests, semantic search over notes, per-project config, LLMLingua-style pruning of old assistant turns.
