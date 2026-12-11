import { describe, it } from "node:test";
import { strict as assert } from "node:assert";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { createAtriumServer } from "../../src/server.js";
import { composeInstructions, createSurfaces, surfaceOrder } from "../../src/mcp/surfaces.js";
import type { SearchClientLike } from "../../src/core/search/types.js";

// Deps stub for registry introspection. Tool names and instruction fragments do
// not depend on these values, and no handler is invoked by the meta-tests, so a
// never-called search client is sufficient.
const introspectionDeps = {
  executionOptions: {},
  backgroundHandoffAfterMs: 45_000,
  waitTimeoutMs: 59_000,
  searchClient: { run: async () => ({}) } as unknown as SearchClientLike,
};

// Independent oracle for the supported MCP initialize instructions. Intentional
// contract changes must update this literal while preserving byte equality.
// CI run 45057496124 caught the stale direct-wait-only oracle after the waiter
// contract changed.
const GOLDEN_DEFAULT_INSTRUCTIONS = [
  "Atrium runs named CLIs and executables with structured JSON results. It is not a shell.",
  "",
  "Hard rules, enforced by the server:",
  "1. Shells are denied. Do not pass pwsh, powershell, bash, cmd, sh, or zsh as tool. Call the target binary directly with an args vector. Never pass a single shell command string.",
  "2. There is one execution behavior. Every run and search starts, waits briefly, then returns the result if it finished, otherwise returns a durable operationId. A handoff is not an error.",
  "",
  "Availability and authority:",
  "- MCP exposure is the authority. When Atrium tools are exposed in the callable tool list, call them directly and do not rediscover them with tool search, extension reload, or auxiliary lookups.",
  "- Atrium tools may be deferred or absent from the initial callable set. Investigate availability only when an actual call is not callable or fails as unavailable. Never treat Atrium as a built-in tool.",
  "",
  "Handoff contract:",
  "- When a tool returns status running with an operationId, it also returns a nextCheck object naming exactly what to call next: the operation-wait tool with that operationId.",
  "- Use operation-cancel to terminate a durable Atrium-owned background operation and its process tree. It returns alreadyTerminal when the operation is already finished and returns an error without killing unverified PIDs.",
  "- Run handoffs and operation-wait continue envelopes include childPid when an owned subprocess exists.",
  "- Atrium hands off after a fixed 10-second request-safe wait. Each operation-wait call waits up to 10 seconds and may return status continue with mustReissueWait true and nextWaitAfterMs 0. There is no caller-configurable polling interval.",
  "- At the first running or continue handoff, do not occupy the parent with repeated operation-wait calls. If the atrium-waiter plugin agent is available in this session, start exactly one background waiter and give it operationId, resultPath, objective, expected result shape, and an observation budget.",
  "- The waiter owns operation-wait, returns only terminal evidence or waiter_timeout, never reruns the original command, and notifies the parent once. The parent continues independent work and does not fixed-poll Atrium or read_agent.",
  "- If no atrium-waiter agent is available, use direct pull fallback: call operation-wait until terminal, while keeping the first terminal result as authority.",
  "- Never report success from a still-running handle. Never rerun work merely to redeliver a terminal result.",
  "",
  "Value contract:",
  "- A plain string argument or stdin is used literally.",
  "- An object {file: path} is replaced with the UTF-8 contents of that file.",
  "- A tool result is itself either an inline value or an object {file, bytes}; read that file to get the full content when it is too large to inline.",
  "- Use the schema tool to discover a CLI invocation shape instead of scraping help through a shell.",
  "",
  "Tool selection and honesty:",
  "- Prefer this server for running named CLIs and binaries over a separate shell tool. Use a raw shell only for ad-hoc scripting, control flow, pipes, or interactive processes.",
  "- When these tools are exposed, call them directly and never claim a call happened without an actual tool result. Never invent a tool or verb name.",
  "- An object {file: path} used as stdin must point at a file that already exists on disk. Write generated content to disk first, or pass it inline.",
  "- Do not post-process a file-backed tool result through a separate shell. Read it with the read tool, or rerun the producing command with narrower output.",
  "",
  "Repository inspection default:",
  "- When the matching Atrium surfaces are exposed, use them first for repository inspection: search to discover paths or content, then read exact files with the read tool. Do not use a shell or host built-in file reader for the same job when the matching Atrium primitive is callable.",
  "- Call an exposed Atrium tool directly. If the needed Atrium tool is deferred, use the host tool-search mechanism to surface that exact tool, then call it. Instructions cannot register tools; if its surface is absent or remains unavailable, use a fallback only for the specific unsupported operation.",
  "",
  "Read contract:",
  "- The read tool takes a path plus optional startLine/endLine or count for line-mode reads, or startByte/countBytes with an optional snapshot for byte-mode paging. Line numbers are 1-based and positive.",
  '- Prefer separate line fields, for example {"path":"file.txt","startLine":2,"endLine":3}. startLine also accepts [start, end] as an inclusive range of exactly two positive integers in ascending order. Do not combine that range with endLine or count.',
  "- A successful read returns ok, path, range, meta, content, and nextRead. nextRead is nullable: null means no continuation, otherwise it is the next request to issue.",
  "- If a line-mode selection is oversized, keep the materialized artifact in content and return nextRead targeting content.file with startByte 0, countBytes 8192, and snapshot. Callers follow the continuation in byte mode against the materialized artifact, reconstruct only from page content strings, and stop when nextRead is null.",
  "- Issue a nextRead continuation by passing its path, startByte, countBytes, and snapshot back to this read tool. There is no separate continuation tool, and nextRead does not name one.",
  "- The top-level path/range/meta continue to describe the original source. No input fields are added, and explicit byte-mode semantics remain unchanged.",
  "- Reads stay inline when the payload fits the output contract; otherwise the tool uses Atrium's {file, bytes} value contract.",
  "- Byte paging uses snapshot as a stale-page continuation guard, and the read rejects continuation after a mutation instead of silently returning stale bytes.",
  "",
  "Read safety:",
  "- Use the read tool only for exact paths that are known to exist or came from an owning tool's file-value output. Do not use a read as an existence probe.",
  "- Do not treat paths copied from old sessions, deleted worktrees, or guessed names as known to exist. Re-derive the current path first; use find-files to discover it, then read the exact match.",
  "- Exact path existence is not enough for policy-restricted content. Use the approved route for such content instead of reading it directly.",
  "- When the read surface is enabled and callable, prefer atrium-read for exact repository files. If it is deferred, use the host tool-search mechanism to surface atrium-read before using a host reader.",
  "- This read tool replaces the harness built-in view or file-reading tool. When such a built-in is disabled or unavailable, map every view or Get-Content style read to this read tool instead of retrying the built-in.",
  "",
  "Search primitives:",
  "- Content search verbs grep and grep-code use Atrium's in-process native search engine. find-files lists paths with Atrium's native file engine and never reads contents.",
  "- grep and grep-code take query as one pattern or an array of patterns to match any of. Set regex true to treat patterns as regular expressions. grep and find-files are unrestricted and include hidden, gitignored, and vendor files. grep-code is ignore-aware and skips hidden, gitignored, and vendor files.",
  "- Patterns match literally by default. Narrow with glob and exclude, and cap results with max. max is the native produced-result cap: the native search stops after producing max matches or paths, truncation is surfaced in warnings, and max does not bound files visited or work for sparse or zero-match searches. Results are structured JSON: file matches carry matches[].path, and content matches also carry matches[].line and matches[].text. Surface any normalization warnings.",
  "- When the search surface is enabled and callable, prefer Atrium search primitives for repository path and content discovery. If one is deferred, use the host tool-search mechanism to surface the exact primitive before choosing a host search tool.",
  "- These are first-class Atrium MCP tools. Use them for search instead of shelling out.",
  "",
  "Search safety:",
  "- Always pass a root. Use find-files for path or name discovery, grep-code for git-aware code content search, and grep for unrestricted content search.",
  "- Do not fall back to a separate shell search or a separate glob tool for discovery. These primitives replace shelling out to rg, grep, find, findstr, or Select-String.",
  "- On a timeout, retry narrower: a tighter glob, a more specific query, or a lower max. Lower max is only useful when enough results are already being produced to reach the cap; otherwise narrow the query, glob, or path instead. Never fall back to a raw shell search.",
  "",
  "Search-policy is active. Do not call direct search commands or tools: rg, ripgrep, grep, git grep, xray, find, findstr, or Select-String. These primitives also replace the harness built-in glob and grep tools: map glob to atrium-find-files and grep to atrium-grep or atrium-grep-code. When such a built-in is disabled or unavailable, call the Atrium primitive instead of retrying the built-in. Use the Atrium MCP search primitives instead: atrium-find-files for path or name discovery, atrium-grep for content search, and atrium-grep-code for git-aware code search. Pass query as one pattern or an array of patterns to match any of. These Atrium primitives are deferred MCP tools. If atrium-find-files, atrium-grep, or atrium-grep-code is not in your immediately callable tool list, call the tool search tool first (for example with the pattern find-files|grep) to surface them, then call them. Do not abandon the search or read files blindly because a primitive looks unavailable. Always pass query and an explicit location: root, or an absolute path; narrow with glob, exclude, and max. If a search times out, retry with a narrower glob, a more specific query, or a lower max. Do not fall back to raw search commands.",
].join("\n");

