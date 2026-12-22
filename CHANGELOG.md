# Changelog

## [0.14.5] - 2026-12-22

Added

- Top-level timeout config keys in `sub-bot.json` (all optional, must be `>= 1`): `fsTimeoutSecs` (default `30`, blocking filesystem operations for file tools and session/task/usage/issue persistence), `searchTimeoutSecs` (default `300`, `grep` / `find` search limit), and `tcpKeepaliveTimeoutSecs` (default `90`, outbound HTTP TCP keepalive / Linux `TCP_USER_TIMEOUT`).
- OpenAI in-stream rate limits (`rate_limit_exceeded`, `slow_down`) and in-stream quota errors (`insufficient_quota`) now preserve their error codes on the Responses API and trigger account failover (switching to the next eligible account and cooling down the rate-limited one), matching HTTP 429 behavior while keeping single-account retry behavior intact.

Fixed

- A path that never answers (macOS privacy prompt, unplugged or unreachable volume) no longer freezes `serve`. Filesystem work runs off the async workers with a 30-second limit (`grep` / `find`: 300 seconds). Only requests that need that path fail, with HTTP 503. A run can be aborted while a file tool is stuck, and a `write` or `edit` that was given up while opening its file does not change it later.
- A run waits at most 30 seconds for a hung session file, then goes on. Its messages stay in memory and are written in order once the file responds again. While the task journal hangs, new async tasks are rejected with HTTP 503.
- A failed write to a session file (disk full, permissions) left a gap in the history, or half a line that made the whole file unreadable. The half line is now removed, and the messages are kept and written in order later. `serve` retries as long as the session stays in memory and once more on `DELETE` and at shutdown, and logs a WARN with the number of messages that are lost.
- An async `/v1/chat` whose task cannot be journaled answers HTTP 500 and reports `store_write_failed`, instead of 404 `session not found`.
- API keys that do not start with `sk-` are removed from errors in which an OpenAI-compatible server echoes them. They could reach responses, events and logs, also through a failed model list.
- The process exits even if a system call is stuck. Writes that are still blocked 3 seconds after shutdown are lost.
- Resuming one session concurrently could interleave writes in its JSONL file, and a purge during a resume could bring the session back.
- Long silent reasoning no longer loses its connection to one dropped keepalive probe: on Linux the HTTP library's default 30-second `TCP_USER_TIMEOUT` cut the stream. All outbound clients now probe after 15 seconds and give up after 90 seconds without an answer.
- OpenAI faults reported inside a stream (`server_error`, `server_is_overloaded`, `rate_limit_exceeded`, `slow_down`) are retried like the same HTTP errors. A stalled error body delays a retry by at most 10 seconds instead of the stream idle timeout. An LLM call stops as soon as nothing reads its events, also with several accounts. Chat Completions streams may leave out the space after `data:`.
- `/v1/chat` with `stream: true` sends a keep-alive comment every 15 seconds. `/v1/sessions/{id}/events` ends when the session is deleted, evicted or the server stops, instead of keeping the session in memory and delaying shutdown.
- A synchronous `/v1/chat` keeps its time limit after the client disconnects, unless other requests still need the run.
- A task submitted while the session's previous run was settling could return the previous answer and miss its approval webhook.
- MCP: aborting a call during a reconnect left the server in `connecting`, and new sessions did not get its tools; a non-UTF-8 byte on a server's stderr closed the pipe and could kill the server; shutdown no longer waits for a reconnect in progress.
- `turns`, `ask --session --max-turns` and the final `session_state` request of `ask --json` no longer wait forever for a daemon that does not respond.
- `run --json` includes `cacheWrite5m`, `cacheWrite1h`, `cacheWrite30m` and `cacheWrite12h` in `totalUsage`.
- Deleting a running session (without `purge`) answers after the aborted run has written its last messages, at the latest after 2 seconds. A client that used the session again right away could end up with two results for one tool call in the session file.
- Deleting a session right after its run no longer leaks its issue subscription.
- Deleting a session or stopping the server during a manual compaction no longer runs the messages queued in the meantime.

