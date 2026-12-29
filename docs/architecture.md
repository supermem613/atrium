# Atrium Architecture

Atrium is a Copilot CLI extension that supersedes the host's built-in tool primitives with faster, more powerful versions. Its stdio MCP server gives agents a structured path for single CLI and executable calls plus local search primitives. It is not a shell, not a scripting runtime, and not a curated registry of every tool Marcus Markiewicz uses. It exposes these MCP tools:

- `schema` discovers how a target executable wants to be called.
- `run` executes a target executable with an argument vector and returns a compact JSON result.
- `operation-wait` waits for a durable operation handle handed off by any Atrium tool.
- `operation-cancel` cancels a durable operation only when its process tree is verified as Atrium-owned.
- `read` reads UTF-8 text files with deterministic line-range clamping.
- `find-files`, `grep`, and `grep-code` search local files through first-class MCP primitives backed by an in-process native search engine, a napi-rs addon embedding ripgrep's crates. The addon is the only search engine, so search fails hard when the addon is missing. `atrium doctor` reports the native-addon health check and fails when the addon is absent.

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
bun link
copilot mcp add atrium -- atrium mcp-server
```

At session start, Copilot launches the linked `atrium mcp-server` command as a stdio MCP server. Atrium registers its tool schemas through `@modelcontextprotocol/sdk`, then waits for MCP calls.

The local debug commands use the same path:

```powershell
atrium mcp-schema reflux
atrium mcp-run node -- --version
```

Those commands start `dist\server.js` through a real MCP client, call the MCP tool, and print the tool response. They exist to debug the server path without opening a new Copilot session. `mcp-run` follows a returned auto/background handle inside that same debug MCP server process until the operation reaches a terminal state or the local debug request timeout expires.

Atrium uses a recovering stdio transport for the default server path. It finds LF frame boundaries before applying the SDK's proven 10 MiB stdio budget to each frame body. LF is excluded; a terminal CR counts toward the body budget. Accepted frames are decoded by the SDK's public `deserializeMessage` function. Oversized frames release their retained body and continue through the non-packing `stream-json` grammar parser while Atrium retains only effective root `jsonrpc`, `method`, and `id` metadata. Duplicate root fields use JSON's last-value behavior. Method content is not retained. IDs retain up to 20 MiB of UTF-16 code units, derived from the 10 MiB encoded-frame budget, so escaped and lone surrogates keep their exact JSON identity. Structural depth is bounded by the number of opening/closing byte pairs that fit an admitted frame. Metadata outside these bounds is diagnosed without correlation, and processing resumes at the next LF. A valid supported request id receives one correlated `InvalidRequest` response with `data.code` set to `FrameTooLarge`. The complete error response must fit the SDK client's 10 MiB wire budget, including its ID and framing overhead; otherwise the ID is unsupported for correlation. Notifications, responses, malformed frames, and unsupported ids are diagnosed without a synthetic reply.

Recoverable frame output uses the writable stream's `highWaterMark`, write callback, and `drain` contract. When output applies pressure, Atrium pauses stdin and saves only the cursor into the current Node-supplied input chunk. It resumes that chunk before accepting later input, so a rejection flood cannot create an unbounded serialized-response queue. Input processing yields after each readable `highWaterMark` byte batch so other operations can progress. The resource bounds cover retained transport/parser state, not caller-owned messages, Node-supplied chunks, or total process heap. A recoverable frame fault does not close the connection. Input EOF, input destruction, output close, and broken write pipes remain terminal and settle pending sends once. Injected transports are used unchanged.

Transport diagnostics are a stable observability contract. Atrium emits `ATRIUM_TRANSPORT_CLOSE`, `ATRIUM_TRANSPORT_ERROR`, and `ATRIUM_SERVER_CRASH` lines on stderr only because stdout is reserved for MCP JSON-RPC. The error and crash lines now carry the underlying error detail, which is the error name and message collapsed to a single line, so an operator can see why a transport failed. Each crash line also records its origin, either `uncaughtException` or `unhandledRejection`. The lines never write to stdout and do not add stack traces, arguments, or paths beyond the error's own message. An `uncaughtException` emits its diagnostic synchronously and then exits non-zero. A recoverable `unhandledRejection` is logged loudly but does not exit, so the long-lived server and its stdio transport stay alive. Transport close still emits evidence only and does not reconnect or retry.

## Reliability contracts

- Durable operation snapshots are replaced atomically at `result.json`, so no temporary absence is exposed between writes. Persisted snapshots include `ownerPid` and `childPid`; run handoffs and `operation-wait` continue envelopes expose `childPid` when an owned subprocess exists. If the owner process exits, `operation-wait` performs terminal `OwnerProcessExited` recovery rather than leaving the handle indefinitely running.
- Search runtime failures return structured JSON error envelopes: `InvalidRoot` identifies an invalid search root, and `SearchError` identifies a native search failure. `run` file-input failures before process spawn use `InputFileError`.
- `atrium.run` resolves its default `cwd` from MCP client roots returned by `roots/list` and `notifications/roots/list_changed`, using `process.cwd()` only as a fallback.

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

Initial input support covers `args[]` and `stdin`. The `args` input accepts either a single value or an array of values; a lone value is treated as exactly one argument and is never split on whitespace.

## `schema` flow

`atrium.schema` answers: "What does this target tool say about its own invocation surface?"

It deliberately does not use a curated Atrium-side schema cache. The target executable is the source of truth.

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
     "stdout": { "file": "...\\stdout.txt", "bytes": 2683 }
   }
   ```

