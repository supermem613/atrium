# atrium

> Copilot CLI extension that supersedes built-in tool primitives with faster, more powerful versions out of the box.

Atrium v3.1.0 is a native Rust MCP server and CLI binary (`atrium`) with an in-process parallel search engine, SIMD file reader, cached schema introspector, and zero Node.js server dependency. Its MCP server exposes eight tools:

- `atrium.schema`: discover a tool's invocation shape by asking the tool itself.
- `atrium.run`: run a named CLI or executable with structured args and JSON results.
- `atrium.operation-wait`: wait for a durable operation by id, handed off by any Atrium tool.
- `atrium.operation-cancel`: cancel an Atrium-owned subprocess tree for a durable operation.
- `atrium.read`: read a UTF-8 text file with deterministic line-range clamping and byte paging.
- `atrium.find-files`, `atrium.grep`, `atrium.grep-code`: search files through in-process parallel Rust primitives.

Large stdout/stderr and read content are written to temp files and returned as paths, so agents do not dump large text into the conversation context.

Atrium is for **single CLI/executable calls**. It is not a shell replacement and it does not execute arbitrary shell strings. Shell binaries (`pwsh`, `powershell`, `bash`, `cmd`, `sh`, `zsh`) are denied so agents keep structured args instead of falling back to shell command text.

## Why Atrium exists

Copilot CLI on Windows often wraps simple CLI calls in PowerShell. That adds process startup cost, quoting risk, noisy stdout/stderr, and retry loops. Atrium gives the agent a persistent MCP server that:

- runs the executable directly from structured args
- resolves Windows npm shims to their underlying Node entrypoint where possible
- supports `{ "file": "..." }` input values for UTF-8 file content in `args[]` and `stdin`
- accepts `args` as a single value or an array of values; a lone value becomes exactly one argument and is never shell-split, so the `{file}` variant and the no-shell rule still hold
- returns stdout/stderr and read content with a fixed heuristic: empty omitted when applicable, 1-8192 bytes inline, larger output as `{ "file": "...", "bytes": n }`
- returns routing fields plus the original invocation in MCP run results: `ok`, `tool`, `timingMs`, `invocation`, stdout/stderr, and errors
- limits one MCP server process to 4 concurrent child executions and reports queue metrics in run results
- discovers tool schemas by trying `<tool> schema`, then falls back to `<tool> --help`
- reports structured JSON error envelopes for search runtime failures (`InvalidRoot`/`SearchError`) and pre-spawn run file failures (`InputFileError`)
- recovers dead-owner operation waits with terminal `OwnerProcessExited` status while preserving `ownerPid` and `childPid`
- follows MCP client roots for `atrium.run`'s default working directory, via `roots/list` and `notifications/roots/list_changed`, with `process.cwd()` fallback
- keeps PowerShell available only for real scripting, control flow, pipelines, and interactive commands

Current benchmark signal on Marcus's Windows machine:

| Command | Direct executable median | PowerShell-wrapped median | Atrium MCP median |
| --- | ---: | ---: | ---: |
| `node --version` | 57.0 ms | 339.8 ms | 45.7 ms |

Interpretation: persistent Atrium MCP calls are effectively direct-spawn speed and materially faster than wrapping single CLI calls through PowerShell.

## Quick start

```bash
git clone https://github.com/supermem613/atrium.git ~/repos/atrium
cd ~/repos/atrium
cargo install --path crates/atrium-cli --force
atrium --version
atrium doctor --json
```

From the repository root, build, install, and test with Cargo:

```bash
cargo build --release --locked
cargo install --path crates/atrium-cli --locked --bin atrium --force
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
```

On Windows, stop active Atrium processes before reinstalling if they hold the installed executable open. The optional Linux check is `cargo check --workspace --all-targets --target x86_64-unknown-linux-gnu --locked`.

Requires a Rust toolchain (`cargo`). All MCP server surfaces, search primitives, SIMD file reading, and CLI subcommands compile into one native `atrium` binary. Run `atrium doctor` to verify runtime health and temp-artifact write access.

## Commands

```bash
atrium --help
atrium --version
atrium doctor          # health check (use --json for machine output)
atrium schema          # machine-readable command catalog
atrium schema --summary
atrium mcp-config      # MCP config JSON for Copilot CLI
atrium mcp-server      # stdio MCP server entrypoint
atrium mcp-server --surface core,read # enable a subset of surfaces (core is required)
atrium mcp-schema reflux # debug MCP schema in-process
atrium mcp-run node -- --version
atrium mcp-operation-wait <operationId>
atrium mcp-operation-cancel <operationId>
atrium install-plugin   # install the Atrium agent, skill, and native MCP config
atrium update          # pull with sd or git and rebuild via cargo install
```