Changed

- `configuration selected` is logged at DEBUG for `ask`, `turns`, `usage` and `pricing`; other commands still log it at INFO.
- LLM retry logs carry the redacted underlying error as `cause`.
- Dependencies: `rmcp` 3.17.0, `rustix` 1.1.7 (`cargo update`).
- Less work per model call: the context is copied once instead of three times, and the OpenAI request is no longer copied for every retry. Webhook deliveries reuse connections, an idle daemon no longer wakes up every 25 ms, and listing sessions no longer copies every conversation.

## [0.14.4] - 2026-12-21

- Added Claude Opus 5.6 and Sonnet 5.6 (`claude-opus-5-6`, `claude-sonnet-5-6`): adaptive-thinking efforts `low, medium, high, xhigh, max`; default effort `medium` for Opus 5.6 (like Opus 5.5) and `high` for Sonnet 5.6 (like Sonnet 5.5). The built-in Claude context window stays the conservative 200k used for all Claude models.
- The default Claude model is now `claude-opus-5-6` (`DEFAULT_CLAUDE_MODEL`). Existing config files keep their own profile `model` / `providers.anthropic.defaultModel`.
- Added builtin prices from models.dev for `anthropic/claude-opus-5-6` (same as Opus 5.5) and `anthropic/claude-sonnet-5-6` (same as Sonnet 5.5). Opus 5.5 / Sonnet 5.5 metadata and prices are kept for historical usage.
- Dependencies: `cargo update` (tokio 1.55.0, libc 0.2.192, block-buffer 0.12.3, smallvec 1.16.7).

## [0.14.3] - 2026-12-18

- Added GPT-6.3 Astra (`gpt-6.3-astra`): reasoning efforts `low, medium, high, xhigh, max`, 1,050,000-token context window, and builtin prices from models.dev (`8 / 40 / 0.4 / 10`, long context `16 / 60 / 0.8 / 20`).
- `gpt-6.3-astra` defaults to reasoning effort `xhigh` (`models` shows `default=xhigh`). A new session on this model without an explicit `--effort` / `reasoningEffort` uses `xhigh`, ahead of the profile `reasoningEffort` and global `defaultReasoningEffort`; an explicit effort still applies. Restored sessions keep their saved effort.
- OpenAI now defaults to `gpt-6.3-astra`: `DEFAULT_OPENAI_MODEL` is `gpt-6.3-astra`, and the built-in default profile's `allowedModels` (no config file, OpenAI provider) is only `gpt-6.3-astra`. Existing config files keep their own `defaultModel`, profile `model` and `allowedModels`. Older model metadata and prices remain for historical usage.
- Build: allow the rustls 0.23.48+ deprecation of the ring `default_provider` so the release clippy (`-D warnings`) passes after `cargo update`. The v0.14.2 tag failed that check and was not released.
- Dependencies: `cargo update` (clap 4.6.10, rmcp 3.16.0, tokio 1.54.2, rustls 0.23.49, serde 1.0.230, and others).

## [0.14.1] - 2026-11-17

- Fixed `ask` to forward `--model` (or `SUB_BOT_MODEL`) to the daemon for new sessions in both streaming and async mode. The daemon checks the profile's `allowedModels`; a disallowed model returns HTTP 400 and the CLI prints the server error. Resuming keeps the session model; `--effort` can still update the session. **Upgrade note:** unset `SUB_BOT_MODEL` or scope it to `serve` if new asks should use the daemon's defaults.
- Config-consuming commands now discover `~/.config/sub-bot/sub-bot.json` on macOS and Linux (or `$XDG_CONFIG_HOME/sub-bot/sub-bot.json` when absolute) after `--config` and `SUB_BOT_CONFIG`. They log the chosen source and report errors for broken files instead of falling back. Standalone `run` and `rpc` can use the same profiles, data and session directories as `serve`. **Upgrade note:** use `--no-config` to force the previous built-in profile. A file-backed `serve` uses the file's authentication policy; omitting `--config` no longer implies same-uid access.

## [0.14.0] - 2026-11-17