4. If `<tool> schema` fails or does not return JSON, run:

   ```text
   <tool> --help
   ```

5. If help succeeds, return bounded inline help plus full output paths:

   ```json
   {
     "ok": true,
     "tool": "reflux",
     "timingMs": 52,
     "source": "help",
     "text": "Usage: reflux ...",
     "stdout": { "file": "...\\stdout.txt", "bytes": 978 }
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
       "message": "...",

     },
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
in FIFO order for a slot. This limit is intentionally per-process, not
machine-wide; separate Copilot tabs can still have separate Atrium server
processes.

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
with that `operationId`. The handle exposes no timeout or wait knob; cancellation
is a separate `operation-cancel` request. Atrium keeps fixed server-side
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
cumulative byte counters that act as a liveness signal; they never
carry the child stdout, the child stderr, or a progress snapshot.
They also expose `childPid` when an owned subprocess exists.
The child output is delivered exactly once, in the terminal payload,
under its own inline output cap and `{file, bytes}` spill. A later
`operation-wait` waits for completion or the fixed request-safe
window; there is no progress-driven early return, so a chatty child
no longer shortens the budget. Once terminal it returns the snapshot
with `status:
"completed"`, `status: "failed"`, or `status: "cancelled"`, `completedAt`, and
the `result` or `error`.
It recovers from the persisted snapshot at `resultPath` when the handle is no
longer in server memory. The request-safe response budget does not change the
underlying operation lifetime: executable runs retain their fixed four-hour
timeout, while native searches retain their fixed 59-second timeout.

`operation-cancel` is strictly scoped to Atrium-owned process trees. It uses
the operation snapshot and `cancel.json` IPC to request termination, rechecks
ownership before acting, and is safe after the owner process exits. Terminal
operations return `alreadyTerminal`; unverified, unowned, or stale PIDs return
an error and are never killed. Cancellation does not fall back to caller-supplied
or otherwise unverified process IDs.

The local `atrium mcp-run` debug command exposes `--request-timeout-ms` because it
owns its MCP client. That option is only for local debugging. It reissues
`operation-wait` within its own process until the operation is terminal or the
budget expires. Long-lived agent hosts call `operation-wait` whenever they receive
a running or continue handle.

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

3. Acquire a slot from the in-memory execution queue unless that server was explicitly constructed with `executionQueue: false`.
4. Try to spawn the tool directly.
5. On Windows bare-name `ENOENT`, resolve with `where.exe`.
6. Cache the resolved path for the server process lifetime.
7. If the resolved target is an npm `.cmd` shim, try to read the shim and execute the underlying JavaScript entrypoint through `process.execPath`. This avoids the slower and noisier `shell: true` path when possible.
8. Capture stdout and stderr as buffers.
9. Release the execution queue slot in a `finally` path after the child process settles.
10. Materialize each non-empty output stream:

   - Omit empty streams.
   - Inline streams up to 8192 bytes.
   - Write larger streams under `%TEMP%\atrium\runs\<uuid>\` and return `{ "file": "...", "bytes": n }`.

11. Return a compact result with execution metrics:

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
     "stdout": { "file": "...\\stdout.txt", "bytes": 737 }
   }
   ```