## Connect to Copilot CLI

Install the native binary first:

```bash
cargo install --path crates/atrium-cli --force
```

Register globally:

```powershell
copilot mcp add atrium -- atrium mcp-server
```

Install the self-contained Copilot CLI extension shim:

```powershell
node scripts/install-extension-shim.mjs
```

Or inspect the JSON config Atrium emits:

```bash
atrium mcp-config
```

To install the Copilot plugin package once, build Atrium and run:

```bash
atrium install-plugin
```

The command invokes `copilot plugin install` for the local `.github/plugin` directory and writes a native `atrium mcp-server` configuration. Run `atrium update` after pulling changes to rebuild Atrium and reinstall the binary.

## Surfaces

Atrium's tools are grouped into surfaces: `core` (`schema`, `run`,
`operation-wait`, `operation-cancel`), `read` (`read`), and `search` (`grep`, `grep-code`,
`find-files`). By default every surface is enabled.

Enable a subset with `atrium mcp-server --surface <names>`, a comma-separated
and repeatable list. `core` is always required. The instructions Atrium
advertises are composed from only the enabled surfaces and are sent once at the
MCP `initialize` handshake, so changing the enabled surfaces takes effect on the
next server start. The `atrium-mcp` entrypoint honors `--surface` identically.

Each surface also advertises its own behavioral guardrails, not just its tool contract. The `read` surface carries read-safety guidance and the `search` surface carries search-safety guidance, so disabling a surface removes both its tools and its guardrails from the advertised instructions. This keeps the advertised guidance fine-tuned to exactly the functionality Atrium exposes.

`atrium mcp-config --surface <names>` derives its output from the same
selection: with no `--surface` it emits today's `tools: ["*"]`; for a restricted
selection it emits the `--surface` launch argument and a `tools` allowlist
limited to the enabled surfaces' tools, so the client-side allowlist is always a
subset of what the server registers.

Ignore-aware searches exclude `.git` and `.sd` by default. Replace those
repository metadata exclusions with repeated
`--search-repository-exclude <pattern>`
arguments on `atrium mcp-server`, `atrium-mcp`, or `atrium mcp-config`.
Call-specific `exclude` patterns extend the configured defaults.
`grep-code` also always skips `node_modules`, `dist`, `build`, `target`, `.next`,
`coverage`, `.cache`, and `.copilot` directories. `grep` and `find-files` still
search them.

```bash
atrium mcp-config --surface core,read
atrium mcp-config --search-repository-exclude "**/.git/**" --search-repository-exclude "**/.sd/**"
```

## Always-on instructions extension

The MCP `instructions` composed above are advertised at the `initialize`
handshake, but some hosts (including Copilot CLI) do not inject that field into
model context. Atrium ships a companion Copilot CLI extension that composes the
same surface-tailored text. The full text is injected at session start and
re-sent on every 20th prompt, and a bounded reminder under 800 characters
carries the non-negotiable rules on the prompts in between, so the guardrails
survive context compaction without re-paying the full block every turn. When
the `search` surface is enabled, that injected text includes the explicit
search-tool to primitive mapping, so the model learns to reach for
`atrium-grep`, `atrium-grep-code`, and `atrium-find-files` instead of `rg`,
`grep`, or `find` before it is ever denied.

Install it once:

```bash
node scripts/install-extension-shim.mjs
```

This writes a redirect shim into `~/.copilot/extensions/atrium/` that imports the
extension from this repo, so rebuilding the repo updates the injected
instructions with no reinstall. The extension reads the same `--surface`
selection from `mcp-config.json` as the server, so the injected guardrails always
match the surfaces the server exposes.

When the `search` surface is enabled the same extension also enforces the search
policy: it registers deny hooks that reject raw `rg`, `grep`, `git grep`, `find`,
`findstr`, `xray`, and `Select-String` use, shell commands that call those
binaries, and `atrium run` calls that spawn a raw search binary, steering the
model back to `atrium-find-files`, `atrium-grep`, and `atrium-grep-code`.
Enforcement is gated on the search surface, so a build without `search` exposes
no search verbs and blocks nothing. This replaces the former standalone
search-policy extension, which is no longer needed.

## Debug the MCP locally

The `mcp-*` commands call Atrium through a real local MCP client, matching the path Copilot CLI uses.

```bash
atrium mcp-schema node
atrium mcp-run node -- --version
atrium mcp-run node --stdin-file C:\temp\stdin.txt -- -e "process.stdin.pipe(process.stdout)"
atrium mcp-run node -- -e "setTimeout(() => console.log('done'), 90000)"
atrium mcp-operation-wait <operationId>
atrium mcp-operation-cancel <operationId>
```

