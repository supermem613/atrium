# Atrium CLI perf workflow for MCP verbs

Use the Atrium CLI when you need a detailed trace for a single MCP verb. Future Copilot CLI sessions should rerun the target operation through the Atrium CLI with `--perf` instead of expecting a perf signal from normal MCP responses.

## Rule of thumb

- Normal MCP output stays token-light and returns the usual structured result.
- Detailed traces are CLI-only. The CLI `--perf` rerun emits the extra report alongside the regular response.
- Do not treat `--perf` as an MCP input or as a separate report-retrieval verb. It is a CLI-only investigation path that reruns the target operation once and prints a detailed report for that single operation.

## CLI workflow

1. Identify the exact MCP verb and arguments you want to investigate.
2. Rerun that operation through the Atrium CLI with `--perf`.
3. Read the CLI report for the single operation you just executed.
4. Use the benchmark harness only when you want an aggregate suite view across multiple verbs or operations.

### Report fields

The CLI `--perf` report preserves per-operation terminology and includes:

- `operationId`
- `startedAt` and `endedAt`
- `durationMs` and `elapsedMs`
- `concurrency`
- `cases[]` with `name`, `ok`, `elapsedMs`, and `timings`
- `totals.pass` and `totals.fail`
- `perOperation` with one entry for the operation you just reran

Treat this output as the detailed investigation report for one CLI rerun. It is not the benchmark harness's aggregate suite report.

## Benchmark usage

`crates/atrium-cli/tests/bench/verbs.rs` measures the MCP round trip of all eight verbs. It starts `atrium mcp-server`, sends JSON-RPC over stdio, and prints the median for each case.

```bash
cargo bench -p atrium-cli --bench verbs
```

The first run creates its fixtures in `target/tmp`. Later runs reuse them. A full run takes about 30 seconds.

### Compare two builds

Build the old version, copy its binary, and pass the copy as the baseline:

```bash
cargo bench -p atrium-cli --bench verbs -- --baseline path/to/old/atrium.exe
```

The benchmark alternates the two builds in each round, so a change in machine load affects both. It also compares the results of the two builds and exits with an error if they differ.

| Option | Effect |
| --- | --- |
| `--baseline <exe>` | Also measure this binary and print the ratio. |
| `--only <text,text>` | Run only the cases whose name contains one of the texts. |
| `--rounds <n>` | Server restarts for each build. Default 6. Cold cases take one sample in each round. |
| `--iterations <n>` | Samples for each warm case in each round. Default 10. |
| `--root <dir>` | Measure only the search verbs, on this directory. Use it to test a large repository. |
| `--query <text>` | The literal text to search for with `--root`. The default has no match, so every file is scanned. |
| `--json <path>` | Write the medians to a file. |

### Read the numbers

- Compare only numbers from the same run. Absolute values change with the machine and its load.
- Two copies of the same binary differed by up to 7% on cases above 1 ms, and by more on cases below 0.5 ms. Treat smaller differences as noise, or raise `--rounds`.
- The `-cold` cases start a new server for each sample. The operating system file cache is still warm.
- The operation cases need the fixed 10-second handoff. Exclude them with `--only` when you work on another verb.

### Cost in the test suite

`cargo test --workspace --all-targets` also runs this binary, without the `--bench` flag. That run uses a small fixture, takes one sample for each case, and skips the operation cases. It checks that every case still works and takes less than one second. It does not check any time, so it cannot fail because a machine is slow.

## Examples

### `mcp-run`

```bash
atrium mcp-run node --perf -- --version
```

### `mcp-read`

```bash
atrium mcp-read /tmp/file.txt --perf
```

### `mcp-grep`

```bash
atrium mcp-grep /tmp --query alpha --max 5 --perf
```

Search reruns accept the same scope controls as their MCP verbs. Use `--query`, `--regex`, `--glob`, and `--exclude` when those arguments shaped the original request. `mcp-find-files` also accepts `--exclude`.

Search traces separate the in-process native operation into a timed `search` span and a timed `normalize` span. No child process is created, so the search and normalize span timings are the only search clocks. They are enabled only for CLI `--perf` reruns. Normal MCP search and CLI search without `--perf` do not calculate or return them.

### `mcp-operation-wait`

```bash
atrium mcp-operation-wait <operationId> --perf
```

## How to interpret the results

- If the normal MCP response is enough for routing, keep using it.
- If you need latency details, queue behavior, and a trace for one operation, rerun that operation through the Atrium CLI with `--perf`.
- If you need a shared benchmark view across verbs, run the `verbs` benchmark.

This workflow is the one future Copilot CLI sessions should follow when they need to investigate Atrium MCP verb performance without reading source.