Alongside this resolution and npm shim handling, the runner inspects the resolved tool basename before spawning. When it is a Python interpreter (`python`, `python3`, or `pythonX.Y`, with or without `.exe`) and the caller has not already passed `-X utf8`, the runner injects `-X utf8` ahead of the caller arguments. This forces the Python child to use UTF-8 for stdin and stdout instead of the Windows ANSI code page, so non-ASCII bytes survive a round trip through a Python child. The injection is argv-only and reads or writes no environment variable.

The MCP run surface adds `invocation: { tool, args, cwd? }` to these results and to initial handoff handles. It records the original caller values after scalar argument normalization, not resolved executable paths or injected arguments. File arguments remain `{ file }` references, and stdin is excluded. Direct argument values are disclosed without redaction. The surface enriches the completion promise before handing it to the background-run store, so terminal waits and persisted terminal snapshots retain `result.invocation`. Continue snapshots stay compact. MCP validation and file-input errors retain the SDK error format. The executable runner itself remains unchanged, including its results used for schema discovery.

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
`find-files`). The registry in `src\mcp\surfaces.ts` is the single source of
truth for each surface: it owns the tool registrations, the per-surface
instruction fragment, and the surface's tool names.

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
`resolveSurfaceSelection` validates a requested selection (rejecting unknown
names and any selection that drops `core`) and derives both the enabled
surfaces and their tool-name allowlist.

`atrium mcp-server --surface <names>` starts the server with a subset of
surfaces enabled, and the `atrium-mcp` entrypoint honors the same flag.
`atrium mcp-config --surface <names>` derives both the launch `args` and the
`tools` allowlist from that same selector, so the client-side allowlist is
always a subset of the tools the server actually registers. The default (no
`--surface`) keeps every surface enabled and emits today's `tools: ["*"]`
configuration unchanged.

### Delivering instructions to the model

Advertising the composed instructions at the MCP `initialize` handshake is
necessary but not sufficient: some hosts, including Copilot CLI, do not inject an
MCP server's `instructions` field into model context. Atrium therefore ships a
companion Copilot CLI extension in `extension\atrium.mjs` that composes the
exact same surface-tailored text. `onSessionStart` returns the full text,
`onUserPromptSubmitted` returns a bounded reminder and re-sends the full text on
every 20th prompt, and both hooks come from `createInstructionHooks` in
`src\mcp\extensionInstructions.ts` so the injection policy is unit tested
rather than duplicated in the extension file. This per-prompt hook still exists
so the guardrails survive host context compaction, so removing it would trade a
token cost for silent policy loss.

When the `search` surface is enabled, the composed `additionalContext` also
carries the explicit blocked-tool to primitive mapping: it names the direct
search tools that are off limits (`rg`, `grep`, `find`, and the rest) and maps
them to `atrium-find-files`, `atrium-grep`, and `atrium-grep-code`. Broadcasting
that mapping up front, rather than only after a raw search is denied, means the
pre-emptive guidance reaches the model before it reaches for a blocked tool
instead of one turn too late.