- Select an existing working directory when creating a session with `run --cwd`, `rpc --cwd`, the first stdio RPC `prompt.cwd`, or HTTP `cwd` (`session.cwd` or top-level `cwd` in `/v1/chat`). Relative CLI/RPC paths use the invocation directory; relative HTTP paths use the profile default.
- **Upgrade note:** existing configs retain their `workspaceRoots` defaults but now allow outside working directories unless restricted. Set `allowedWorkspaceRoots: []` to keep the previous roots-only policy, or list extra absolute roots. The policy controls directory selection, not filesystem access.
- Tools start from the selected `cwd`; project instructions load only up to the selected `sessionRoot`. Session history pins both paths and checks current policy and the saved boundary on restore. Legacy sessions save the derived pair on first successful restore. An explicit cwd on a bound session must match; HTTP returns 409 for a mismatch or a session that cannot be restored.
- `ask --cwd <dir>` sends `session.cwd` (relative paths resolved against the ask process directory).
- View the directory policy in `GET /v1/profiles` or offline via `sub-bot profiles [--json]`. Session views and lists, `run --json`, and RPC `get_state` report the bound pair. Logs report the policy decision and redact directory fields.

## [0.13.0] - 2026-11-17

- Usage estimates now use report-time OpenAI and Anthropic standard token rates from models.dev, with config overrides first and builtin prices as the offline baseline. The public feed request sends no provider credentials, model query, or usage records; estimates are not bills.
- Added `sub-bot pricing [PROVIDER/MODEL] [--refresh] [--json]` and `usage --refresh-prices`. `usage` refreshes stale pricing best-effort; `serve` refreshes in the background. A failed refresh keeps the last valid snapshot, even if stale. Set `pricing.source: "builtin"` to disable all live pricing I/O.
- Usage JSON and `GET /v1/usage` report `priceSource`, per-source request counts, and the live snapshot's `fetchedAt` / `cacheStatus`. Journal format, `pricing.models`, legacy price overrides, and `pricing.enabled: false` remain compatible.
- Added builtin prices, default allow-list entries, and 1,050,000-token context windows for GPT-6.2 Astra and Sol. The default OpenAI model remains GPT-6.1 Sol.
- Dependencies: clap 4.6.8, rmcp 3.11 (pulls in unicode-normalization), uuid 1.29.3, zeroize 1.9.2.

## [0.12.0] - 2026-11-16

Estimated usage cost that prices cached tokens separately from ordinary input, plus a cache hit rate. Still not a bill, and still no Admin key.

