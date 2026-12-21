# matarunner

Every Docker Station receives the runner and adapters from the installed
Matara release. Start with any compatible image, add only the tools your
Station needs, and set the image on the Floor. You can keep the same Station
image across Matara updates because the Docker runtime supplies the runner
and adapters at launch. See the
[Matara quickstart](https://arig-si.github.io/getting-started/quickstart/) and
[Station image compatibility](#station-image-compatibility).

> Found a bug or have an idea for this component? Open an issue in [arig-si/matara-ce](https://github.com/arig-si/matara-ce/issues). This repository does not take issues; report security problems privately through its Security tab.

Connecting matarunner to an existing Matara? See [Configuration](#configuration). Changing matarunner? See [Development](#development).

matarunner executes one Matara Work Item on behalf of its supplying Station.
It connects to Matara for the request, assigned Skills and input
files, then starts the agent harness selected by the Work Item's Profile.
The runner drives the harness through the Agent Client Protocol (ACP) and
reports progress, usage and transcripts to Matara.
[Matara concepts](https://github.com/arig-si/matara#concepts) · [ACP documentation](https://agentclientprotocol.com)

## Install and run

### Use a custom Station image

Choose a compatible image with the tools your Station needs, or install those
tools in a compatible base image. Set `runtime.docker.image` on the Floor
Revision to your image reference. The Docker runtime mounts the installed
release payload and supplies the item ID, Station ID, launch generation and
item token. For local Codex and Claude Code harnesses, also configure a model
proxy. See [Station image compatibility](#station-image-compatibility) and
[Configuration](#configuration).

Matara starts the runner directly, so neither the image's `ENTRYPOINT` nor
its `CMD` runs. Move any service startup or other container preparation they
performed into the [Station's setup script](#station-setup). Matara mounts
its own volumes at `/home/matarunner` and `/work`, hiding any files the image
places there from the Station.

### Build the release donor image

Developers and operators building the release donor itself can use this
repository's `image` target. Set `RUNNER_IMAGE` to the tag you want to build.

```sh
docker build --target image --tag "$RUNNER_IMAGE" .
```

Set `MATARA_DOCKER_RUNNER_IMAGE` in the Docker runtime to use that donor. The
donor supplies the runner payload for every Docker Station and also serves as
the Station image when the Floor Revision does not select an image.
See [Image contents](#image-contents).

### Install the runner binary directly

To install the runner binary directly, install the Rust toolchain pinned in
[rust-toolchain.toml](rust-toolchain.toml), then run this from the repository root.

```sh
cargo install --locked --path .
```

To start the binary against a running Matara instance, provide the Work Item and its
credential using the [environment settings](#configuration) and run
`matarunner`. The selected Profile determines whether you need an ACP adapter
on `PATH` or a remote ACP endpoint. The [model-free smoke test](#model-free-matara-smoke-test)
shows a manual launch using the included test driver.

## What it does

The Floor runtime assigns a Work Item and run number and supplies an item-bound bearer. The runner sends that bearer on every Matara request. JSON responses are under `data`. See the [Runner API](https://github.com/arig-si/matara/blob/main/docs/runner-api.md) for the wire contract.

The Docker runtime reads launch details from the paginated Floor runs endpoint. It launches with `max(actual.run + 1, wanted.run)`, treating missing Actual as run 0. The first launch uses run 1 when Wanted starts at run 0. It reports running with that generation before creating the container and supplies the same run in `MATARA_RUN`. Matara accepts Actual, heartbeat and Session reports at or above stored `actual.run` and refuses lower generations with 409 and no state change. `wanted.run` requests a replacement and can differ from `actual.run`.

The runtime copies the item bearer to `/run/matara/token` before starting the container, owned by UID 1000 with mode 0400, and points `MATARUNNER_RUNNER_TOKEN_FILE` there.

1. Once the runner knows its Work Item, it starts heartbeat and wake. With `MATARA_WORK_ITEM_ID` set, this happens before Skill preparation.
2. `GET /runtime/v1/runner/setup` gives the Revision, assigned Skills and `load_on_start`. The runner downloads each archive from `GET /runtime/v1/runner/skills/{name}`, checks its size and SHA-256, validates the archive and unpacks it into `<MATARUNNER_HOME>/skills/<name>`. A failed Skills lookup or download ends startup.
3. With `MATARUNNER_LISTEN` set, `GET /readyz` reports the phase. If no item ID was supplied at launch, use the private listener's `POST /work_item {"id":"…","run":1}` after readiness, with the assigned run in place of 1. The response reports `handshaking` while the runner prepares the assignment. The runner takes one assignment and uses the item bearer provisioned at startup. Start a new process with a new item bearer to assign a different item.
4. `GET /runtime/v1/runner/work-item` gives the Work Item with its lifecycle state and input Attachments. The runner checks its Station ID and, unless it is accepted or cancelled, reads `GET /runtime/v1/runner/station` (the Station, its setup script and Profiles; the Work Item's `profile` names the one to run), `GET /runtime/v1/runner/stations` (the Stations it can hand off to), `GET /runtime/v1/runner/revision` and `GET /runtime/v1/runner/floor`. Accepted or cancelled items exit. For Claude Code and Codex it runs any [Station setup](#station-setup) before opening the transcript, starting ACP or reporting that the runner is ready to work.
5. The Station's system prompt explains that an Ask can be a question or a direction and stays open until answered. Stations use the `ask` and `answer` tools to send and reply to Asks. The first prompt includes any assigned Skills to load, then the request or handoff instructions. External links stay as links and receive no bearer from the runner. The runner downloads Files from `/worker/v1/attachments/{file_sha256}` on the configured Matara origin, with redirects disabled. Raw Skill and File downloads use `Accept: */*`. After checking the SHA-256, the runner supplies File paths under `<MATARUNNER_HOME>/inputs/<item-id>/<sha256>`. The agent can pass a File to a child by `file_sha256`.
6. After each turn, the runner sends transcript parts in the background, files spend once with `POST /worker/v1/spend`, and reads the item again. Spend is rounded half up to whole nanodollars, and token counts are capped at Matara's signed 64-bit limit. An ordinary inbox turn starts when the wake stream has reported entries since the last turn started and the Work Item is not `paused`. A `paused` Work Item blocks every turn start, including the first. While the budget blocks turns or the runner waits for inbox entries, the runner calls `PUT /runtime/v1/runner/parked` with an empty body and waits for a wake or the poll interval. A failed parked call is logged, and a Work Item read preserves the parked mark. On acceptance the runner refreshes the item and exits. On cancellation during a turn it cancels the prompt, files the final reports and exits.

7. A turn the harness fails (it answers the prompt with an error) is sent again in the same session, so nothing of the session is lost: the same prompt when the failed turn showed nothing of the agent's, else a short one, "Your last turn ended with an error: <first line>. Continue from where you stopped; do not repeat actions already done.", so that what ran before the error is not done twice; the failed turn's transcript and Spend Report go as for any turn first. Each decision is a `retry` line in the transcript.
   - A model limit or overload (the error says `429` or `529` standing on their own, not inside an id, `rate limit`, `overloaded`, `usage limit` or `too many requests`) is a wait on the model account, not a failure of the work: the runner reports `waiting` on `model_account` until the reset (see [Session reports](#session-reports)). The retry becomes due a second after the reset the error states (`reset after 50m47s`, `resets in 30 seconds`, `retry after 120`, ...), or else after 1 minute, doubled each time, at most 30 minutes. It waits by the wall clock, which goes on while the actor is suspended: the time is read again at each wake (a resume is one) and at least each poll, and a wake before the deadline reports `waiting` again. The runner reads the Work Item at the start of the wait and on wakes and polls before the deadline. When the retry is due, it reads the item again and starts the turn once a successful read shows the item can run. If that read shows a pause, the runner parks until the item can resume. Acceptance or cancellation ends the session. Something new in the inbox does not end the wait: the turn sent again takes it in. At most `MATARUNNER_LIMIT_RETRIES` such retries of one turn. A stated reset is waited out however long it is, up to 8 days, with no cap of its own; a longer or unreadable one counts as none; a guessed wait gives up past `MATARUNNER_LIMIT_WAIT_SECONDS` from the turn's first failure. A read of the Work Item that fails during the wait is logged and tried again at the next poll or wake; it does not end the wait.
   - Any other failure is reported `retrying` (try n of `MATARUNNER_TURN_RETRIES`, until when) and becomes due after `MATARUNNER_RETRY_SECONDS`, doubled each time, at most 5 minutes. The runner stays awake and checks the Work Item the same way before retrying.
   - A turn that ends without an error starts the count over.
8. Gives up and exits non-zero, with the reason logged, when the retries of a turn are spent, or when the harness exits or disconnects. It first reports `gave_up` with the reason and waits for it to be taken, at most 15 seconds from that report, in which time it also sends what is left of the transcript and the harness closes. Once the session is over, a harness that has not closed the connection within 10 seconds is left behind.

Before it exits, an active session sends what is left of the transcript, waiting at most 5 seconds.

## Station setup

A Station may provide a shell script to run once per local runner launch, after assignment and Skill preparation. The runner passes it to `/bin/sh -s` on stdin with the same Unix user, home directory and session working directory as the harness. Files and tool configuration created during setup are available to the harness and its shell. A warm wake or an ACP resume reuses the setup from the original launch.

```yaml
- name: clerk
  extensions:
    com.example.tickets:
      queues: [billing, returns]
      may: { read: true, close: false }
  setup: |
    mkdir -p ~/.config/tickets
    curl -fsS -H "Authorization: Bearer $MATARA_TOKEN" \
      "$MATARA_URL/work_items/$MATARA_WORK_ITEM_ID/extensions/com.example.tickets/session" \
      > ~/.config/tickets/session.json
    printf '%s\n' 'TICKETS_QUEUE=billing' >> "$MATARA_ENV_FILE"
```

To export variables to the local harness and its tool shells, write UTF-8 `NAME=value` lines to the fresh, private file named by `MATARA_ENV_FILE`. The first `=` separates the name from the literal value. Empty values are valid. Use POSIX identifiers and reserve `MATARA_*` for the runner. The last assignment to a name wins and overrides inherited and profile environment values. An invalid line holds the Work Item before the harness starts. The runner removes the file as soon as setup finishes or is interrupted, and keeps the values out of process arguments, diagnostics and the reused harness configuration.

Setup and both local harnesses' tool shells receive these values:

| Variable | Value |
|---|---|
| `MATARA_URL` | The configured HTTP(S) Matara origin without a trailing slash |
| `MATARA_FLOOR_NAME` | The Floor name |
| `MATARA_FLOOR_ID` | The Floor ID |
| `MATARA_REVISION_ID` | The Work Order's pinned Revision ID |
| `MATARA_REVISION` | The Work Order's pinned Revision number as a decimal string |
| `MATARA_STATION_NAME` | The supplying Station name |
| `MATARA_STATION_ID` | The supplying Station ID |
| `MATARA_WORK_ORDER_ID` | The Work Order ID |
| `MATARA_WORK_ITEM_ID` | The assigned Work Item ID |
| `MATARA_RUN` | The assigned launch generation in decimal |
| `MATARA_TOKEN` | The Work Item bearer read from `MATARUNNER_RUNNER_TOKEN_FILE` |

A failed setup script holds the Work Item with a generic reason. The runner includes the last 2,000 characters of the script's combined standard output and standard error in the Session report's private `setup_output` field, visible to authorized users on the Work Order. The runner reads the export file only after a successful script exit. Successful output is discarded. The runner keeps heartbeat and wake active during setup and stops setup and its process group on item cancellation, final end or runner shutdown.

## Heartbeat

The runner sends `PUT /runtime/v1/runner/heartbeat` every five seconds by default with `{"run": n}`, using the same assigned generation as the Session reporter. A beat waits up to five seconds. The next scheduled beat replaces a failed one.

With `MATARUNNER_WORK_ITEM_FROM`, a Substrate actor reads the JSON assignment file on readiness probes. Supply the item ID and assigned run as in `{"id":"…","run":1}`. On resume, a newer run for the same item advances both reporters before the immediate beat. The runner refreshes the item from Matara during the handshake.

The authenticated `GET /runtime/v1/runner/wake` stream takes `Accept: text/event-stream`. Its first `state` establishes a baseline. Changed states and each positive inbox frame wake the runner. The stream reconnects after interruption or 30 seconds of silence, with a 250 ms to 10 s backoff. The default poll fallback is 60 seconds.

## Session reports

The runner sends `PUT /runtime/v1/runner/session` with `status`, the assigned `run`, and the fields for that status.

| When | Report |
|---|---|
| Before each prompt | `working {turn}` |
| A turn ended with nothing pending (where it calls `parked`) | `idle` |
| A turn refused by a model limit | `waiting {waiting_for: model_account, until, reason, turn}`, `reason` the error's first line |
| Any other failed turn | `retrying {until, reason, retry, retries, turn}` |
| Retries spent, or the harness lost | `gave_up {reason, turn}` |
| Station setup failed | `gave_up {reason, setup_output}` |
| Each resume handshake, and each wake that led to no turn | the current status again |

Reports go in the background and coalesce to the latest status. Transport errors, 408, 429 and 5xx retry with exponential backoff from 1 to 30 seconds. A newer status starts its own backoff. A 401 stops Session reporting with that credential, and a 409 drops the report for a superseded run.

## Transcript

The runner keeps everything of the session it sees over ACP, for every harness, as JSON lines in `<MATARUNNER_HOME>/transcripts/<work item id>.jsonl`. Each line is `{at, turn, session, kind, ...}`, `at` an RFC 3339 UTC time, `turn` counting from 1 and going on from the last line of the file when a runner is started again on the same disk (a turn sent again after a failure is a turn of its own), `session` the ACP session id:

- `kind: "prompt"`, `prompt`: the content blocks the runner sent to start the turn (the system prompt too, for a harness that takes it in the first turn);
- `kind: "update"`, `update`: a `SessionUpdate` as ACP writes it (`sessionUpdate` is `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`, `usage_update`, ...), in the order it came;
- `kind: "turn_end"`, `end`: `{stop_reason, usage}` or `{error, usage}`, `usage` is the turn’s measured usage;
- `kind: "retry"`, `retry`: after a turn that ended with an error, `{cause, retry, of, wait_seconds, retry_at, error}` when it is sent again, or `{cause, gave_up: true, why, error}` when the runner gives up; `cause` is `model_limit` or `failure`, `error` the error's first line.

Consecutive `agent_message_chunk` or `agent_thought_chunk` updates with text of the same type and optional `messageId` in the same turn and session share one `update` line. The line keeps the first chunk's `at` and update fields, with the joined text in `content.text`. Any intervening record ends the run, and non-text updates have their own lines. The runner also flushes pending text when a turn ends, fails, or is cut short.

A string in a tool call's `content`, `rawInput` or `rawOutput` longer than 32 KiB is cut there, and any other string longer than 128 KiB, ending with `…[matarunner cut <n> of <total> bytes]`. For joined text, the string limit applies across all chunks and the marker counts the full run. If the resulting JSON line still exceeds 256 KiB, its payload is reduced to `{sessionUpdate, cut}`.

The runner uploads JSON bodies with `turn`, optional `attempt`, `file`, `from` and `jsonl` to `POST /runtime/v1/runner/transcript`. Parts end at complete lines and carry at most 1 MiB of raw UTF-8. The stable file UUID and byte offset let Matara deduplicate retries. The runner saves the upload offset beside its local JSONL file and retries unacknowledged parts after transport errors, 408, 429 and 5xx. Permanent refusals skip the part, and 401 stops uploads with that credential.

## Harnesses

| Harness | Reached by | MCP access | System prompt | Spend |
|---|---|---|---|---|
| `claude-code` | spawns `claude-agent-acp` (npm `@agentclientprotocol/claude-agent-acp`) over stdio | MCP over HTTP, with `matara` and one entry per declared Station server | `systemPrompt`, required | the difference of the cumulative USD in `usage_update.cost` |
| `codex` | spawns `codex-acp` (npm `@agentclientprotocol/codex-acp`) over stdio, with the model proxy as its model provider | MCP over HTTP, with `matara` and one entry per declared Station server | `systemPrompt`, required | the turn's tokens (`usage` on the prompt response) priced from `MATARUNNER_CODEX_PRICES`, reported as an estimate |
| `remote-acp` | dials an ACP agent over ACP's Streamable HTTP or WebSocket transport, presenting a secret as `Authorization: Bearer` | MCP over ACP (`mcp/message`), relayed over an authenticated Matara MCP session; the agent must declare `mcpCapabilities.acp` | `systemPrompt` when the agent declares it, else the first block of the first turn | whatever the agent reports: cumulative cost in `usage_update`, tokens on the prompt response; $0 when it reports nothing |

Both local harnesses receive the built-in `matara` server at `/worker/v1/mcp` and a separate entry for each Station-declared server under its declared name at `/work_items/{id}/mcp/{name}`. All these endpoints are on the Matara origin and use the Work Item bearer. Codex references the bearer environment variable in its MCP configuration, including for file-based bootstrap. Claude Code receives the bearer in each HTTP server declaration over private stdio ACP on session creation and resume, and runs with `MCP_PROTOCOL_NEGOTIATION=legacy`.

The `remote-acp` relay exposes the built-in Matara server and negotiates an authenticated upstream MCP session at `2025-11-25`, stripping downstream `params._meta` keys `io.modelcontextprotocol/protocolVersion` and `io.modelcontextprotocol/clientCapabilities` from forwarded requests.

The runner configures its spawned harnesses' Git environment to send the bearer only to the configured Matara origin, with redirects disabled for that origin. A remote ACP host runs its own shell commands and manages its own Git environment.

`harness_settings` by harness:

- `claude_code` (also `claude-code`): `{mode, settings_json, subagents}`. The mode defaults to `bypassPermissions`. Set it to `default`, `acceptEdits`, `plan` or `auto` to use the corresponding native mode. `settings_json` (default `{}`) is written to `$CLAUDE_CONFIG_DIR/settings.json`, Claude Code's user settings, with `CLAUDE_CONFIG_DIR` set to `<MATARUNNER_HOME>/claude`; it may not set `apiKeyHelper` or an `env` entry for `ANTHROPIC_*` or `CLAUDE_CONFIG_DIR`. `subagents: false` (default `true`) passes `disallowedTools: ["Agent", "Task"]` in `_meta.claudeCode.options` of `session/new`. The Station's Skills are `$CLAUDE_CONFIG_DIR/skills`, a symlink to `<MATARUNNER_HOME>/skills`.
- `codex` accepts `mode`, `fast` and `mcp_approvals`. Mode defaults to `agent-full-access`. Use `permission-profile:container` for native on-request approvals with a human reviewer and root write and network access within the container. The other modes are `agent`, `read-only` and `workspace-write`. The last two can require sandbox capabilities unavailable in the runner container. The boolean `fast` defaults to false. When enabled, it selects the model's fast variant and prices turns using the `<model>:fast` entry. The session fails if the adapter offers no fast mode for the model. Codex reads the Station's Skills from `$CODEX_HOME/skills`, a symlink to `<MATARUNNER_HOME>/skills`.
- `remote-acp` accepts empty settings (`{}`). The remote agent configures what it asks about. Matara carries its standard ACP allow-once and reject choices. The runner skips local Skill loading in the remote harness and warns if the Station has assigned Skills.

Each harness is a small adapter in `src/harness/`: how to reach it, which credentials it gets, whether it authenticates, how it takes the tools and the system prompt, and how its spend is counted. The runner in `src/runner.rs` only reads those choices.

When the harness asks for permission, matarunner holds the ACP callback and
raises an ApprovalRequest in Matara. The Work Order customer or an Owner can
answer with one of the actions the harness supports for that call. A wake signal
prompts the runner to reread the record before it replies to the harness. The
runner also rereads after reconnecting and at the polling interval. The
heartbeat stays active while a callback is held, with no approval deadline.
Terminal work or loss of the callback, session or run ends the wait. The
runner releases its approval session when the connection ends or it handles a
shutdown signal.

An ApprovalRequest always offers reject and at least one allow action. The
runner uses the harness's native refusal when available and the ACP cancelled
outcome otherwise. If that refusal interrupts a live turn, the runner starts a
continuation that asks the Station to leave the call declined. If no allow can
be represented, the runner records a diagnostic naming the tool in the Work
Item history before declining the permission.

The runner logs one INFO `permission callback` event per ACP permission
request with the harness, tool name, ACP session ID, and tool call ID.
`native_options` and `offered_actions` are JSON-encoded arrays. The first
contains the native option IDs, kinds, and labels in callback order. The second
contains the actions selected for the Matara ApprovalRequest. It is empty
when the callback is unsupported or is cancelled before action selection.
The event omits raw arguments. A native label can itself contain command text.

The default local modes let ordinary calls run unattended. Claude Code can still
ask for a safety check, explicit ask rule, or mandatory interaction that bypasses
its normal mode.

The `crm` example declares an HTTP MCP server on a Station in the Floor definition.

```yaml
mcp_servers:
  - name: crm
    url: http://host.docker.internal:8787/mcp
    headers:
      Authorization: { secret: crm-token }
      X-Tenant: acme
```

Set the Floor secret `crm-token` to the full header value, such as
`Bearer abc…`. Matara keeps the upstream URL, headers and secret. Claude Code
and Codex each receive a separate server named `crm` at Matara's
`/work_items/{id}/mcp/crm`, authenticated with the Work Item bearer. Claude Code
receives the HTTP declaration on ACP session creation and resume. Codex reads
the URL and a bearer environment variable reference from its item TOML.

A Station with a `remote-acp` Profile cannot declare MCP servers. Matara
rejects that Floor definition at load time. Local command (stdio) servers and
browser-based OAuth are outside the supported configuration.

Each local harness mode includes the built-in Matara MCP server. Declared
servers follow the harness's native approval rules. The runner adds
`mcp__matara__*` to Claude Code's allow rules. Explicit native ask or deny
rules retain precedence.

Claude Code can offer `allow-once` and `reject` on ordinary tool requests. For
ordinary MCP tools, `allow-with-updates` can add an exact-tool rule to
settings private to the Work Item. An explicit ask such as
`"ask": ["mcp__crm__record"]` in `permissions` leaves one-shot choices.
Claude can also offer session-only read rules and item-local rules for a
WebFetch domain, a sandbox network host, or an exact Skill. The ACP file-write
option can bundle a mode change or directory access, so it has no Work Item
grant. The runner offers a Work Item grant for Bash and PowerShell when the
pinned Claude adapter offers `allow-with-updates` with kind `allow_always` and
the label “Yes, and don't ask again for … commands”. In a local default-mode
ACP v1 run with `@agentclientprotocol/claude-agent-acp` 0.109.1, Bash
`touch a.txt` offered only `allow-once` and `reject`. The SDK proposed a
bundle with an exact Bash rule in `localSettings`, session directory access
(`addDirectories`), and a session mode change to `acceptEdits` (`setMode`).
The adapter suppressed the mixed bundle. For `touch d.txt && touch e.txt`,
the SDK proposed only exact rules for the two component commands, so the
adapter also offered `allow-with-updates`. The exact rules persisted in
`localSettings` can survive a session replacement in the same private Work
Item directory.

The runner requires the native choice in the callback before offering the
Work Item grant. ACP exposes the choice's ID, kind, and label and omits the
underlying updates. Claude chooses the command patterns and where they are
saved. The runner skips shell choices labeled for directory access, read
rules, or a mode change. Entering and exiting plan mode both offer allow once
and reject. Allowing exit switches to manual approval mode. Rejecting exit
ends the current Claude turn and leaves plan mode in place.

For Codex, this Profile's `harness_settings` use annotation-driven approval
for the declared `crm` server and set its `record` tool to prompt.

```json
{
  "mode": "permission-profile:container",
  "mcp_approvals": {
    "crm": {
      "default_tools_approval_mode": "auto",
      "tools": {"record": {"approval_mode": "prompt"}}
    }
  }
}
```

Keys in `mcp_approvals` must match external servers declared on the Station.
Both approval fields take `auto`, `writes`, `prompt` or `approve`. Codex's
`auto` uses the tool annotations. Its `writes` asks for tools without a
read-only hint, `prompt` asks for every call and `approve` skips an ordinary
prompt. A server with no approval settings uses Codex's native defaults.
The built-in `matara` server uses `approve` in every Codex mode and accepts
no overrides.

Codex MCP maps `allow_once`, `cancel`, and, when offered, `allow_session`
to Matara's allow once, reject, and allow for this Work Item. The approval
shows tool arguments from the matching Codex ACP update when available and
explains when Codex did not provide them. Other Codex approvals also explain
missing arguments and can offer session grants. Reject uses the native decline or cancel when
offered, or ACP cancellation otherwise. Native cancellation for some Codex
local calls can end the current turn. A replacement session may ask again for
a session grant. The runner keeps no policy cache.

The runner declines callbacks with no supported allow and records the tool in
Work Item history. Examples include standalone MCP elicitation, Codex plan
implementation prompts and choices that can only grant
out-of-scope permissions or amend policy.

## Configuration

Environment variables configure startup. The runner reads the item credential once at startup and removes credential variables from its environment, with any `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY`, `CODEX_API_KEY` and `MODEL_PROXY_KEY` it inherited. Each local harness gets its configured model proxy credential and the Work Item bearer.

The harnesses never hold a subscription or API key, only the model proxy's:

- Claude Code gets `ANTHROPIC_BASE_URL` set to the proxy URL and `ANTHROPIC_AUTH_TOKEN` set to the proxy key.
- Codex uses `<MATARUNNER_HOME>/codex/<item-id>` as its `CODEX_HOME`, whose `config.toml` sets `model_provider = "matara"` and `[model_providers.matara]` with `base_url = "<proxy URL>/v1"`, `env_key = "MODEL_PROXY_KEY"` and `wire_api = "responses"`, and supplies the proxy key in the Codex process environment. If a setup export uses the same name, the runner selects another variable for the proxy key. The proxy credential is excluded from Codex tool shells. Codex applies its native default shell filtering. The runner supplies trusted identity and explicit setup exports through the native policy's `set` table in a private launch-only config. The runner restores the value-free config when the harness exits. Codex reserves some names for its own use, such as `CODEX_EXEC_SERVER_NOISE_AUTH_TOKEN`, and still removes them from tool shells even if setup exports them. In the default mode, Codex runs commands without asking and without its own sandbox (`approval_policy = "never"`, `sandbox_mode = "danger-full-access"`, and the codex-acp mode `agent-full-access`): the container is the sandbox.

| Variable | Required | Meaning |
|---|---|---|
| `MATARA_URL` | yes | HTTP(S) Matara origin, such as `https://matara.example` |
| `MATARUNNER_RUNNER_TOKEN_FILE` | yes | File containing the Work Item bearer. The runner trims surrounding whitespace |
| `MATARA_RUN` | fixed item | Assigned nonnegative launch generation |
| `MATARA_STATION_ID` | yes | The Station whose Skills the runner installs and whose Work Item it runs |
| `MATARA_WORK_ITEM_ID` | this or `MATARUNNER_LISTEN` | Fixed Work Item to run. Otherwise the runner waits for an assignment |
| `MATARUNNER_LISTEN` | this or `MATARA_WORK_ITEM_ID` | Bind address for `/readyz` and `/work_item`. Use a loopback address such as `127.0.0.1:8080` for host-local access |
| `MATARUNNER_WORK_ITEM_FROM` | no | Substrate actor assignment file read on readiness probes. Requires `MATARUNNER_LISTEN` |
| `MATARUNNER_HOME` | no | The runner's own folder, emptied of Skills at start: `skills/` and Claude Code's `claude/`; `$HOME/.matarunner` by default |
| `MATARUNNER_WORKDIR` | no | Absolute working directory of the session; the current directory by default |
| `MATARUNNER_MODEL_PROXY_URL` | for `claude-code` and `codex` | Base URL of the model proxy the harness calls its models through |
| `MATARUNNER_MODEL_PROXY_KEY` | for `claude-code` and `codex` | The key the harness presents to the model proxy |
| `MATARUNNER_CLAUDE_CODE_COMMAND` | no | The Claude Code ACP adapter command, `claude-agent-acp` by default |
| `MATARUNNER_CODEX_COMMAND` | no | The Codex ACP adapter command, `codex-acp` by default |
| `MATARUNNER_CODEX_PRICES` | no | JSON object from model to `{"input", "cached_input", "cache_write", "output"}` in USD per million tokens; `cached_input` and `cache_write` default to `input`. A model without a price is reported at $0. Unset, the table in `src/codex-prices.json` is built in; a set value replaces it whole |
| `MATARUNNER_REMOTE_ACP_URL` | for `remote-acp` | The remote agent's endpoint: `http(s)://` for Streamable HTTP, `ws(s)://` for WebSocket; `/acp` is appended unless the path ends with it |
| `MATARUNNER_REMOTE_ACP_SECRET` | for `remote-acp` | Sent to the remote agent as `Authorization: Bearer <secret>` |
| `MATARUNNER_POLL_SECONDS` | no | While waiting, how often to reread the Work Item or a held ApprovalRequest when no wake comes, in seconds; 60 by default |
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

## Image contents

The release image supplies a read-only payload at `/opt/matara/v1`. It holds
the static `bin/matarunner`, the two local ACP launchers `bin/claude-agent-acp`
and `bin/codex-acp`, their complete adapters under `harness/`, and the private
`runtime/node` with its extra library under `runtime/lib/`. Docker executes
the runner and configures both launcher commands by absolute path. The
Work Item's Profile selects the harness, including `remote-acp`.

The Debian image runs as UID 1000 with home `/home/matarunner` and work
directory `/work`. It includes Git, jq, ripgrep, fd, FFmpeg, curl, SQLite and a C
toolchain. mise provides Node, Python, Rust and uv. Projects can select their
tool versions with `mise.toml` or `.tool-versions`. Tools launched by the
harness use the Station's PATH, including any Station setup PATH export.

Headless Chromium and the Playwright packages for Node and Python ship in the
image. `PLAYWRIGHT_BROWSERS_PATH` locates the browser in `/opt/pw`, and
`NODE_PATH` makes Playwright available to Node's `require()`. Use
`playwright-node` for the Node CLI and `playwright` for the Python CLI.
The runner keeps the Station's Git config and identity variables and fills
missing Git user config with `Matara Agent <agent@matara.invalid>` in the
writable home. Local harnesses inherit the launch home and use `/bin/sh`
when the Station does not provide a valid `SHELL`.

### Station image compatibility

Use a Linux image on the donor architecture with Debian-stable-compatible
glibc and its platform loader, libstdc++, libgcc, executable `/bin/sh`, Git on
PATH, and writable `/tmp`. Debian stable slim with Git is the baseline. Add
trusted CA roots for HTTPS services that use the image trust store. Docker
launches as numeric UID and GID 1000 with writable `/work` and
`/home/matarunner`.

The runtime first checks OS and architecture and executes
`/opt/matara/v1/bin/matarunner --check-image` with the launch user, PATH, and
temporary work and home mounts. The static runner checks `/bin/sh`, Git,
private Node startup, and file creation and removal under `/tmp`, in that
order. It emits one JSON object, `{"version":1,"result":"ok"}`, and exits 0
on success. The first failed check reports `shell`, `git`, `abi`, or `tmp`
in `result` and exits 78. This path runs before normal runner configuration
and uses no credentials.

## Development

```
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo build --locked
cargo test --locked
```

`tests/acceptance.rs` runs the runner and the scripted remote ACP driver against an authenticated Matara stub. `tests/setup.rs` covers readiness, Skill preparation and both local harness launch paths using the same driver as a stdio stub. With `codex-acp` installed and the model proxy variables configured, run the installed Codex shell smoke test with `cargo test --test setup installed_codex_observes_the_shell_environment -- --ignored --nocapture`.

### Test driver

`test-driver/` is a scripted ACP agent served over ACP's HTTP transport. It is test support and is not in the images. It acts as a Station from ordinary code: on each turn it calls `work_item` and `inbox`. Its request is the first turn's text, read for these lines:

- In In Handoff: when its request has a `push_back:` line and it has not pushed back yet (in this session, or as its inbox shows an amendment), it pushes back with that line as its reasons and ends its turn; otherwise it commits with its `understanding:` line, or `ok`, and reads its item again.
- When its inbox shows that the item it created was pushed back, it calls `amend_work_item` with its `reply:` line, or `keep it as it is`, and its `amend_request:` line as the new request when it has one.
- In In Work only: when its inbox holds the result of the item it created it accepts it and returns; otherwise, when its request has `supplier:` and `request:` lines (and optionally `profile:`, `title:`, `acceptance:`, `budget:`), it creates that item and ends its turn; otherwise it returns its `answer:` line, or `ok`.

Set `ACP_SECRET` to the bearer the runner will present to the driver.

```sh
TEST_DRIVER_SECRET="$ACP_SECRET" TEST_DRIVER_LISTEN=127.0.0.1:7070 cargo run --locked -p test-driver
```

`TEST_DRIVER_COST_PER_TURN` makes it report that many dollars per turn as cumulative `usage_update` cost. `TEST_DRIVER_FAIL_TURNS`, a JSON array of texts, fails the first prompts, one per text (a text starting with `after output:` once the agent has said something), with a JSON-RPC internal error carrying that text, the connection staying up, as Claude Code's adapter fails a turn the model refused. With `TEST_DRIVER_STDIO=1` (or `--stdio`) it is a spawned harness instead: ACP on stdin and stdout, declaring `mcpCapabilities.http` and ending each turn without calling tools, and it appends what it saw (its environment, `session/new` with its `_meta`, each prompt) as JSON lines to `TEST_DRIVER_RECORD`.

### Model-free Matara smoke test

Follow Matara's development setup through `mise exec -- mix setup` and
owner bootstrap, then start it with `mise exec -- mix phx.server` from the
Matara repository. This example uses Matara's default port, 4000.
[Matara setup](https://github.com/arig-si/matara#run-from-source)

Use a disposable Work Order whose root item's selected Profile uses
`remote-acp`, model `smoke` and empty harness settings. The test driver acts
as the agent and exercises Work Item tools without making model requests.
In the runner repository, build both binaries and start the driver in its
own terminal.

```sh
cargo build --locked -p matarunner -p test-driver
export TEST_DRIVER_SECRET=local-matara-smoke
TEST_DRIVER_LISTEN=127.0.0.1:7070 target/debug/test-driver
```

In a second terminal, set `ITEM_ID` and `STATION_ID` to the root item and
supplying Station. Use the Runtime API to choose a launch generation, set
`RUN` to that value, and report it as running. Mint a runner token for the
item, save it in a file readable only by your user, and set `TOKEN_FILE` to
that file's path. [Runtime API](https://github.com/arig-si/matara/blob/main/docs/runtime-api.md)

```sh
MATARA_URL=http://localhost:4000 \
  MATARUNNER_RUNNER_TOKEN_FILE="$TOKEN_FILE" \
  MATARA_WORK_ITEM_ID="$ITEM_ID" MATARA_STATION_ID="$STATION_ID" \
  MATARA_RUN="$RUN" MATARUNNER_HOME="$(mktemp -d)" \
  MATARUNNER_REMOTE_ACP_URL=http://localhost:7070/acp \
  MATARUNNER_REMOTE_ACP_SECRET=local-matara-smoke target/debug/matarunner
```

Check that the item projection's `heard.run` equals `$RUN` and the driver logs an `event: tools` record with `work_item`, `inbox`, `create_repository` and `repositories`. Accept the driver's result so the runner exits. The stdio test driver only records its MCP configuration and is unsuitable for checking tool discovery.