The extension reads the same `mcpServers.atrium.args` selection from
`mcp-config.json` that launches the server, so changing `--surface` re-tailors
the injected instructions with no separate coordination. The selection parsing
and composition are the pure functions in `src\mcp\extensionInstructions.ts`,
which reuse the surface registry so the injected text can never drift from what
the server advertises. Install the extension with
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
apart. The constant is gated on the search surface in both places. The decision logic
lives in `src\mcp\searchPolicy.ts` as the pure `evaluatePreToolUse` and
`evaluatePermissionRequest` functions, gated on the search surface through
`isSearchSurfaceEnabled`. Gating enforcement on the same surface that advertises
the primitives means a build with `search` disabled exposes no search verbs and
also blocks nothing, so the model is never stranded with no way to search. This
folds the former standalone `search-policy` extension into Atrium, so a single
extension now both advertises and enforces the policy and the separate extension
is removed.

## Source map

| File | Responsibility |
| --- | --- |
| `src\server.ts` | Composes advertised instructions and registers the enabled surfaces' tools from the surface registry. |
| `src\mcp\recoveringStdioTransport.ts` | Default MCP stdio transport: recoverable frame rejection, input/output backpressure, and terminal stream lifecycle. |
| `src\mcp\frameEnvelope.ts` | LF framing and bounded streaming envelope metadata used to correlate oversized request errors. |
| `src\mcp\surfaces.ts` | Surface registry: the single source of truth for tool registration, per-surface instruction fragments, the surface selector, and the tool-name allowlist. |
| `src\mcp\extensionInstructions.ts` | Pure `--surface` selection parsing and instruction composition shared with the Copilot CLI extension, reusing the surface registry. Exposes `isSearchSurfaceEnabled` so the extension can gate its search-policy deny hooks on the same surface that advertises the search primitives. |
| `src\mcp\searchPolicy.ts` | Pure search-policy decision logic (`evaluatePreToolUse`, `evaluatePermissionRequest`, and the blocking predicates) that the extension wires as surface-gated deny hooks, folding the former standalone search-policy extension into Atrium. |
| `extension\atrium.mjs` | Copilot CLI extension entry that injects the composed instructions as `additionalContext` at session start and on every 20th prompt, with a bounded reminder in between, since the host does not inject the MCP `instructions` field, and registers the surface-gated search-policy deny hooks. Kept outside `.github\extensions` so it loads only once as a user extension. |
| `scripts\install-extension-shim.mjs` | Installs the extension by writing a redirect shim into the personal Copilot extensions directory. |
| `src\core\executionQueue.ts` | In-memory max-concurrency limiter for child process starts. |
| `src\core\introspect.ts` | Implements `<tool> schema` then `<tool> --help` discovery. |
| `src\core\runner.ts` | Process spawning, shell denylist, Windows resolution, npm shim handling, timeout, stdout/stderr capture. |
| `src\core\artifacts.ts` | Materializes output buffers as inline strings or `{file, bytes}` values. |
| `src\core\readFile.ts` | Implements `read` text-file range clamping and non-content outcomes. |
| `src\core\search\` | In-process search for `find-files`, `grep`, and `grep-code`: request normalization, the napi-rs addon loader, and the file and content search runners. |
| `crates\atrium-search\` | Rust napi-rs addon embedding ripgrep's crates. It is the only search engine, so a missing prebuilt makes search fail hard. |
| `src\commands\mcpDebug.ts` | Local debug CLI commands that call Atrium through an MCP client. |
| `crates\atrium-cli\tests\bench\verbs.rs` | Latency benchmark for every MCP verb, with an A/B mode. |

## Non-goals

- No arbitrary shell command strings.
- No general scripting language.
- No curated command catalog inside Atrium.
- No attempt to hide or remove PowerShell. PowerShell remains for tasks that actually need shell semantics.