const EXPECTED_DEFAULT_TOOLS = [
  "schema",
  "run",
  "operation-wait",
  "operation-cancel",
  "read",
  "grep",
  "grep-code",
  "find-files",
];

async function withServer<T>(
  options: Parameters<typeof createAtriumServer>[0],
  fn: (client: Client) => Promise<T>,
): Promise<T> {
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  const client = new Client({ name: "atrium-test", version: "0.5.0" });
  const server = createAtriumServer(options);
  await Promise.all([
    client.connect(clientTransport),
    server.connect(serverTransport),
  ]);
  try {
    return await fn(client);
  } finally {
    await client.close();
  }
}

describe("surface registry — golden characterization", () => {
  it("advertises byte-identical default instructions", async () => {
    await withServer({}, async (client) => {
      assert.equal(client.getInstructions(), GOLDEN_DEFAULT_INSTRUCTIONS);
    });
  });

  it("registers exactly the default tool set", async () => {
    await withServer({}, async (client) => {
      const { tools } = await client.listTools();
      const names = tools.map((tool) => tool.name).sort();
      assert.deepEqual(names, [...EXPECTED_DEFAULT_TOOLS].sort());
    });
  });
});

describe("surface registry — meta guardrail", () => {
  it("declares surfaces in the documented order", () => {
    const surfaces = createSurfaces(introspectionDeps);
    assert.deepEqual(surfaces.map((surface) => surface.name), [...surfaceOrder]);
  });

  it("every surface owns >=1 tool and all its tools appear in tools/list", async () => {
    const surfaces = createSurfaces(introspectionDeps);
    await withServer({}, async (client) => {
      const { tools } = await client.listTools();
      const listed = new Set(tools.map((tool) => tool.name));
      for (const surface of surfaces) {
        assert.ok(surface.tools.length >= 1, `surface ${surface.name} registers at least one tool`);
        for (const tool of surface.tools) {
          assert.ok(listed.has(tool.name), `tool ${tool.name} from surface ${surface.name} appears in tools/list`);
        }
      }
    });
  });

  it("composes every non-empty fragment verbatim into the default instructions", () => {
    const surfaces = createSurfaces(introspectionDeps);
    const composed = composeInstructions(surfaces);
    for (const surface of surfaces) {
      if (surface.instructionFragment.length > 0) {
        assert.ok(
          composed.includes(surface.instructionFragment),
          `fragment for surface ${surface.name} is present in composed instructions`,
        );
      }
    }
  });

  it("core and search surfaces own advertised instruction text", () => {
    const byName = new Map(createSurfaces(introspectionDeps).map((surface) => [surface.name, surface]));
    assert.ok((byName.get("core")?.instructionFragment.length ?? 0) > 0, "core fragment is non-empty");
    assert.ok((byName.get("search")?.instructionFragment.length ?? 0) > 0, "search fragment is non-empty");
  });
});

