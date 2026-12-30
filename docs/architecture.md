# Atrium Architecture

Atrium is a Copilot CLI extension that supersedes the host's built-in tool primitives with faster, more powerful versions. Its stdio MCP server gives agents a structured path for single CLI and executable calls plus local search primitives. It is not a shell, not a scripting runtime, and not a curated registry of every tool Marcus Markiewicz uses. It exposes these MCP tools:

- `schema` discovers how a target executable wants to be called.
- `run` executes a target executable with an argument vector and returns a compact JSON result.
- `operation-wait` waits for a durable operation handle handed off by any Atrium tool.
- `operation-cancel` cancels a durable operation only when its process tree is verified as Atrium-owned.
- `read` reads UTF-8 text files with deterministic line-range clamping.
- `find-files`, `grep`, and `grep-code` search local files with ripgrep's crates compiled into the Rust binary.

Native `find-files` derives the shared complete literal directory prefix from
positive globs and starts traversal there when the prefix is safe beneath the
requested root. Basename-only, absolute, parent-traversal, unsafe, and
non-common patterns fall back to the requested root. Overrides remain relative
to that original root, and results remain root-relative.

`find-files`, and `grep` with a code-only glob, skip generated folders.
`crates/atrium-core/src/search/narrow.rs` owns that decision for the direct and the
cached search. It records each rule file it reads, so that a cached tree is rebuilt
when a rule changes. The MCP layer adds the warnings and searches everything when
nothing matched. See [Generated folders](search-primitives.md#generated-folders).

PowerShell remains the right tool for ad-hoc scripting, variables, loops, pipelines, and interactive commands. Long-running single executable calls hand off a durable operation handle that the caller waits on with `operation-wait`.

## Process model

Copilot CLI starts Atrium from the user MCP configuration:

```powershell
cargo install --path crates\atrium-cli --locked --force
copilot mcp add atrium -- atrium mcp-server
```

At session start, Copilot launches `atrium mcp-server`. The Rust server handles JSON-RPC over stdio and lists the enabled tools in response to `tools/list`.

The local debug commands call the same tool handlers in process:

```powershell
atrium mcp-schema reflux
atrium mcp-run node -- --version
```

Use `--` after the tool name to stop parsing Atrium options. The CLI passes the remaining arguments to the child unchanged. To measure the stdio transport as well as the handler, use the [paired benchmark](perf.md#compare-two-builds).

The server reads JSON-RPC frames with a default limit of 4 MiB. It logs malformed and oversized frames to stderr and continues with the next frame. For an oversized frame with a recoverable request ID, it sends error `-32600` with `data.code` set to `FrameTooLarge`. EOF or a read error ends the input loop. The server serializes writes to stdout and flushes each JSON message followed by a newline.

## Reliability contracts

- Atrium stores operation snapshots in `result.json` with `ownerPid` and, when available, `childPid`. Run handoffs and `operation-wait` continue responses include `childPid` when an owned subprocess exists. If the owner exits while the snapshot still shows a running operation, `operation-wait` reports `OwnerProcessExited`.
- Search runtime failures return structured JSON error envelopes: `InvalidRoot` identifies an invalid search root, and `SearchError` identifies a native search failure. `run` file-input failures before process spawn use `InputFileError`.
- `atrium.run` gets its default `cwd` from `roots/list` and refreshes it after `notifications/roots/list_changed`. It falls back to the server's working directory.

## File value contract

Atrium uses one compact file indirection shape anywhere it reads or returns text values:

```ts
type FileValue = string | { file: string; bytes?: number };
```

Input semantics:

- A plain string is inline text.
- `{ "file": "C:\\path\\input.md" }` means read UTF-8 file contents and replace that JSON node with the contents.

Output semantics:

- Small stdout/stderr values are returned as inline strings.
- Large stdout/stderr values are returned as `{ "file": "C:\\path\\output.txt", "bytes": n }`.
- Small `read` content is returned as an inline string.
- Large `read` content is returned as `{ "file": "C:\\path\\content.txt", "bytes": n }`.
- Empty streams are omitted.
- The inline threshold is fixed at 8192 bytes. There is no caller-controlled output-size knob.

File inputs work in `args` and `stdin`. `args` accepts one value or an array. Atrium treats a single value as one argument and never splits it on whitespace.

## `schema` flow

`atrium.schema` answers: "What does this target tool say about its own invocation surface?"

Atrium caches discovery results in memory. The target executable is the source of truth for external tools.

Flow:

1. Receive `{ tool: "<name-or-path>" }`.
2. Run the target tool through the same execution layer as `run`:

   ```text
   <tool> schema
   ```

3. If the command succeeds and stdout is parseable JSON, return:

   ```json
   {
     "ok": true,
     "tool": "node",
     "timingMs": 84,
     "source": "schema",
     "data": { "...": "target tool schema JSON" },
     "stdout": { "file": "...\\stdout.txt", "bytes": 12683 }
   }
   ```

4. If `<tool> schema` fails or does not return JSON, run:

   ```text
   <tool> --help
   ```

5. If help succeeds, return bounded inline help and the full output as a string or file reference:

   ```json
   {
     "ok": true,
     "tool": "reflux",
     "timingMs": 52,
     "source": "help",
     "text": "Usage: reflux ...",
     "stdout": { "file": "...\\stdout.txt", "bytes": 10978 }
   }
   ```

6. If neither path succeeds, return:

   ```json
   {
     "ok": false,
     "tool": "unknown-tool",
     "timingMs": 7,
     "source": "none",
     "error": {
       "code": "SpawnError",
       "message": "..."
     }
   }
   ```

### Why `schema` falls back to `--help`

Atrium's preferred ecosystem contract is that agent-facing CLIs expose a `schema` command. Existing tools do not all do that yet. Falling back to `--help` keeps Atrium useful for any executable on PATH without making Atrium own each tool's command catalog.

The fallback is intentionally bounded. Large help text is written to disk and only a preview is returned inline. This preserves the agent's context window.

## `run` flow

`atrium.run` answers: "Run this named executable with this exact argv."

Input shape:

```json
{
  "tool": "node",
  "args": ["--version"],
  "cwd": "C:\\Users\\marcusm",
  "stdin": { "file": "C:\\temp\\stdin.txt" }
}
```

`run` has one execution behavior. All target executable calls pass
through one in-memory execution queue before the child process is spawned,
including `run` and `schema` discovery probes. The default queue allows 4
concurrent child executions per Atrium MCP server process. Additional calls wait
in FIFO order for a slot. Each server process has its own queue, so separate
Copilot tabs can have separate limits.

Child stdin write errors stay local to that execution. Atrium waits for the child
to close and retains its stdout, stderr, and exit status. A timeout still returns
`Timeout`, and a nonzero exit still returns `NonZeroExit`. If the child exits zero
but the stdin write failed, the result is `ok: false` with `error.code: "StdinError"`.
The queue slot is released normally and subsequent MCP requests can run.

`run` starts the process once and waits inside the fixed 10-second request-safe
response budget. If the process finishes before that budget expires, Atrium
returns the normal compact result. Otherwise Atrium adopts it into the durable
operation store and returns an `operationId`, a `resultPath`, and a prescriptive
`nextCheck` object. The adopted operation keeps its queue slot until the child
process result settles.

`nextCheck` names exactly what the caller does next: the `operation-wait` tool
with that `operationId`. The handle has no timeout option. To cancel, send
a separate `operation-cancel` request. Atrium keeps fixed server-side
execution deadlines instead of caller-tuned operation timeouts.

```json
{
  "ok": true,
  "status": "running",
  "operationId": "atrium-...",
  "resultPath": "C:\\...\\result.json",
  "startedAt": "2026-...Z",
  "childPid": 1234,
  "nextCheck": { "tool": "atrium.operation-wait", "arguments": { "operationId": "atrium-..." }, "callInMs": 0 },
  "message": "Still running. Call atrium.operation-wait with this operationId. Repeat until status is completed, failed, or cancelled."
}
```

`operation-wait` uses the same fixed 10-second request-safe response budget for a
durable operation handed off by any Atrium tool. If the operation is still
running after that budget, it returns `status: "continue"`,
`mustReissueWait: true`, and the same prescriptive `nextCheck` handle. Running
and continue payloads carry only `stdoutBytes` and `stderrBytes`,
cumulative byte counters that show activity. They do not include partial
stdout, stderr, or a progress snapshot.
They also expose `childPid` when an owned subprocess exists.
The child output is delivered exactly once, in the terminal payload,
under its own inline output cap and `{file, bytes}` spill. A later
`operation-wait` waits for completion or the fixed request-safe
window. Output does not shorten the wait. A terminal snapshot includes
`status` (`completed`, `failed`, or `cancelled`), `completedAt`, and
the `result` or `error`.
It recovers from the persisted snapshot at `resultPath` when the handle is no
longer in server memory. The request-safe response budget does not change the
underlying operation lifetime: executable runs retain their fixed 24-hour
timeout, while native searches retain their fixed 59-second timeout.

`operation-cancel` is strictly scoped to Atrium-owned process trees. It uses
the operation snapshot and `cancel.json` IPC to request termination, rechecks
ownership before acting, and is safe after the owner process exits. Terminal
operations return `alreadyTerminal`. Atrium rejects unverified, unowned, or
stale PIDs without terminating the process. Cancellation does not fall back to caller-supplied
or otherwise unverified process IDs.

The local `atrium mcp-run` debug command dispatches once. It accepts
`--request-timeout-ms` for compatibility but does not change the response
budget. Use a long-lived MCP server for background work.

```json
{
  "tool": "gh",
  "args": ["issue", "create", "--body", { "file": "C:\\temp\\body.md" }]
}
```

Flow:

1. Validate `tool` is non-empty.
2. Reject shell tools:

   ```text
   pwsh, powershell, bash, cmd, sh, zsh
   ```

   These are denied because shell-as-tool collapses structured args back into shell command text.

3. Acquire a slot from the execution queue.
4. Resolve the executable. On Windows, Atrium checks `PATH` and `PATHEXT` and can run a recognized npm shim's JavaScript entry point with Node.js.
5. Start the child and capture stdout and stderr.
6. Release the queue permit when the child finishes.
7. Materialize each non-empty output stream:

   - Omit empty streams.
   - Inline streams up to 8192 bytes.
   - Write larger streams under `%TEMP%\atrium\runs\<uuid>\` and return `{ "file": "...", "bytes": n }`.

8. Return a compact result with execution metrics:

   ```json
   {
     "ok": true,
     "tool": "node",
     "timingMs": 781,
     "metrics": {
       "queueLimit": 4,
       "queueWaitMs": 0,
       "queueDepthAtEnqueue": 0,
       "queueActiveAtEnqueue": 0,
       "queueActiveAtStart": 1
     },
     "stdout": { "file": "...\\stdout.txt", "bytes": 9737 }
   }
   ```

Alongside this resolution and npm shim handling, the runner inspects the resolved tool basename before spawning. When it is a Python interpreter (`python`, `python3`, or `pythonX.Y`, with or without `.exe`) and the caller has not already passed `-X utf8`, the runner injects `-X utf8` ahead of the caller arguments. This forces the Python child to use UTF-8 for stdin and stdout instead of the Windows ANSI code page, so non-ASCII bytes survive a round trip through a Python child. The injection is argv-only and reads or writes no environment variable.

The MCP run handler adds `invocation: { tool, args, cwd? }` to direct results, file-input errors, and initial handoff handles. It records the original caller values after scalar argument normalization, not resolved executable paths or injected arguments. File arguments remain `{ file }` references, and stdin is excluded. Direct argument values are disclosed without redaction.

Resolved executable paths, stdout previews, stderr previews, warnings, and hints are not added by this invocation echo. Queue metrics are included because they are needed to dogfood and tune the execution limiter.

## Output and artifact policy

Atrium always captures stdout and stderr for a run. Empty streams are omitted entirely, so zero-byte stderr does not produce a field. Small streams and small `read` content are complete inline strings. Large streams and large `read` content are `{ "file": "...", "bytes": n }` references.

This is the main context-saving contract:

- The agent can use small outputs directly.
- The agent can read large file-backed output only if needed.
- Large command output and large read content do not automatically flood the conversation.

## Performance model

Copilot keeps MCP servers alive for the session. Atrium therefore pays the MCP server startup cost once per session, not once per command.

Measured on Marcus's Windows machine:

| Command | Direct executable median | PowerShell-wrapped median | Atrium MCP median |
| --- | ---: | ---: | ---: |
| `node --version` | 57.0 ms | 339.8 ms | 45.7 ms |

The important comparison is Atrium MCP vs PowerShell-wrapped. Atrium is effectively direct-spawn speed while avoiding PowerShell startup and quoting overhead.

The execution queue adds no child-process work when fewer than 4 commands are active in the same MCP server process. Under contention, calls wait for a slot and their `metrics.queueWaitMs` / `metrics.queueDepthAtEnqueue` fields show the added latency.

Run the benchmark with:

```powershell
cargo bench -p atrium-cli --bench verbs
```

## Surface registry and advertised instructions

Atrium groups its tools into three surfaces: `core` (`schema`, `run`,
`operation-wait`, `operation-cancel`), `read` (`read`), and `search` (`grep`, `grep-code`,
`find-files`). `crates\atrium-cli\src\mcp\surfaces.rs` defines the tools and
dispatches calls. `instructions.rs` composes the instructions for the selected surfaces.

The instructions advertised to the client are composed as an always-on preamble
followed by the non-empty instruction fragments of the enabled surfaces, in
registry order. These instructions are advertised once, during the MCP
`initialize` handshake. There is no live toggle: re-flighting a surface is a
configuration change plus a session restart.

Each surface's instruction fragment advertises surface-tailored guardrails
alongside its tool contract: `core` carries tool-selection and output-handling
guardrails, `read` carries read-safety guardrails, and `search` carries
search-safety guardrails. Because instructions are composed from only the
enabled surfaces, disabling a surface removes its guardrails as well as its
tools, so the advertised guidance stays fine-tuned to the exposed
functionality.

`core` is required and cannot be disabled, because the handoff contract and
`operation-wait` live there and every other surface depends on it.
`resolve_surface_selection` validates a requested selection (rejecting unknown
names and any selection that drops `core`) and derives both the enabled
surfaces and their tool-name allowlist.

`atrium mcp-server --surface <names>` starts the server with a subset of
surfaces enabled.
`atrium mcp-config --surface <names>` derives both the launch `args` and the
`tools` allowlist from that same selector, so the client-side allowlist is
always a subset of the tools the server actually registers. The default (no
`--surface`) keeps every surface enabled and emits today's `tools: ["*"]`
configuration unchanged.

### Delivering instructions to the model

Advertising the composed instructions at the MCP `initialize` handshake is
necessary but not sufficient: some hosts, including Copilot CLI, do not inject an
MCP server's `instructions` field into model context. Atrium therefore ships a
companion Copilot CLI extension in `extension\atrium.mjs`. It supplies guidance
for the enabled surfaces at session start and every 20th prompt. Between those
prompts, it sends a shorter reminder.

When the `search` surface is enabled, the composed `additionalContext` also
carries the explicit blocked-tool to primitive mapping: it names the direct
search tools that are off limits (`rg`, `grep`, `find`, and the rest) and maps
them to `atrium-find-files`, `atrium-grep`, and `atrium-grep-code`. Broadcasting
that mapping up front, rather than only after a raw search is denied, means the
pre-emptive guidance reaches the model before it reaches for a blocked tool
instead of one turn too late.

The extension reads the same `mcpServers.atrium.args` selection from
`mcp-config.json` that launches the server, so changing `--surface` re-tailors
the injected instructions. Install the extension with
`node scripts\install-extension-shim.mjs`, which writes a redirect shim into
`~\.copilot\extensions\atrium\` that imports the extension entry from this repo.
The entry lives at `extension\atrium.mjs`, outside the `.github\extensions`
project auto-discovery path, so the shim loads it exactly once as a user
extension even when the working directory is the Atrium repo itself.

### Enforcing the search policy

The same extension that advertises the search primitives also enforces them.
When the `search` surface is enabled it registers `onPermissionRequest` and
`onPreToolUse` deny hooks that reject raw search attempts, direct `rg`, `grep`,
`git grep`, `find`, `findstr`, `xray`, and `Select-String` tool use, shell
commands that shell out to those binaries, and `atrium run` calls that spawn a
raw search binary. Each denial returns feedback that points the model back at
`atrium-find-files`, `atrium-grep`, and `atrium-grep-code`. That deny feedback
and the load-time mapping described above are the same `SEARCH_POLICY_CONTEXT`
constant, so the up-front broadcast and the deny/repair message can never drift
apart. The extension disables both the mapping and the deny hooks when the
`search` surface is disabled.

## Source map

| File | Responsibility |
| --- | --- |
| `crates\atrium-cli\src\mcp\server.rs` | Stdio server, client roots, and JSON-RPC dispatch. |
| `crates\atrium-cli\src\mcp\framing.rs` | Frame parsing and oversized request handling. |
| `crates\atrium-cli\src\mcp\surfaces.rs` | Surface selection, tool schemas, and handlers. |
| `crates\atrium-cli\src\mcp\instructions.rs` | Instructions for enabled surfaces. |
| `extension\atrium.mjs` | Copilot CLI extension entry that injects the composed instructions as `additionalContext` at session start and on every 20th prompt, with a bounded reminder in between, since the host does not inject the MCP `instructions` field, and registers the surface-gated search-policy deny hooks. Kept outside `.github\extensions` so it loads only once as a user extension. |
| `scripts\install-extension-shim.mjs` | Installs the extension by writing a redirect shim into the personal Copilot extensions directory. |
| `crates\atrium-core\src\queue.rs` | Limits concurrent child processes. |
| `crates\atrium-core\src\introspect.rs` | Implements `<tool> schema` then `<tool> --help` discovery. |
| `crates\atrium-core\src\runner.rs` | Resolves executables, starts processes, and captures output. |
| `crates\atrium-core\src\background.rs` | Stores operation snapshots and handles waits and cancellation. |
| `crates\atrium-core\src\artifacts.rs` | Returns inline strings or `{file, bytes}` values. |
| `crates\atrium-core\src\read.rs` | Reads line ranges and byte pages. |
| `crates\atrium-core\src\search\` | In-process file and content search. |
| `crates\atrium-cli\src\commands\mcp_debug.rs` | Local debug commands that call the tool handlers directly. |
| `crates\atrium-cli\tests\bench\verbs.rs` | Latency benchmark for every MCP verb, with an A/B mode. |

## Non-goals

- No arbitrary shell command strings.
- No general scripting language.
- No curated command catalog inside Atrium.
- No attempt to hide or remove PowerShell. PowerShell remains for tasks that actually need shell semantics.