### Added
- Anthropic cache writes are stored split by TTL (`cacheWrite5m` / `cacheWrite1h` from `cache_creation.ephemeral_*_input_tokens`). Records that only have a combined `cacheWrite` are counted as 5-minute writes.
- OpenAI cached input is kept separate from uncached input. `prompt_tokens` / `input_tokens` already include cached tokens and cache writes, so those are not added again into `total`. Optional `cacheWrite30m` / `cacheWrite12h` when the API returns a TTL breakdown.
- Built-in official USD/MTok price table for the models in use, fetched 2026-11-16 from [Anthropic API pricing](https://platform.claude.com/docs/en/about-claude/pricing) and [OpenAI API pricing](https://developers.openai.com/api/docs/pricing). Includes long-context tiers listed on those pages (Haiku 5.5 over 100k tokens; GPT-6.1 Sol / GPT-6 Astra over 272k input tokens). Unknown models show `-`; rates are never invented.
- `sub-bot usage` and `GET /v1/usage` add a `cacheHit` column (`cacheRead / (uncached input + cacheRead + cacheWrite)`) and an `estCost` (USD) column, clearly labeled as an estimate (估测). `--json` includes `inputCost`, `outputCost`, `cacheReadCost`, and `cacheWriteCost`. Config `pricing.models` overrides the table; `pricing.enabled: false` hides cost columns.

### Changed
- The optional v0.11.0 `usageEstimate` block (default off, user-supplied prices) is replaced by the official table, which is on by default. `usageEstimate.pricesUsdPerMillion` is still accepted as an override; `usageEstimate.enabled` is ignored.

## [0.11.0] - 2026-11-16

Local usage statistics from the token counts providers already return. No Anthropic or OpenAI Admin key is required; this is not a billing report.

### Added
- Every LLM call that reports usage is appended to `<dataDir>/usage/YYYY-MM-DD.jsonl` (local calendar day): input, output, cache-read, cache-write, reasoning, and total tokens, plus timestamp, `provider/account`, model, profile, session id, caller (client name only), retry attempt, and flags for discarded retries and failed attempts. Compaction summaries and routing classifier calls are included. Attempts that report no usage are skipped (no invented zeros).
- The journal is append-only (0600 files, 0700 directory), process- and machine-safe (`O_APPEND` + `flock`), and independent of the `state/` lock so `run` / `ask` can record while `serve` is running. A torn last line is ignored; a corrupt complete line is skipped and the rest of the file is still counted.
- CLI: `sub-bot usage` (default `--today`; also `--month`, `--days N`, `--since` / `--until` as RFC 3339 or `YYYY-MM-DD`). `--by account|model|profile|session|day|caller` is combinable (repeated flags or commas). Optional filters `--account`, `--provider`, `--model`, `--profile`, `--session`, `--caller`. `--json` prints the same object as the HTTP API. Does not start a Hub or load provider secrets. An empty range exits 0 with zero totals.
- HTTP: `GET /v1/usage` with the same query parameters, behind the existing bearer-token auth (any valid client). No RPC method: stdio RPC is session-scoped and does not mirror this query API.
- Optional **estimated** cost (`usageEstimate.enabled`, default off) from a static `pricesUsdPerMillion` table keyed by `provider/model`. Labeled 估测 / estimate, never presented as a bill; the column is omitted when disabled or when a group has unpriced models.

### Changed
- Dependencies: `rand` 0.10.4, `mio` 1.2.5, `bumpalo` 3.20.4 (`cargo update`).

### Notes
- Account labels in reports are `provider/account` (for example `anthropic/work`, `anthropic/my`, `openai/default`).
- Retries that still returned usage are counted separately (`retried`) and do not replace the successful attempt.

## [0.10.6] - 2026-11-13

First release containing the long-stream robustness work. The `v0.10.5` tag exists but was never released: its release workflow stopped on a CI-only race in the test `restart_resumes_same_delivery_and_interrupts_running_task`, which now retries reopening the data directory while a concurrently forked test child still holds the lock file descriptor.

### Added
- **Configurable stream idle timeout**: `streamIdleTimeoutSecs` (seconds without any streamed byte before the connection is considered dead) accepts **1..=7200** (2 hours) and can be set globally, per provider (`providers.<id>.streamIdleTimeoutSecs`), per account (`providers.<id>.accounts.<name>.streamIdleTimeoutSecs`), per profile (`profiles.<name>.streamIdleTimeoutSecs`) and per request (`session.streamIdleTimeoutSecs` in `POST /v1/sessions` / `/v1/chat`). Precedence: request > profile > account > provider > global. Account/provider/global values are the provider instance default (failover accounts keep their own); profile/request values travel with every request (`Request.stream_idle_timeout`), including compaction summary and routing classifier calls. Out-of-range values: config load error naming the exact key path, HTTP 400, or a clap error — all `streamIdleTimeoutSecs must be between 1 and 7200 (2 hours)`.
- Per-request **`session.llmMaxRetries`** (0..=20; request > profile > global).
- CLI: `--stream-idle-timeout-secs N` and `--llm-max-retries N` on `run`, `ask` and `rpc` (new sessions; rejected together with `--resume` / `ask --session`); `serve --stream-idle-timeout-secs N` overrides the global config value.
- Both values are persisted with the session (like `maxTurns`), so resumed sessions keep them; the session view and `GET /v1/profiles` show the effective `streamIdleTimeoutSecs` and `llmMaxRetries`.
- **TCP keepalive** on LLM HTTP clients (`agent_ai::http::llm_client_builder`: first probe after 30s, every 10s, 5 probes). There are no HTTP/2 PINGs because TLS ALPN only offers http/1.1.
- `message_retry` events (and `AssistantEvent::Retry`) carry structured fields: `attempt` (1-based), `maxRetries`, `delayMs`, `kind` (`idle_timeout` | `stream_error` | `incomplete` | `headers_timeout` | `http_status` | `connect` | `overloaded` | `rate_limit` | `account_failover`), redacted `reason`, `discardedToolCalls`. The `llm_retry` issue details include them as well.
- Logging: WARN per retry (provider, model, attempt/max, kind, delay_ms, bytes received, seconds since the last byte, discarded_tool_calls), INFO when a retried call succeeds (attempts used), typed ERROR when retries are exhausted. Session creation warns when the profile `runTimeoutSecs` is shorter than the idle timeout and logs DEBUG when `chatTimeoutSecs` is.

### Changed
- Default `streamIdleTimeoutSecs` raised from 300 to **1800** seconds. `chatTimeoutSecs` stays 900.
- **Transient stream failures are retried even after tool-call events were streamed.** Tools only run after the final `Done`, so the partial message (text, thinking with its signature, tool-call deltas) is discarded and the call replayed; retries do not consume a turn and compaction runs once per model call. Only transient errors are retried (connect/request errors, body read errors, idle timeout, headers timeout, premature EOF, HTTP 408/429/5xx, Anthropic in-stream `overloaded_error` / `api_error`); other 4xx never are, and `probe-efforts` keeps 0 retries. Backoff: exponential with jitter, max 30s, `Retry-After` as a floor.
- `chatTimeoutSecs` (and request `timeoutSecs`) bounds the whole `/v1/chat` run, sync **and async**; callers running long coding tasks should pass `timeoutSecs` (no upper cap) — documented next to `streamIdleTimeoutSecs`.
- Headers-timeout classification uses a prefix match (the 120s headers timeout itself is unchanged).

### Dependencies
- `rmcp` requirement 3.8 → 3.10 (lockfile already current; `cargo update` found nothing newer, no incompatible upgrades available).

### Fixed
- No duplicated output after a retry: the non-streaming `/v1/chat` timeout response drops only the retried message's partial text (earlier messages of the run are kept); `sub-bot ask` text mode buffers per message when stdout is not a terminal and, on a terminal, breaks the line and notes on stderr that the partial output above is discarded.

## [0.10.4] - 2026-11-13

### Added
- **Turn budget controls (caller-only)**: the calling ("main") agent controls the per-run turn budget (`maxTurns` = model calls per run). There is no cap on the value or on extensions, and the model has no tool to extend its own turns.
  - Profile fields `onMaxTurns` (`stop` default | `ask` | `summarize`) and `maxTurnsAskTimeoutSecs` (default 600, >= 1); `maxTurns` is now validated `>= 1`.
  - Per-session / per-request `maxTurns`, `onMaxTurns`, `maxTurnsAskTimeoutSecs` in `POST /v1/sessions` and the `/v1/chat` `session` object (invalid ⇒ 400); persisted in the session file like `toolApproval`, so rehydrated sessions keep them.
  - Runtime adjustment: `POST /v1/sessions/{id}/turns` with exactly one of `{"maxTurns":N}`, `{"addTurns":N}` (may be negative, result clamped to >= 1) or `{"stop":true}` (409 when nothing is paused); response `{sessionId, maxTurns, previous, turnsUsed, running, paused}`; 400 invalid body, 404 unknown session / other owner. `PATCH /v1/sessions/{id}` also accepts `maxTurns`. The limit is read before every model call, so changes apply to the running run and to later runs; lowering it below the turns already used stops the run at the next check.
  - On reaching the limit: `stop` ends the run (`max_turns`); `summarize` injects a `[sub-bot]` user message and makes one tool-less call (still `max_turns`); `ask` pauses before the model call until the caller raises the limit (continue), sends `stop`, aborts (abort / delete / run timeout), or `maxTurnsAskTimeoutSecs` expires (stop). The session view and `get_state` show `maxTurns` and `turnBudget` (`paused`, `pause`, `lastRun`, …); paused tasks stay `running`.
  - Events `turn_budget_low` (once per run at ceil(0.8·maxTurns), re-armed after a change), `turn_budget_exhausted {turnsUsed, maxTurns, action, timeoutSecs?, expiresAt?}`, `turn_budget_changed {maxTurns, previous, turnsUsed, by}`, `turn_budget_resolved {decision, maxTurns, waitMs}`, with INFO logs (`session_id`, structured fields).
  - Webhooks: new `webhookEvents` value `turn_budget` (included in `all`) delivering `task.turn_budget_low` and `task.turn_budget_exhausted` (`data` adds `taskId`, `sessionId`, `turnsUrl`).
  - Final results (`/v1/chat` sync and async, `run --json`, `ask --json` `session_state`, `ask --async`) always carry `sessionId`, `turnsUsed`, `maxTurns`; when stopped by the limit also `stopReason: "max_turns"` and `canContinue: true`, and the error reads `max_turns reached (N/M turns used); continue by sending another prompt with sessionId <id>`.
  - RPC command `set_max_turns` (`maxTurns` | `addTurns` | `stop`).
  - CLI: `--max-turns N` / `--on-max-turns stop|ask|summarize` on `run`, `ask` and `rpc` (`ask --session` / `run --resume` apply `--max-turns` to the existing session); `ask --auto-extend-turns N`; new `sub-bot turns <sessionId> (--set N | --add N | --stop)` with ask's connection options, printing the JSON response. Text mode prints `max_turns reached (N/M). Continue: …` on stderr and keeps the non-zero exit code.

### Changed
- Default `maxTurns` raised from 50 (profiles) / 30 (built-in fallback config) to **150**.
- `max_turns` issue reporting is unchanged.

### Dependencies
- `reqwest` 0.12 → **0.13** for the whole workspace (one reqwest version; the `reqwest13` alias used by the MCP client is gone). TLS stays rustls + ring + webpki-roots (no aws-lc, no OpenSSL): reqwest is built with `rustls-no-provider` and every client is created through the new shared `agent_ai::http::client_builder()` (preconfigured ring TLS, HTTP/1.1 ALPN).
- `rand` 0.8 → **0.10**, `sha2` 0.10 → **0.11**, `hmac` 0.12 → **0.13**, `directories` 5 → **6**; `rmcp` 3.8 → 3.10 and other semver-compatible updates via `cargo update`.
- Token SHA-256 values and webhook HMAC signatures are unchanged (covered by tests). Duplicate crates removed: reqwest 0.12, rand 0.8 / rand_core 0.6, sha2/digest 0.10 and related. No new license types.

## [0.10.3] - 2026-11-03

### Fixed
- **macOS Keychain items asked for authorization after every `brew upgrade`**: `sub-bot keys set` created items through Security.framework (`SecItemAdd`) from the sub-bot binary itself. The Homebrew binary is ad-hoc/linker-signed, so the item ACL trusted only that binary's `cdhash` (and the partition list was `cdhash:<hash>`); every upgrade changed the cdhash, so the new binary triggered an authorization dialog on first read — or, under launchd with nobody to click it, timed out (`no answer from macOS Keychain within 30s …`) and the service sat in a restart loop. Trusting a stable path (`/opt/homebrew/bin/sub-bot`) does not help because both checks are cdhash-based. Keychain items are now read, written and deleted through Apple's `/usr/bin/security` (same approach as `gh` / go-keyring): items created by `security add-generic-password` carry the ACL `identifier "com.apple.security" and anchor apple` with partition `apple-tool:`, and `security find-generic-password -w` reads them without any prompt regardless of which sub-bot build spawns it. `keys set` deletes an existing item first (an in-place update would keep the legacy ACL), then re-adds and verifies by reading back. The secret never appears in a command line: the add goes through `security -i` on stdin as `-X <hex>` (visible in `ps` only as `security -i`); service/account names used for writing are restricted to `[A-Za-z0-9._/@:-]`. Exit codes of the tool are mapped to the same errors as before (`44` → not found, `36` → interaction not allowed, `51` / `128` → denied); the tool's stdout never enters errors or logs. `keys list` still uses a Security.framework attribute search (no data read, no prompt). **One-time migration needed** for items saved by sub-bot <= 0.10.2 — see `keys reauth`.

### Added
- **`sub-bot keys reauth`** (macOS): migrates Keychain items created by older sub-bot versions (ACL tied to an old binary) to the `/usr/bin/security`-owned form, so later upgrades need nothing. Targets: managed items under service `sub-bot` (or `--service`) plus `apiKeyKeychain` entries of `--config`, filtered by `--provider` / `--account`, deduplicated. Each item is read once (a legacy item shows one dialog — click "Always Allow" / enter the login password; the usual `keychainTimeoutSecs` timeout and waiting hint apply), deleted, re-added and read back. Reports `migrated` / `not found` / `FAILED: <reason>` per item; non-zero exit if any failed. `--from-env` takes the key from `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` (named accounts: their `apiKeyEnv`) instead of reading the old item — zero dialogs. `--dry-run` lists the targets without reading or changing anything; `--json` outputs an array like `keys list`. On Linux it prints that Keychain is macOS-only and exits 0. Output and logs never contain the key.
- New `KeychainError::Tool` (`keychain tool failed (service=…, account=…): <reason>`) for `/usr/bin/security` not being runnable, a name that cannot be written safely, or an add that reported success but does not read back.

### Changed
- Keychain error and hint texts now point to `sub-bot keys reauth` (one-time migration) instead of re-running `keys set` after every upgrade; the `keychain error <code>` text may now carry the exit status of `/usr/bin/security` (= OSStatus & 0xff) for read/write/delete, and the OSStatus for attribute searches.

### Tests
- `strip_thinking_keeps_text_and_tool_calls_and_drops_emptied_messages` no longer fails intermittently (expected messages are cloned from the inputs instead of being rebuilt with a fresh timestamp).

### Docs
- README: Keychain section rewritten — since 0.10.3 upgrades need no action; one-time `keys reauth` (or `keys reauth --from-env` / `keys set`) after upgrading from <= 0.10.2, then `launchctl kickstart -k gui/$(id -u)/com.dickwu.sub-bot`; the trade-off (any process running as the same user can read the item with `security find-generic-password -w` without a prompt, comparable to a 0600 `apiKeyFile`) and how to opt out of it.

## [0.10.2] - 2026-11-03

### Fixed
- **One HTTP request reported as two issues**: an unauthenticated request (401) wrote the same issue id twice to `issues.log` — first `count: 1`, a few ms later `count: 2` — and a dedup summary was delivered at the end of the window. The `auth` middleware's WARN `unauthorized request …` and the per-request access log WARN `request finished status=401` both became `log_warn` issues from `sub_bot::http` with the same dedup key, so the access log was counted as a repeat of the auth failure (any other 4xx in the same window was folded in too). The access log no longer acts as an issue source on its own: 4xx `request finished` lines are marked `issue = "none"` (client errors; the caller already gets the reason, and the cases that matter — 401, 409 session rehydration failure, 429 `session_limit` — have their own issue), and 5xx lines are marked `issue = "fallback"`: they are reported only when nothing more specific was reported for that request (e.g. `session rehydration failed`, `session purge failed`, `list models failed`, a typed `run_timeout` on 504). One 401 now yields exactly one issue with `count: 1` and no summary.
- **MCP tool call timeout reported twice**: the `MCP tool call timed out` WARN became a `log_warn` issue in addition to the session's `tool_timeout` issue for the same failure; it is now a typed (diagnostic-only) log line.
- **Issue redaction masked plain words**: the `Bearer <value>` pattern matched ordinary text, turning `unauthorized request (missing or unknown bearer token)` into `… missing or unknown [redacted]`. `Bearer` values are now masked only when they look like a credential (>= 8 chars containing a digit or symbol such as `-._~+/=`, or >= 20 chars), so phrases like `bearer token`, `api key`, `token expired`, `Authorization header missing` stay readable. Still masked: `Authorization: Bearer …` (also `Basic` / `Token` schemes), `Bearer sk-…`, JWTs, `sk-…`, GitHub tokens (`ghp_` / `gho_` / `ghu_` / `ghs_` / `ghr_` / `github_pat_`; arbitrary `gh*_` identifiers no longer), `api_key|api key|token|secret|password|authorization = <value>` assignments including JSON (`"api_key":"…"`), and configured secret values.

### Docs
- README (Keychain / LaunchAgent): what to do after `brew upgrade` (re-authorize with `keys check` in a GUI terminal, then `launchctl kickstart -k`), why skipping it leaves the service in a restart loop, and a sample `com.dickwu.sub-bot` LaunchAgent plist.

## [0.10.1] - 2026-11-03

### Fixed
- **Context compaction broke Anthropic extended-thinking sessions**: after a compaction every following Anthropic call failed with HTTP 400 `Invalid signature in thinking block … bound to a different conversation`, because the kept assistant messages still carried signed `thinking` blocks whose signature is bound to the (now rewritten) preceding conversation. The session stayed broken, including after a restart. Kept messages created before a compaction now have their `thinking` / `redacted_thinking` blocks removed from the context sent to the model — for live auto compaction, manual compaction (HTTP / RPC / CLI) and when the context is rebuilt from the JSONL on resume. Text, tool calls and tool_use / tool_result pairing are unchanged; an assistant message left with no content is dropped (it has no tool calls). Messages produced after a compaction keep their thinking until a later compaction keeps them. The JSONL still stores the original messages, so sessions already broken by 0.10.0 heal when rehydrated with 0.10.1.

## [0.10.0] - 2026-11-03

### Added
- **Built-in `grep` / `find` tools** backed by ripgrep's library crates (`grep-searcher`, `grep-regex`, `grep-matcher`, `ignore`, `globset`) embedded in the binary — no `rg` install needed. ripgrep-like semantics: smart-case, fixed strings, multiline, context lines, binary-file skipping, max-count, glob / type filters, `.gitignore` aware. Included in the `default`, `readonly` and `no-shell` presets.
- **Session persistence & resume**: sessions are saved under `<dataDir>/sessions` by default (`sessionDir`, `persistSessions`, `--no-persist-sessions`). Resume after restart via `run --resume`, `rpc --resume`, `ask --resume`, or simply by using the session id over HTTP. `GET /v1/sessions?limit=`, `DELETE /v1/sessions/{id}?purge=true`.
- **Context compaction**: automatic (`compaction.thresholdPct`, `keepRecentTokens`, `model`, `maxSummaryTokens`, per-profile `contextWindow`) and manual (`POST /v1/sessions/{id}/compact`, RPC `compact`); `compaction` events and `compaction_failed` issues.
- **Tool approval**: per-profile `toolApproval` policy (`allow` / `ask` / `deny`, globs, timeout + `onTimeout`). `approval_required` / `approval_resolved` events, `GET/POST /v1/sessions/{id}/approvals[/{callId}]`, RPC `approve`, `approval_required` webhook event, interactive TTY prompt plus `--auto-approve` / `--auto-deny` for `ask` / `run`.
- **MCP client** (official `rmcp` SDK): stdio and streamable HTTP servers via global / per-profile `mcpServers`; tools exposed as `mcp__<server>__<tool>`; crash detection with restart backoff; `tools/list_changed` refresh; `GET /v1/mcp`, `sub-bot mcp list`; MCP tools go through `toolApproval`.
- Licensed under **MIT OR Apache-2.0** (`LICENSE-MIT`, `LICENSE-APACHE`); `THIRD-PARTY-NOTICES.md` carries ripgrep's MIT/Unlicense attribution. Release archives now include these files and this changelog.

### Fixed
- `session_run` tracing span no longer records `reasoning_effort` twice (the requested value is `requested_reasoning_effort`).
- Session listing sort key now equals the returned `updatedAt` for disk-only sessions.
