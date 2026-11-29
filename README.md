# matarunner

The Station runner of Matara. One matarunner process runs one Work Item as its Station Worker: it installs its Station's Skills, reads the Work Item from the Floor's [floor-services](https://github.com/arig-si/matara-floor-services), starts the harness its profile names, and drives that harness as an [ACP](https://agentclientprotocol.com) agent, with matarunner as the ACP client. Apart from its own readiness endpoint (`MATARUNNER_LISTEN`) it only makes outbound connections, and it knows nothing about where it runs.

Station, Work Item and Floor are defined in the [Concepts](https://github.com/arig-si/matara#concepts) section of Matara's README. In the local Docker install the model proxy is the component the runners send model requests to, so runner containers hold no model credentials of their own.

## What it does

Setup, which needs only the Station (`MATARUNNER_STATION_ID`) and its Revision, not the Work Item, so that it can run while a snapshot of the runner is taken and be shared by every runner made from it:

1. `GET /stations/{station_id}/setup` on floor-services: the Station's Skills (`name`, `sha256`, `size`) and its Revision's `load_on_start`.
2. For each Skill, `GET /stations/{station_id}/skills/{name}/archive`, refused unless its content hashes to the Skill's sha256, then checked as Matara checks an upload (a valid tar.gz with a regular file `SKILL.md` at its top; only files, directories, symlinks and hard links whose paths and targets are relative, stay inside the folder and do not go through a symlink; no path twice; at most 1,000 entries and 32 MiB once decompressed, counted as read). It is unpacked into `<MATARUNNER_HOME>/skills/<name>`, keeping file modes without the setuid, setgid and sticky bits. A Skill that fails stops the runner with the reason before it is ready.
3. Ready: `GET /readyz` on `MATARUNNER_LISTEN` answers `200 {"phase": "waiting_for_work_item"}`, and `503` with the phase (`preparing`, `working`) before and after. The Work Item is `MATARUNNER_WORK_ITEM_ID`, or else is given by `POST /work_item {"id"}` (`202`; `409` when not waiting or already given).

Then, for the Work Item:

1. `GET /work_items/{id}/agent` on floor-services: the Station (name, title, job, prompt), the Work Item (title, request, acceptance check, state, pending inbox count, rounds of push back and the round it is at), its input Attachments (label, size, sha256, URL; a URL that is a path alone is joined onto `FLOOR_SERVICES_URL`, so the prompt holds a fetchable URL), its resolved profile (harness, model, effort) and the Stations it sends to with their jobs and profiles.
   It must be supplied by the Station the runner was set up for.
2. Reads the profile's `harness_settings` through the adapter of its harness, which refuses what it does not know, then starts the harness and initializes it over ACP.
3. Opens a session with:
   - a system prompt built from the Station's title, job and prompt and the Stations it sends to, with a paragraph on how handoff works, appended to the harness's own (`systemPrompt` on `session/new`);
   - the work item tools as one MCP server named `matara`;
   - the profile's model and effort, set through the session's config options of category `model` and `thought_level`.
4. Reads the Work Item once more: if it is Accepted or Cancelled, exits 0 without a turn.
5. Sends the first turn, first telling the agent to load the Skills of `load_on_start` the Station has ("You MUST load these skills now, before anything else: …"); a name it does not have is skipped with a warning. In In Handoff it is a handoff message: the item's title, request and acceptance check, and that the Station Worker reviews it and then commits to it with `commit_work_item`, stating its understanding, or pushes back with `push_back`, giving its reasons, with the rounds of push back it has left, and that it does not do the work before it commits: once it has committed, the item is in work and it does the work in the same turn. In any other state it is the Work Item's request, as it is. When the item has input Attachments, both turns list them after that (label, size, sha256 and URL, to be fetched from floor-services), and the handoff message says plainly that a Station further down sees an input only if the Station attaches the same File to the child item it creates, so inputs are passed on by intent, through the `attachments` argument of `create_work_item` (a File by its `file_sha256`, a link by its `url`).
6. After each turn, sends the turn's part of the transcript (see [Transcript](#transcript)) in the background, files the turn's spend through `POST /work_items/{id}/usage` (`{cost_usd, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, estimate, model}`, `model` being the profile's), then reads the Work Item again:
   - Accepted: exits 0, even with something unread, since an accepted item takes no more work;
   - Cancelled: exits 0 the same way, with its own log line ("Cancelled; stopping"): Matara cancels an item with everything below it, so nothing more is asked of it;
   - something pending in the inbox: one new short turn saying so;
   - Pushed Back and In Review: wait like any other state, so that the customer's reply or a rejection resumes the same session;
   - otherwise: first says it is waiting, `POST /work_items/{id}/parked` (no body; "parked"), then waits on `GET /work_items/{id}/wake` (SSE) for an `inbox` event, a `state` event whose state differs from the last one known, an `accepted` event once the item is accepted, or a `cancelled` event once it is cancelled, then reads the Work Item again. A wake during a turn is not queued: the pending count is read when the turn ends. If no wake comes within `MATARUNNER_POLL_SECONDS`, it reads the Work Item again anyway.

   Each time the runner goes to wait, that is after a turn that ended with nothing pending and after each wake or poll that led to no turn, it makes the `parked` call; never during a turn. floor-services keeps the mark until the item's next `/agent`, `/mcp` or `/usage` call (the runner's own read of the Work Item is one), and whoever suspends idle runners reads it. A call that fails is logged and the runner waits all the same. Keep `MATARUNNER_POLL_SECONDS` well above the time after which a parked runner is suspended: each poll that finds nothing starts the mark over.

   A `cancelled` event that arrives during a turn does not wait for the turn to end: the runner sends `session/cancel` to the harness, reads the turn's end (a harness that has not ended it after 30 seconds is given up on), files the turn's spend as the last Spend Report (Matara accepts a Spend Report on a cancelled item), and exits 0 as above. The turn's tool calls that are still in flight come back as refusals; nothing is retried.
7. A turn the harness fails (it answers the prompt with an error) is sent again in the same session, so nothing of the session is lost: the same prompt when the failed turn showed nothing of the agent's, else a short one, "Your last turn ended with an error: <first line>. Continue from where you stopped; do not repeat actions already done.", so that what ran before the error is not done twice; the failed turn's transcript and Spend Report go as for any turn first. Each decision is a `retry` line in the transcript.
   - A model limit or overload (the error says `429` or `529` standing on their own, not inside an id, `rate limit`, `overloaded`, `usage limit` or `too many requests`) is a wait on the model account, not a failure of the work: the runner reports `waiting` on `model_account` until the reset (see [Session reports](#session-reports)). The turn is sent again a second after the reset the error states (`reset after 50m47s`, `resets in 30 seconds`, `retry after 120`, ...), or else after 1 minute, doubled each time, at most 30 minutes. It waits by the wall clock, which goes on while the actor is suspended: the time is read again at each wake (a resume is one) and at least each poll, and the turn goes at once when it is up; a wake before then reports `waiting` again and sends nothing. It reads the Work Item when it starts to wait and after a wake that is not yet due, and stops as above when it is accepted or cancelled. Something new in the inbox does not end the wait: the turn sent again takes it in. At most `MATARUNNER_LIMIT_RETRIES` such retries of one turn. A stated reset is waited out however long it is, up to 8 days, with no cap of its own; a longer or unreadable one counts as none; a guessed wait gives up past `MATARUNNER_LIMIT_WAIT_SECONDS` from the turn's first failure. Until the component that runs the Floor's Stations suspends runners that wait on the model account, such a runner is awake for the whole wait and holds a worker slot all that time, however long the reset is. A read of the Work Item that fails during the wait is logged and tried again at the next poll or wake; it does not end the wait.
   - Any other failure is reported `retrying` (try n of `MATARUNNER_TURN_RETRIES`, until when) and sent again after `MATARUNNER_RETRY_SECONDS`, doubled each time, at most 5 minutes; the runner stays awake.
   - A turn that ends without an error starts the count over.
8. Gives up and exits non-zero, with the reason logged, when the retries of a turn are spent, or when the harness exits or disconnects. It first reports `gave_up` with the reason and waits for it to be taken, at most 15 seconds from that report, in which time it also sends what is left of the transcript and the harness closes. Once the session is over, a harness that has not closed the connection within 10 seconds is left behind.

Before it exits, for any reason but a crash, it sends what is left of the transcript, waiting at most 5 seconds.

## Heartbeat

From the moment it has its Work Item until it exits, the runner tells Matara it is alive: every `MATARUNNER_HEARTBEAT_SECONDS` (5 by default) it sends `POST /work_items/{id}/heartbeat` to floor-services, which gathers its runners' beats and passes them on to Matara in its own heartbeat. With `MATARUNNER_WORK_ITEM_ID` set, that starts before the Skills are prepared. The body is `{"run": n}`, the latest `actual.run` the runner has read from `/agent`, or `{}` before it has read one; a newly learned run goes out at once. Beats go in the background and hold up nothing. Each waits at most 5 seconds; one that fails is logged (a warning once per run of failures, an info line when one is taken again), and the next goes at its time, with no catch-up. A suspended actor beats no more; on its wake it beats at once and goes on. Matara alone judges a runner that went silent; neither the runner nor floor-services does.

The runner also holds the item's wake stream (`GET /work_items/{id}/wake`) open over the same span, to hear its wakes: a stream that ends, fails, or carries nothing for 30 seconds (floor-services sends a keep-alive every 5 seconds) is opened again after 250 ms, backing off to at most 10 seconds while floor-services cannot be reached, and an actor resumed after a suspend opens it again first thing on its wake.

## Session reports

The runner owns its session and reports each change of it to Matara ([ADR-0023](https://github.com/arig-si/matara/blob/main/docs/adr/0023-session-actuals.md)), through `POST /work_items/{id}/session` on floor-services, whose body is Matara's `PUT /work_items/{id}/session`: `{status, waiting_for, until, reason, retry, retries, turn, run}`, with only the fields Matara allows for the status. `run` is `actual.run` of `/agent`, the run the component that runs the Station gave the actor on its last start or wake; it is left out while `/agent` shows none.

| When | Report |
|---|---|
| Before each prompt | `working {turn}` |
| A turn ended with nothing pending (where it calls `parked`) | `idle` |
| A turn refused by a model limit | `waiting {waiting_for: model_account, until, reason, turn}`, `reason` the error's first line |
| Any other failed turn | `retrying {until, reason, retry, retries, turn}` |
| Retries spent, or the harness lost | `gave_up {reason, turn}` |
| Each resume handshake, and each wake that led to no turn | the current status again, with the `run` just read |

A poll that finds nothing reports nothing new. Accepted or cancelled: the runner exits 0 without a report. Reports go in the background and never hold up a turn; the newest status replaces one not sent yet. A report that cannot be sent, or that floor-services answers with 502 or another failure, is sent again after 1 second, doubling to at most 30 (a newer status goes at once and starts again at 1 second); each try waits up to 40 seconds for its answer, longer than floor-services waits on Matara, so a report sent again never overtakes one still in flight. A 409 (the run moved on since the runner read it) makes the runner read `/agent` again and report again with the new `run`; it does not drop the report, unless five such answers in a row come while `/agent` shows the same run: then it logs an error and drops that one (a newer status still goes out). A 404 is a floor-services without the route: logged once, and the runner goes on as before. A report refused otherwise (400, 422) is logged and dropped. The `parked` call stays as well, for components that still read it.

## Transcript

The runner keeps everything of the session it sees over ACP, for every harness, as JSON lines in `<MATARUNNER_HOME>/transcripts/<work item id>.jsonl`. Each line is `{at, turn, session, kind, ...}`, `at` an RFC 3339 UTC time, `turn` counting from 1 and going on from the last line of the file when a runner is started again on the same disk (a turn sent again after a failure is a turn of its own), `session` the ACP session id:

- `kind: "prompt"`, `prompt`: the content blocks the runner sent to start the turn (the system prompt too, for a harness that takes it in the first turn);
- `kind: "update"`, `update`: a `SessionUpdate` as ACP writes it (`sessionUpdate` is `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`, `usage_update`, ...), in the order it came;
- `kind: "turn_end"`, `end`: `{stop_reason, usage}` or `{error, usage}`, `usage` as filed to `/usage`;
- `kind: "retry"`, `retry`: after a turn that ended with an error, `{cause, retry, of, wait_seconds, retry_at, error}` when it is sent again, or `{cause, gave_up: true, why, error}` when the runner gives up; `cause` is `model_limit` or `failure`, `error` the error's first line.

A string in a tool call's `content`, `rawInput` or `rawOutput` longer than 32 KiB is cut there, and any other string longer than 128 KiB, ending with `…[matarunner cut <n> of <total> bytes]`; a line still longer than 256 KiB keeps only `{sessionUpdate, cut}`. The runner adds nothing of its own environment.

At the end of each turn the runner sends the lines floor-services does not have yet to `POST /work_items/{id}/transcript?turn=<n>&attempt=<a>&file=<id>&from=<offset>` (`application/x-ndjson`, parts of at most 512 KiB, and at most 800,000 bytes once JSON-escaped, ending at a line end), in the background and one upload at a time. `attempt` is the Work Item's attempt the runner runs for; `file` is a random uuid the runner keeps in `.jsonl.id` and `from` the byte offset of the part in the file, so that floor-services and Matara keep a part sent twice once. Writing the file and sending it happen off the turn (in memory first, then on a blocking thread), so a turn is never slowed by either and a crash or a suspend loses at most the turn in flight. An upload that fails with a 5xx, a timeout or a connection error is logged, and its lines go with the next one, the part that was not answered exactly as it was; one refused for good (400, 404, 413, 422) is logged and skipped. It never fails or holds up a turn. How much floor-services has (and the part to send again) is kept next to the file (`.jsonl.uploaded`, written through a rename), so a runner started again on the same disk sends the rest; a file that ends in half a line is cut to its last whole line when it is opened.

## Harnesses

| Harness | Reached by | Work item tools | System prompt | Spend |
|---|---|---|---|---|
| `claude-code` | spawns `claude-agent-acp` (npm `@agentclientprotocol/claude-agent-acp`) over stdio | MCP over HTTP, floor-services' `/work_items/{id}/mcp` | `systemPrompt`, required | the difference of the cumulative USD in `usage_update.cost` |
| `codex` | spawns `codex-acp` (npm `@agentclientprotocol/codex-acp`) over stdio, with the model proxy as its model provider | MCP over HTTP, floor-services' `/work_items/{id}/mcp` | `systemPrompt`, required | the turn's tokens (`usage` on the prompt response) priced from `MATARUNNER_CODEX_PRICES`, reported as an estimate |
| `remote-acp` | dials an ACP agent over ACP's Streamable HTTP or WebSocket transport, presenting a secret as `Authorization: Bearer` | MCP over ACP (`mcp/message`), relayed by matarunner to floor-services; the agent must declare `mcpCapabilities.acp` | `systemPrompt` when the agent declares it, else the first block of the first turn | whatever the agent reports: cumulative cost in `usage_update`, tokens on the prompt response; $0 when it reports nothing |

`harness_settings` by harness:

- `claude_code` (also `claude-code`): `{settings_json, subagents}`. `settings_json` (default `{}`) is written to `$CLAUDE_CONFIG_DIR/settings.json`, Claude Code's user settings, with `CLAUDE_CONFIG_DIR` set to `<MATARUNNER_HOME>/claude`; it may not set `apiKeyHelper` or an `env` entry for `ANTHROPIC_*` or `CLAUDE_CONFIG_DIR`. `subagents: false` (default `true`) passes `disallowedTools: ["Agent", "Task"]` in `_meta.claudeCode.options` of `session/new`. The Station's Skills are `$CLAUDE_CONFIG_DIR/skills`, a symlink to `<MATARUNNER_HOME>/skills`.
- `codex`: `fast` (boolean, default false) runs the model's fast variant (codex-acp's `fast-mode` option set to `on`; about 1.5x speed). The session fails if codex-acp offers no fast mode for the model. Its turns are priced from the `<model>:fast` entry of the price table (twice the model's price). `remote-acp`: `{}` only. Codex reads the Station's Skills from `$CODEX_HOME/skills`, a symlink to `<MATARUNNER_HOME>/skills`; `remote-acp` does not read them, so the runner warns when the Station has some, and skips every name of `load_on_start`.

Each harness is a small adapter in `src/harness/`: how to reach it, which credentials it gets, whether it authenticates, how it takes the tools and the system prompt, and how its spend is counted. The runner in `src/runner.rs` only reads those choices.

Permission requests from a harness are approved (allow always, else allow once): a Station Worker runs unattended. Claude Code's session `mode` is set to `default`, so its tool permissions come to matarunner as permission requests instead of being decided by its own classifier.

## Configuration

All configuration comes from environment variables. Credentials are read once at start and removed from matarunner's environment, with any `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY`, `CODEX_API_KEY` and `MODEL_PROXY_KEY` it inherited; each harness process gets only its own.

The harnesses never hold a subscription or API key, only the model proxy's:

- Claude Code gets `ANTHROPIC_BASE_URL` set to the proxy URL and `ANTHROPIC_AUTH_TOKEN` set to the proxy key.
- Codex gets its own `CODEX_HOME` in the temporary directory, whose `config.toml` sets `model_provider = "matara"` and `[model_providers.matara]` with `base_url = "<proxy URL>/v1"`, `env_key = "MODEL_PROXY_KEY"` and `wire_api = "responses"`, and the proxy key as `MODEL_PROXY_KEY`. Codex runs commands without asking and without its own sandbox (`approval_policy = "never"`, `sandbox_mode = "danger-full-access"`, and the codex-acp mode `agent-full-access`): the container is the sandbox.

| Variable | Required | Meaning |
|---|---|---|
| `MATARUNNER_FLOOR_SERVICES_URL` | yes | Base URL of the Floor's floor-services, like `http://floor-services.<namespace>.svc` |
| `MATARUNNER_STATION_ID` | yes | The Station whose Skills the runner installs and whose Work Item it runs |
| `MATARUNNER_WORK_ITEM_ID` | this or `MATARUNNER_LISTEN` | The Work Item to run; without it the runner waits for `POST /work_item` |
| `MATARUNNER_LISTEN` | this or `MATARUNNER_WORK_ITEM_ID` | Where to serve `/readyz` and `/work_item`, like `0.0.0.0:8080` |
| `MATARUNNER_HOME` | no | The runner's own folder, emptied of Skills at start: `skills/` and Claude Code's `claude/`; `$HOME/.matarunner` by default |
| `MATARUNNER_WORKDIR` | no | Absolute working directory of the session; the current directory by default |
| `MATARUNNER_MODEL_PROXY_URL` | for `claude-code` and `codex` | Base URL of the model proxy the harness calls its models through |
| `MATARUNNER_MODEL_PROXY_KEY` | for `claude-code` and `codex` | The key the harness presents to the model proxy |
| `MATARUNNER_CLAUDE_CODE_COMMAND` | no | The Claude Code ACP adapter command, `claude-agent-acp` by default |
| `MATARUNNER_CODEX_COMMAND` | no | The Codex ACP adapter command, `codex-acp` by default |
| `MATARUNNER_CODEX_PRICES` | no | JSON object from model to `{"input", "cached_input", "cache_write", "output"}` in USD per million tokens; `cached_input` and `cache_write` default to `input`. A model without a price is reported at $0. Unset, the table in `src/codex-prices.json` is built in; a set value replaces it whole |
| `MATARUNNER_REMOTE_ACP_URL` | for `remote-acp` | The remote agent's endpoint: `http(s)://` for Streamable HTTP, `ws(s)://` for WebSocket; `/acp` is appended unless the path ends with it |
| `MATARUNNER_REMOTE_ACP_SECRET` | for `remote-acp` | Sent to the remote agent as `Authorization: Bearer <secret>` |
| `MATARUNNER_POLL_SECONDS` | no | While waiting, how often to read the Work Item again when no wake comes, in seconds; 60 by default |
| `MATARUNNER_HEARTBEAT_SECONDS` | no | How often the runner tells Matara it is alive, in whole seconds, at least 1; 5 by default |
| `MATARUNNER_TURN_RETRIES` | no | How many times a turn that failed for anything but a model limit is sent again; 2 by default |
| `MATARUNNER_RETRY_SECONDS` | no | The wait before the first of those, doubled for each one after (at most 5 minutes); 15 by default |
| `MATARUNNER_LIMIT_RETRIES` | no | How many times a turn refused by a model limit or overload is sent again; 10 by default |
| `MATARUNNER_LIMIT_WAIT_SECONDS` | no | How long one turn may wait on model limits that state no reset, in all, from its first failure; 21600 (6 hours) by default |
| `MATARUNNER_LOG` | no | Log filter, `info,agent_client_protocol=warn` by default |
| `MATARUNNER_LOG_FORMAT` | no | `text` (default) or `json`; logs go to stderr |

Example price table:

```json
{"gpt-6.2-sol": {"input": 2, "cached_input": 0.1, "cache_write": 2.5, "output": 10}}
```

## Images

`docker build --target image` builds the one matarunner image: matarunner and both ACP adapters, `claude-agent-acp` and `codex-acp`. The harness is not a property of the image: the runner starts the one the Work Item's profile names (`claude-code` or `codex`), as the command from `PATH` (`MATARUNNER_CLAUDE_CODE_COMMAND` and `MATARUNNER_CODEX_COMMAND` override them). `remote-acp` needs no adapter and works as well. An image has to provide at least the harnesses of the profiles in use.

The image runs as `matarunner` (uid 1000, home `/home/matarunner`) on Debian trixie-slim, with the tools agents reach for: git, jq, ripgrep, fd, ffmpeg, curl, sqlite3 and a C toolchain. mise installs Node 26 (and 24), Python, Rust and uv, with defaults in `/etc/mise/config.toml`. A project's own `mise.toml` or `.tool-versions` under `/work` picks other versions, which mise installs on first use. Each adapter runs on the default Node by its full path, so a project's Node version never decides what runs the adapter. Also in the image, all in system paths so the `/work` and runner-home volumes cannot hide them: a headless Chromium (Playwright's `chromium-headless-shell` and its system libraries) in `/opt/pw` (`PLAYWRIGHT_BROWSERS_PATH`), with Playwright for Node (`require('playwright')` through `NODE_PATH`) and for Python (the default python's packages). `playwright` on PATH is the Python CLI (a mise shim) and `playwright-node` the Node one; `/usr/bin/python3`; and a neutral git identity, `Matara Agent <agent@matara.invalid>`, in `/etc/gitconfig`, which a Floor overrides with `git config`, `GIT_AUTHOR_*`/`GIT_COMMITTER_*` or a repository's own settings. mise trusts the project files under `/work`, `/tmp` and the home directory (`MISE_TRUSTED_CONFIG_PATHS`).

## Development

```
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build --locked
cargo test --locked
```

`tests/acceptance.rs` runs the real matarunner binary over `remote-acp` against the test driver and a fake floor-services (its `/agent`, `/wake`, `/usage`, `/parked`, `/transcript`, `/session` (recording each report in order, answering 409 for a stale `run`, and 404 or 502 when told to), `/heartbeat` (recording each beat, failing when told to), `/stations/{id}/setup` and Skill archives, and an rmcp MCP endpoint with the work item and handoff tools). `tests/setup.rs` covers setup, readiness and refused archives, and runs the `claude_code` adapter with the test driver spawned over stdio in place of Claude Code's ACP adapter.

### Test driver

`test-driver/` is a scripted ACP agent served over ACP's HTTP transport. It is test support and is not in the images. It acts as a Station from ordinary code: on each turn it calls `work_item` and `inbox`. Its request is the first turn's text, read for these lines:

- In In Handoff: when its request has a `push_back:` line and it has not pushed back yet (in this session, or as its inbox shows an amendment), it pushes back with that line as its reasons and ends its turn; otherwise it commits with its `understanding:` line, or `ok`, and reads its item again.
- When its inbox shows that the item it created was pushed back, it calls `amend_work_item` with its `reply:` line, or `keep it as it is`, and its `amend_request:` line as the new request when it has one.
- In In Work only: when its inbox holds the result of the item it created it accepts it and returns; otherwise, when its request has `supplier:` and `request:` lines (and optionally `profile:`, `title:`, `acceptance:`, `budget:`), it creates that item and ends its turn; otherwise it returns its `answer:` line, or `ok`.

```
TEST_DRIVER_SECRET=<secret> TEST_DRIVER_LISTEN=0.0.0.0:7070 cargo run -p test-driver
```

`TEST_DRIVER_COST_PER_TURN` makes it report that many dollars per turn as cumulative `usage_update` cost. `TEST_DRIVER_FAIL_TURNS`, a JSON array of texts, fails the first prompts, one per text (a text starting with `after output:` once the agent has said something), with a JSON-RPC internal error carrying that text, the connection staying up, as Claude Code's adapter fails a turn the model refused. With `TEST_DRIVER_STDIO=1` (or `--stdio`) it is a spawned harness instead: ACP on stdin and stdout, declaring `mcpCapabilities.http` and ending each turn without calling tools, and it appends what it saw (its environment, `session/new` with its `_meta`, each prompt) as JSON lines to `TEST_DRIVER_RECORD`.
