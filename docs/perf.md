# Atrium CLI perf workflow for MCP verbs

Use the Atrium CLI with `--perf` to time one local call. Use the benchmark to measure MCP round trips over stdio.

## Rule of thumb

- Normal MCP output stays token-light and returns the usual structured result.
- The CLI adds a `perf` object to the regular response.
- Do not treat `--perf` as an MCP input or as a separate report-retrieval verb. It is a CLI-only investigation path that reruns the target operation once and prints a detailed report for that single operation.

## CLI workflow

1. Identify the exact MCP verb and arguments you want to investigate.
2. Rerun that operation through the Atrium CLI with `--perf`.
3. Read `perf.elapsedMs` for the local call.
4. Use the benchmark harness only when you want an aggregate suite view across multiple verbs or operations.

### Report fields

`perf.tool` names the tool, `perf.mode` is `in-process-native`, and `perf.elapsedMs` measures the time until dispatch returns. If the result is a running handle, this measures time to handoff, not time to completion.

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

`timingMs` measures the search itself. `perf.elapsedMs` includes dispatch overhead.

### `mcp-operation-wait`

```bash
atrium mcp-operation-wait <operationId> --perf
```

## How to interpret the results

- If the normal MCP response is enough for routing, keep using it.
- If you need latency details, queue behavior, and a trace for one operation, rerun that operation through the Atrium CLI with `--perf`.
- If you need a shared benchmark view across verbs, run the `verbs` benchmark.

This workflow is the one future Copilot CLI sessions should follow when they need to investigate Atrium MCP verb performance without reading source.
