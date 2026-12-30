# atrium

> Copilot CLI extension that supersedes built-in tool primitives with faster, more powerful versions out of the box.

Atrium v3.2.0 is a native Rust MCP server and CLI binary (`atrium`) with an in-process parallel search engine, SIMD file reader, cached schema introspector, and zero Node.js server dependency. Its MCP server exposes eight tools:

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
- accepts one `args` value or an array of values and never splits a single value into multiple arguments
- returns stdout/stderr and read content with a fixed heuristic: empty omitted when applicable, 1-8192 bytes inline, larger output as `{ "file": "...", "bytes": n }`
- returns routing fields plus the original invocation in MCP run results: `ok`, `tool`, `timingMs`, `invocation`, stdout/stderr, and errors
- limits one MCP server process to 4 concurrent child executions and reports queue metrics in run results
- discovers tool schemas by trying `<tool> schema`, then falls back to `<tool> --help`
- reports structured JSON error envelopes for search runtime failures (`InvalidRoot`/`SearchError`) and pre-spawn run file failures (`InputFileError`)
- recovers dead-owner operation waits with terminal `OwnerProcessExited` status while preserving `ownerPid` and `childPid`
- uses MCP client roots for `atrium.run`'s default working directory and falls back to the server's working directory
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
cargo install --path crates/atrium-cli --locked --force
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

In `mcp-run`, use `--` after the tool name to pass all following arguments to the child unchanged. Put Atrium options before the separator. To pass a literal `--` to the child, use `-- --`.

## Connect to Copilot CLI

Install the native binary first:

```bash
cargo install --path crates/atrium-cli --locked --force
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
next server start.

Each surface also advertises its own behavioral guardrails, not just its tool contract. The `read` surface carries read-safety guidance and the `search` surface carries search-safety guidance, so disabling a surface removes both its tools and its guardrails from the advertised instructions. This keeps the advertised guidance fine-tuned to exactly the functionality Atrium exposes.

`atrium mcp-config` emits `tools: ["*"]` by default. With `--surface <names>`,
it emits the `--surface` launch argument and lists only the tools in the
selected surfaces.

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

The Rust binary runs all three search tools in process. Use `grep` or `grep-code` with a `root` and a `query` to match any of one or more patterns. Patterns are literal unless `regex` is true. Set `path` to search one file.

Use `find-files` to list paths under `root`. It accepts `glob`, `exclude`, `max`, and `all`, but not `type`. If positive globs share a safe directory prefix under `root`, the search starts there. Filters and results stay relative to `root`.

`max` limits matches or paths returned, not files visited. Check `warnings` for truncation. To speed up a search with few or no matches, narrow the query, glob, or path.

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

`invocation` includes `cwd` when supplied. A single argument becomes a one-item array. Omitted arguments become `[]`. Direct arguments are not redacted, including credentials supplied as arguments. File references remain references. Atrium does not echo resolved file contents or stdin in `invocation`. The field records the caller's command, not the resolved executable path or arguments Atrium injects internally.

Inline results, execution failures, file-input errors, and the initial running handle include `invocation`. Save the initial handle if you need the invocation later. Search results and schema discovery do not include this field.

`atrium.run` and the search tools return the result if the work finishes within 10 seconds. Otherwise, Atrium returns a durable `operationId`, a `resultPath`, and a `nextCheck` object. Call `atrium.operation-wait` with that `operationId` and repeat while the status is `continue`. Each wait lasts up to 10 seconds.

Running and continue responses can include `childPid` and cumulative byte counts, not partial output. Terminal waits return `completed`, `failed`, or `cancelled` with the final `result` or `error`. `atrium.operation-cancel` (CLI: `atrium mcp-operation-cancel <operationId>`) terminates only Atrium-owned process trees. Executable runs have a 24-hour timeout and native searches have a 59-second timeout.

Do not use fixed waits in the parent to poll Atrium. After the first
`operationId` handoff, if the `atrium-waiter` plugin agent is available,
start exactly one background waiter and give it `operationId`, `resultPath`,
the objective, the expected result shape, and an observation budget. The waiter
reissues `operation-wait` until the operation ends or the budget expires.
It never reruns the original command. The parent consumes the result once and
continues independent work.

There is no caller-configurable polling interval. The initial run and each
`operation-wait` use the fixed 10-second response budget, while
`nextWaitAfterMs` is 0. Direct `operation-wait` calls remain the fallback when
the waiter agent is unavailable or lost.

Each Atrium MCP server process has its own queue for `atrium.run` and `atrium.schema` probes. The queue allows four concurrent child processes by default. Background runs keep their slots until the child exits. Separate Copilot tabs can have separate server processes.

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

The local `atrium mcp-run` command dispatches once in process. Use a long-lived MCP server for work that can outlast the initial response. Use `atrium mcp-operation-wait` to inspect handles from that server.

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

## Development

Run these checks from the workspace root. Rust builds the server and CLI.
The extension syntax check and CLI integration tests also require Node.js.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --all-targets --locked
node --check extension/atrium.mjs
lawgiver test .lawgiver/laws
lawgiver enforce
```

[CI](.github/workflows/ci.yml) runs the locked workspace tests with Clippy on
Ubuntu and Windows. To run just the CLI and MCP integration tests, use
`cargo test --locked -p atrium-cli --test mcp_parity`.

Architecture details: [docs/architecture.md](docs/architecture.md).

## Project structure

```
crates/
  atrium-cli/
    src/commands/     # CLI commands and schema
    src/mcp/          # Stdio server, tool definitions, and dispatch
    tests/            # Integration tests and paired benchmark
  atrium-core/src/    # Runner, queue, operations, file reads, and search
docs/                 # Architecture, tool contracts, and performance
extension/            # Copilot CLI extension
scripts/              # Extension installer
```

## License

MIT