## Search MCP tools

Atrium's MCP server exposes `find-files`, `grep`, and `grep-code` as first-class MCP tools backed by Atrium's in-process native search engine, which embeds ripgrep's crates. The addon is the only search engine, and search fails hard when no prebuilt addon is available for the platform. `grep` and `grep-code` take a `root` plus a `query` that is one pattern or an array of patterns to match any of; set `regex` true to treat the patterns as regular expressions instead of literal text, and pass an optional `path` to restrict a content search to a single file. `find-files` accepts `root` plus `glob`, `exclude`, `max`, and `all`, exposes `glob` for path discovery, and does not expose a `type` option. For positive globs, native search starts at their shared complete literal directory prefix when that prefix is safe beneath `root`; basename-only, absolute, parent-traversal, unsafe, or non-common patterns fall back to `root`. Filtering remains relative to the requested root, returned paths remain root-relative, and `all: true` includes generated folders. The native `max` option is the produced-result cap: the search stops after producing `max` matches or paths, truncation is surfaced in warnings, and `max` does not bound files visited or work for sparse or zero-match searches. Lower `max` is only useful when enough results are already being produced to reach the cap; otherwise narrow the query, glob, or path. There is no `find-code` tool; use `find-files` for path discovery.

`grep` and `find-files` include hidden and gitignored files. To keep generated files out of the results, two broad searches skip generated folders: every `find-files` call, and a `grep` call whose `glob` matches only code extensions, such as `**/*.rs` or `*.{ts,tsx}`. Skipped are `node_modules`, repository metadata, and build output such as `target/` when Git ignores it. `warnings` names the skipped build and vendor folders. Atrium searches them when `root` or `glob` names one, when nothing else matches, or when `all` is `true`. See [Generated folders](docs/search-primitives.md#generated-folders). `grep-code` is ignore-aware and skips hidden, gitignored, and vendor files. Prefer `grep-code` for symbols, APIs, tests, command handlers, error strings, and docs related to code. Use `grep` for broad filesystem content or generated and dependency artifacts.

```json
{
  "name": "grep",
  "arguments": {
    "root": "C:\\repo",
    "query": "TODO",
    "glob": "**/*.{ts,md}",
    "max": 20
  }
}
```

These are MCP tools, not standalone CLI subcommands. The `atrium schema` command remains the catalog for Atrium's CLI commands. See [Search primitives](docs/search-primitives.md) for complete request, result, and long-running handle shapes.

## Read MCP tool

`atrium.read` reads UTF-8 text files by 1-based line range. It clamps ranges instead of failing when the requested end goes past EOF, and the returned `range` plus `meta.totalLines` is the complete paging signal.

```json
{
  "ok": true,
  "path": "C:\\repo\\src\\server.ts",
  "timingMs": 2,
  "range": [2, 3],
  "meta": { "totalLines": 3, "bytes": 14 },
  "content": "two\nthree\n"
}
```

For large ranges, `content` uses the same file-value contract as command output:

```json
{
  "ok": true,
  "path": "C:\\repo\\large.txt",
  "timingMs": 6,
  "range": [1, 500],
  "meta": { "totalLines": 900, "bytes": 50000 },
  "content": { "file": "C:\\Users\\...\\content.txt", "bytes": 12000 }
}
```

Expected non-content outcomes return `ok:false` with `status` and `hint`, for example `not-found`, `unsupported`, or `invalid-args`. Successful reads do not include separate EOF or adjustment flags because `range` and `meta.totalLines` already carry that information. See [Read primitive](docs/read-primitive.md) for the complete contract.

MCP callers can use the same compact file-value contract for inputs and outputs:

```json
{
  "tool": "gh",
  "args": ["issue", "create", "--body", { "file": "C:\\temp\\body.md" }],
  "stdin": { "file": "C:\\temp\\stdin.txt" }
}
```

Small stdout/stderr and read content up to 8192 bytes are returned inline as strings. Larger output is returned as `{ "file": "...", "bytes": n }`.

MCP run results disclose the original executable and argument vector in `invocation`, so the expanded Copilot CLI result shows argument values even when its input header shows only an item count:

```json
{
  "invocation": {
    "tool": "gh",
    "args": ["issue", "create", "--body", { "file": "C:\\temp\\body.md" }]
  }
}
```

`invocation` also includes `cwd` when supplied. A single argument becomes a one-item array; omitted arguments become `[]`. Direct arguments are not redacted, including credentials supplied as arguments. File references remain references: resolved file contents and stdin are not echoed. Treat returned results and persisted operation artifacts accordingly. This is the caller's invocation, not the resolved executable path or any arguments Atrium injects internally.

Inline results and returned execution failures include `invocation`. An initial running handle includes it too, and the final `operation-wait` response preserves it inside `result.invocation`. Continue responses retain their existing compact shape. MCP input-validation and file-input errors retain the SDK error format. Search results and schema-discovery subprocess results do not gain this field.

`atrium.run` and the search MCP tools have one execution behavior. They return the normal result when the work completes inside the fixed 10-second request-safe response budget. If the work is still running when that budget expires, Atrium returns a durable `operationId`, a `resultPath`, and a prescriptive `nextCheck` object. `nextCheck` names exactly what to call next: the `atrium.operation-wait` tool with that `operationId`. Call `atrium.operation-wait`, then repeat while it returns `status: "continue"`. Each `operation-wait` call uses the same fixed 10-second response budget. Running and continue payloads may include bounded cumulative stdout, stderr, and a progress snapshot, and run handoffs plus continue responses expose `childPid` when an owned subprocess exists. The terminal completed response still preserves the final complete result. Each progress update uses a monotonic revision, so a later `operation-wait` waits for completion, a newer progress revision, or the fixed request-safe window rather than spinning on the same snapshot. Terminal waits return `status: "completed"`, `"failed"`, or `"cancelled"` with the final `result` or `error`. `atrium.operation-cancel` (CLI: `atrium mcp-operation-cancel <operationId>`) terminates only Atrium-owned process trees and returns `alreadyTerminal` or an error instead of killing unverified PIDs. Agents do not control operation or wait timeouts: executable runs retain their fixed four-hour timeout, while native searches retain their fixed 59-second timeout.

Do not use fixed waits in the parent to poll Atrium. After the first
`operationId` handoff, if the `atrium-waiter` plugin agent is available,
start exactly one background waiter and give it `operationId`, `resultPath`,
the objective, the expected result shape, and an observation budget. The waiter
reissues `operation-wait` until it reaches terminal, failed, or its own budget;
it never reruns the original command. The parent consumes the result once and
continues independent work.

There is no caller-configurable polling interval. The initial run and each
`operation-wait` use the fixed 10-second response budget, while
`nextWaitAfterMs` is 0. Direct `operation-wait` calls remain the fallback when
the waiter agent is unavailable or lost.

All target executable calls share one in-memory execution queue per Atrium MCP server process, including `atrium.run` and `atrium.schema` discovery probes. The default queue allows multiple concurrent child executions. Additional calls wait for a slot before spawning the child process. Background runs count against the queue until their child process completes, so background work cannot accumulate unbounded child processes. The queue is intentionally per-process, not machine-wide; separate Copilot tabs can still have separate Atrium server processes.

Run metrics include queue fields for dogfooding and tuning:

```json
{
  "metrics": {
    "queueLimit": 4,
    "queueWaitMs": 0,
    "queueDepthAtEnqueue": 0,
    "queueActiveAtEnqueue": 0,
    "queueActiveAtStart": 1
  }
}
```

The server and runner accept an `executionQueue` option for tests and local rollback. Passing `executionQueue: false` disables the limiter for that server instance.

The local `atrium mcp-run` debug command reissues `operation-wait` within the same debug MCP server process until the operation reaches a terminal state or its `--request-timeout-ms` budget expires. Use `atrium mcp-operation-wait` for handles created by a long-lived MCP server such as Copilot CLI.

For performance checks:

```bash
cargo bench -p atrium-cli --bench verbs
```

For the CLI-driven workflow for investigating a single MCP verb's performance, see [docs/perf.md](docs/perf.md).

## Questions and tasks it can handle

- "What commands does atrium expose for agents?"
- "Is my local environment healthy enough to run atrium?"
- "Show me the exact schema or help text before I automate against this CLI."
- "Which commands are read-only and which ones mutate state?"

## Conventions

- **Lean deps.** Runtime deps stay small. Atrium adds `@modelcontextprotocol/sdk`
  because MCP hosting is the product surface.
- **Registry first.** `src/registry.ts` is the command source of truth for
  `schema`, docs, help examples, and generated skills.
- **`doctor` first.** Every CLI ships a `doctor` command that returns
  `CheckResult[]` (name, ok, detail, hint). Hints carry remediation text.
- **`schema` first.** Atrium asks target tools for a `schema` command first and
  falls back to `--help` only when the tool has no machine-readable schema.
- **`--json` everywhere.** Any command that produces output supports
  `--json` for machine-readable mode.
- **Semantic verbs.** Product/API CLIs expose stable intent-level commands
  instead of raw HTTP, raw exec, or request-template passthrough.
- **Shell denylist.** Atrium is default-open for executables, but denies shell
  binaries (`pwsh`, `powershell`, `bash`, `cmd`, `sh`, `zsh`) because shell-as-tool
  defeats the structured-args premise.
- **Plan → preview → confirm → apply** for any command that mutates state on
  disk or remote. Silent auto-apply is an anti-pattern.

## Development

```bash
bun run build               # build the project and compile the native addon if it is missing, then emit dist/
bun run build:native        # force-rebuild the native search addon (cargo)
bun run lint                # run the ESLint, src type-check, and test type-check suites
bun run lint:eslint         # lint src/ and test/
bun run lint:src            # type-check src/
bun run lint:test           # type-check test/
bun test                    # full suite (bunfig harness → node test/run.mjs)
bun run test                # full suite via node test/run.mjs
bun run test:unit           # unit tests only
bun run test:integration    # integration tests only
# Filtered paths: bun run test -- "test/unit/foo.test.ts"
# Do not pass suite paths to bare `bun test`; Bun treats them as its own filters.
cargo bench -p atrium-cli --bench verbs   # measure every MCP verb, see docs/perf.md
bun run clean               # remove dist/
```

CI runs on Ubuntu + Windows via GitHub Actions (`.github/workflows/ci.yml`),
with an addon cache for the native addon. The cache key covers the platform,
the Rust toolchain version, and the native addon crate inputs; only an exact
key match restores it, and on a hit `bun run build` can skip the native
compile.

The test runner (`test/run.mjs`) still runs each test file in its own child
process, one file at a time on purpose. Serial execution keeps the
timing-sensitive perf and background-run tests stable on the 4-core Windows CI
runners, where running files in parallel oversubscribed the CPU and made them
flake. Each child gets a sandboxed `HOME` so tests cannot read your real
`~/.atrium/` state; set `ATRIUM_TEST_REAL_HOME=1` to opt out. The
machine-readable report written to `test-results/atrium-tests.json` includes
`wallClockMs`, `durationMs`, `concurrency`, `slowestFiles`, and
`slowestTests`. On the console a passing run prints one summary line,
`# PASS tests=<n> files=<n> pass=<n> fail=<n> durationMs=<ms>`, followed by the
slowest files and slowest tests; pass `--slowest-count <n>` to change how many
of each are listed. Per-file TAP is captured for every file but replayed only
for files that fail, so a failure stays fully diagnosable without making a green
run scroll. Pass `--verbose` to replay the TAP for passing files too. Failed
files, budget violations, and the GitHub `::error` annotations always print.
The mcpDebugAllVerbsPerf contract now covers the in-process
payload-shape assertions for every verb plus two serialized `dist/cli.js`
smoke tests, and it is gated by the launch-count test backed by
`test/helpers/cliLaunchBudget.ts`. Suite wall-clock on a shared machine is
highly variable, with identical code measuring anywhere from roughly 50s to
roughly 100s, so that gate counts process launches instead of wall-clock time. Per-test time budgets still live in
[`test/perf-budgets.json`](test/perf-budgets.json): the mcpDebugAllVerbsPerf
suite no longer carries a bespoke entry there and now falls under
`defaultTestMs`, the branch that was taken. The runner also enforces
`slowThresholdMs` and per-test `maxMs` overrides matched by `file` and
`nameIncludes`; a test that exceeds its budget fails the run. Every run writes a
machine-readable report to `test-results/atrium-tests.json`; CI uploads
`test-results/` on failure and emits inline `::error` annotations for failing
tests.

Architecture details: [docs/architecture.md](docs/architecture.md).

## Project structure

```
src/
  cli.ts              # Entry point — Commander.js program
  server.ts           # stdio MCP server entry point
  registry.ts         # Command catalog for schema/docs/skill parity
  core/               # executable runner, queue, artifacts, denylist, in-process search
  mcp/                # MCP result formatting
  commands/           # One file per CLI command
crates/
  atrium-search/      # Rust napi-rs native search addon (embeds ripgrep crates)
docs/
  architecture.md # Internal execution, schema discovery, and artifact flow
  read-primitive.md # MCP read contract and range behavior
  search-primitives.md # MCP search contract and result shapes
scripts/
test/
  run.mjs             # Cross-platform parallel test runner (HOME-sandboxed)
  perf-budgets.json   # Per-test time budgets enforced by the runner
  tsconfig.json       # Test type-check config
  unit/               # Unit tests (*.test.ts)
  integration/        # Integration tests (*.test.ts)
```

## License

MIT