const SEARCH_TOOLS = ["grep", "grep-code", "find-files"];
const SEARCH_FRAGMENT_MARKER = "Search primitives:";
const PREAMBLE_MARKER = "Atrium runs named CLIs and executables with structured JSON results. It is not a shell.";

describe("surface registry — subset enablement", () => {
  it("omits a disabled surface from both tools/list and the composed instructions", async () => {
    await withServer({ surfaces: ["core", "read"] }, async (client) => {
      const { tools } = await client.listTools();
      const names = new Set(tools.map((tool) => tool.name));
      for (const searchTool of SEARCH_TOOLS) {
        assert.equal(names.has(searchTool), false, `${searchTool} is omitted when search is disabled`);
      }
      assert.equal(names.has("read"), true, "read tool remains when read is enabled");
      assert.equal(names.has("schema"), true, "core tools remain");

      const instructions = client.getInstructions() as string;
      assert.equal(instructions.includes(SEARCH_FRAGMENT_MARKER), false, "search fragment is omitted");
      assert.equal(instructions.includes(PREAMBLE_MARKER), true, "preamble remains present");
    });
  });

  it("rejects a selection that omits the required core surface", () => {
    assert.throws(() => createAtriumServer({ surfaces: ["read"] }), /core/i);
  });

  it("rejects a selection naming an unknown surface", () => {
    assert.throws(() => createAtriumServer({ surfaces: ["core", "bogus"] }), /bogus|unknown/i);
  });
});

describe("surface registry — tool-contract delta", () => {
  const DELTA_SENTENCES = [
    "A tool result is itself either an inline value or an object {file, bytes}",
    "Read contract:",
    "The read tool takes a path plus optional startLine/endLine or count for line-mode reads, or startByte/countBytes with an optional snapshot for byte-mode paging.",
    "nextRead is nullable: null means no continuation, otherwise it is the next request to issue.",
    "If a line-mode selection is oversized, keep the materialized artifact in content and return nextRead targeting content.file",
    "Byte paging uses snapshot as a stale-page continuation guard",
    "Patterns match literally by default.",
    "content matches also carry matches[].line and matches[].text",
  ];

  it("carries the migrated Atrium tool-contract facts in the composed default instructions", async () => {
    await withServer({}, async (client) => {
      const instructions = client.getInstructions() as string;
      for (const sentence of DELTA_SENTENCES) {
        assert.ok(instructions.includes(sentence), `composed instructions include: ${sentence}`);
      }
    });
  });

  it("keeps read-contract facts out of the composed instructions when read is disabled", async () => {
    await withServer({ surfaces: ["core", "search"] }, async (client) => {
      const instructions = client.getInstructions() as string;
      assert.equal(instructions.includes("Read contract:"), false, "read fragment is omitted when read is disabled");
    });
  });
});
