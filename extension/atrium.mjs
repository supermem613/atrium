import { readFile } from "node:fs/promises";
import os from "node:os";
import path from "node:path";
import { joinSession } from "@github/copilot-sdk/extension";

// Self-contained Atrium v3.1.0 Copilot CLI extension shim.
// Zero imports from dist/ or src/: the native Rust `atrium` binary serves all
// MCP tools and CLI commands, while this thin ESM shim delivers surface-tailored
// additionalContext guardrails and search-policy hooks to Copilot CLI.

const VERSION = "3.1.0";
const FULL_REINJECTION_INTERVAL = 20;

const SURFACE_ORDER = ["core", "read", "search"];
const SURFACE_TOOLS = {
  core: ["schema", "run", "operation-wait", "operation-cancel"],
  read: ["read"],
  search: ["find-files", "grep", "grep-code"],
};

const SEARCH_POLICY_CONTEXT = [
  "Search-policy is active.",
  "Do not call direct search commands or tools: rg, ripgrep, grep, git grep, xray, find, findstr, or Select-String.",
  "These primitives also replace the harness built-in glob and grep tools: map glob to atrium-find-files and grep to atrium-grep or atrium-grep-code. When such a built-in is disabled or unavailable, call the Atrium primitive instead of retrying the built-in.",
  "Use the Atrium MCP search primitives instead: atrium-find-files for path or name discovery, atrium-grep for content search, and atrium-grep-code for git-aware code search. Pass query as one pattern or an array of patterns to match any of.",
  "These Atrium primitives are deferred MCP tools. If atrium-find-files, atrium-grep, or atrium-grep-code is not in your immediately callable tool list, call the tool search tool first (for example with the pattern find-files|grep) to surface them, then call them. Do not abandon the search or read files blindly because a primitive looks unavailable.",
  "Always pass query and an explicit location: root, or an absolute path; narrow with glob, exclude, and max.",
  "If a search times out, retry with a narrower glob, a more specific query, or a lower max.",
  "Do not fall back to raw search commands.",
].join(" ");

const INSTRUCTION_PREAMBLE = `Atrium runs named CLIs and executables with structured JSON results. It is not a shell.

Hard rules, enforced by the server:
1. Shells are denied. Do not pass pwsh, powershell, bash, cmd, sh, or zsh as tool. Call the target binary directly with an args vector. Never pass a single shell command string.
2. There is one execution behavior. Every run and search starts, waits briefly, then returns the result if it finished, otherwise returns a durable operationId. A handoff is not an error.

Availability and authority:
- MCP exposure is the authority. When Atrium tools are exposed in the callable tool list, call them directly and do not rediscover them with tool search, extension reload, or auxiliary lookups.
- Atrium tools may be deferred or absent from the initial callable set. Investigate availability only when an actual call is not callable or fails as unavailable. Never treat Atrium as a built-in tool.`;

const CORE_INSTRUCTION_FRAGMENT = `Handoff contract:
- When a tool returns status running with an operationId, it also returns a nextCheck object naming exactly what to call next: the operation-wait tool with that operationId.
- Use operation-cancel to terminate a durable Atrium-owned background operation and its process tree. It returns alreadyTerminal when the operation is already finished and returns an error without killing unverified PIDs.
- Run handoffs and operation-wait continue envelopes include childPid when an owned subprocess exists.
- Atrium hands off after a fixed 10-second request-safe wait. Each operation-wait call waits up to 10 seconds and may return status continue with mustReissueWait true and nextWaitAfterMs 0. There is no caller-configurable polling interval.
- At the first running or continue handoff, do not occupy the parent with repeated operation-wait calls. If the atrium-waiter plugin agent is available in this session, start exactly one background waiter and give it operationId, resultPath, objective, expected result shape, and an observation budget.
- The waiter owns operation-wait, returns only terminal evidence or waiter_timeout, never reruns the original command, and notifies the parent once. The parent continues independent work and does not fixed-poll Atrium or read_agent.
- If no atrium-waiter agent is available, use direct pull fallback: call operation-wait until terminal, while keeping the first terminal result as authority.
- Never report success from a still-running handle. Never rerun work merely to redeliver a terminal result.

Value contract:
- A plain string argument or stdin is used literally.
- An object {file: path} is replaced with the UTF-8 contents of that file.
- A tool result is itself either an inline value or an object {file, bytes}; read that file to get the full content when it is too large to inline.
- Use the schema tool to discover a CLI invocation shape instead of scraping help through a shell.

Tool selection and honesty:
- Prefer this server for running named CLIs and binaries over a separate shell tool. Use a raw shell only for ad-hoc scripting, control flow, pipes, or interactive processes.
- When these tools are exposed, call them directly and never claim a call happened without an actual tool result. Never invent a tool or verb name.
- An object {file: path} used as stdin must point at a file that already exists on disk. Write generated content to disk first, or pass it inline.
- Do not post-process a file-backed tool result through a separate shell. Read it with the read tool, or rerun the producing command with narrower output.

Repository inspection default:
- When the matching Atrium surfaces are exposed, use them first for repository inspection: search to discover paths or content, then read exact files with the read tool. Do not use a shell or host built-in file reader for the same job when the matching Atrium primitive is callable.
- Call an exposed Atrium tool directly. If the needed Atrium tool is deferred, use the host tool-search mechanism to surface that exact tool, then call it. Instructions cannot register tools; if its surface is absent or remains unavailable, use a fallback only for the specific unsupported operation.`;

const READ_INSTRUCTION_FRAGMENT = `Read contract:
- The read tool takes a path plus optional startLine/endLine or count for line-mode reads, or startByte/countBytes with an optional snapshot for byte-mode paging. Line numbers are 1-based and positive.
- Prefer separate line fields, for example {"path":"file.txt","startLine":2,"endLine":3}. startLine also accepts [start, end] as an inclusive range of exactly two positive integers in ascending order. Do not combine that range with endLine or count.
- A successful read returns ok, path, range, meta, content, and nextRead. nextRead is nullable: null means no continuation, otherwise it is the next request to issue.
- If a line-mode selection is oversized, keep the materialized artifact in content and return nextRead targeting content.file with startByte 0, countBytes 8192, and snapshot. Callers follow the continuation in byte mode against the materialized artifact, reconstruct only from page content strings, and stop when nextRead is null.
- Issue a nextRead continuation by passing its path, startByte, countBytes, and snapshot back to this read tool. There is no separate continuation tool, and nextRead does not name one.
- The top-level path/range/meta continue to describe the original source. No input fields are added, and explicit byte-mode semantics remain unchanged.
- Reads stay inline when the payload fits the output contract; otherwise the tool uses Atrium's {file, bytes} value contract.
- Byte paging uses snapshot as a stale-page continuation guard, and the read rejects continuation after a mutation instead of silently returning stale bytes.

Read safety:
- Use the read tool only for exact paths that are known to exist or came from an owning tool's file-value output. Do not use a read as an existence probe.
- Do not treat paths copied from old sessions, deleted worktrees, or guessed names as known to exist. Re-derive the current path first; use find-files to discover it, then read the exact match.
- Exact path existence is not enough for policy-restricted content. Use the approved route for such content instead of reading it directly.
- When the read surface is enabled and callable, prefer atrium-read for exact repository files. If it is deferred, use the host tool-search mechanism to surface atrium-read before using a host reader.
- This read tool replaces the harness built-in view or file-reading tool. When such a built-in is disabled or unavailable, map every view or Get-Content style read to this read tool instead of retrying the built-in.`;

const SEARCH_INSTRUCTION_FRAGMENT = `Search primitives:
- Content search verbs grep and grep-code use Atrium's in-process native search engine. find-files lists paths with Atrium's native file engine and never reads contents.
- grep and grep-code take query as one pattern or an array of patterns to match any of. Set regex true to treat patterns as regular expressions. grep and find-files include hidden and gitignored files. grep-code is ignore-aware and skips hidden, gitignored, and vendor files.
- find-files, and grep with a glob that matches only code extensions, skip generated folders: node_modules, repository metadata, and build output that Git ignores (dist, build, target, coverage, .next, .cache). Warnings name the skipped build and vendor folders, so do not treat such a result as complete for them. Atrium searches them when root or glob names one, or when nothing else matches. Set all true to always include them.
- Patterns match literally by default. Narrow with glob and exclude, and cap results with max. max is the native produced-result cap: the native search stops after producing max matches or paths, truncation is surfaced in warnings, and max does not bound files visited or work for sparse or zero-match searches. Results are structured JSON: file matches carry matches[].path, and content matches also carry matches[].line and matches[].text. Surface any normalization warnings.
- When the search surface is enabled and callable, prefer Atrium search primitives for repository path and content discovery. If one is deferred, use the host tool-search mechanism to surface the exact primitive before choosing a host search tool.
- These are first-class Atrium MCP tools. Use them for search instead of shelling out.

Search safety:
- Always pass a root. Use find-files for path or name discovery, grep-code for git-aware code content search, and grep for content outside code, such as docs, config, hidden files, and ignored files.
- Do not fall back to a separate shell search or a separate glob tool for discovery. These primitives replace shelling out to rg, grep, find, findstr, or Select-String.
- On a timeout, retry narrower: a tighter glob, a more specific query, or a lower max. Lower max is only useful when enough results are already being produced to reach the cap; otherwise narrow the query, glob, or path instead. Never fall back to a raw shell search.

${SEARCH_POLICY_CONTEXT}`;

const SURFACE_INSTRUCTIONS = {
  core: CORE_INSTRUCTION_FRAGMENT,
  read: READ_INSTRUCTION_FRAGMENT,
  search: SEARCH_INSTRUCTION_FRAGMENT,
};

function splitSurfaces(value) {
  return value
    .split(",")
    .map((entry) => entry.trim())
    .filter((entry) => entry.length > 0);
}

function parseSurfaceSelectionFromArgs(args) {
  if (!Array.isArray(args)) {
    return undefined;
  }
  const selection = [];
  for (let index = 0; index < args.length; index += 1) {
    const arg = args[index];
    if (typeof arg !== "string") {
      continue;
    }
    if (arg === "--surface") {
      const value = args[index + 1];
      if (typeof value === "string") {
        selection.push(...splitSurfaces(value));
        index += 1;
      }
    } else if (arg.startsWith("--surface=")) {
      selection.push(...splitSurfaces(arg.slice("--surface=".length)));
    }
  }
  return selection.length > 0 ? selection : undefined;
}

function resolveSurfaceSelection(selection) {
  if (selection === undefined || selection.length === 0) {
    return {
      surfaces: [...SURFACE_ORDER],
      toolNames: SURFACE_ORDER.flatMap((s) => SURFACE_TOOLS[s]),
      isDefault: true,
    };
  }
  const requested = new Set(selection);
  for (const name of requested) {
    if (!SURFACE_ORDER.includes(name)) {
      throw new Error(`Unknown surface "${name}"`);
    }
  }
  if (!requested.has("core")) {
    throw new Error('Surface "core" is required');
  }
  const surfaces = SURFACE_ORDER.filter((s) => requested.has(s));
  return {
    surfaces,
    toolNames: surfaces.flatMap((s) => SURFACE_TOOLS[s]),
    isDefault: surfaces.length === SURFACE_ORDER.length,
  };
}

function describeEnabledSurfaces(selection) {
  const resolved = resolveSurfaceSelection(selection);
  return `surfaces: ${resolved.surfaces.join(", ")} | verbs: ${resolved.toolNames.join(", ")}`;
}

function composeInstructionsForSelection(selection) {
  const resolved = resolveSurfaceSelection(selection);
  return [
    INSTRUCTION_PREAMBLE,
    ...resolved.surfaces.map((s) => SURFACE_INSTRUCTIONS[s]),
  ].join("\n\n");
}

function composeReminderForSelection(selection) {
  const resolved = resolveSurfaceSelection(selection);
  const readOn = resolved.surfaces.includes("read");
  const searchOn = resolved.surfaces.includes("search");
  const parts = [
    "Atrium guardrails remain in effect.",
    "Shells are denied: call binaries directly with args.",
    "At the fixed 10-second handoff, do not fixed-poll Atrium or read_agent.",
    "If atrium-waiter is available, launch one waiter; otherwise call operation-wait directly.",
    "The waiter never reruns work.",
  ];
  if (readOn) {
    parts.push("Use atrium-read instead of view or any other built-in file-reading tool.");
  }
  if (searchOn) {
    parts.push(
      "Use atrium-find-files, atrium-grep, and atrium-grep-code instead of glob, rg, grep, find, findstr, or Select-String.",
    );
  }
  if (readOn || searchOn) {
    parts.push("If an Atrium primitive is deferred, use tool search to surface it.");
  }
  parts.push(`Active ${describeEnabledSurfaces(selection)}.`);
  return parts.join(" ");
}

function createInstructionHooks(selection) {
  const fullInstructionText = composeInstructionsForSelection(selection);
  const reminder = composeReminderForSelection(selection);
  let promptCounter = 0;

  return {
    async onSessionStart() {
      return { additionalContext: fullInstructionText };
    },
    async onUserPromptSubmitted() {
      promptCounter += 1;
      if (promptCounter % FULL_REINJECTION_INTERVAL === 0) {
        return { additionalContext: fullInstructionText };
      }
      return { additionalContext: reminder };
    },
  };
}

const RAW_SEARCH_TOOLS = new Set(["rg", "grep", "ripgrep"]);
const ATRIUM_ONLY_TOOLS = new Set(["xray", "find", "findstr"]);
const SHELL_SEARCH_PATTERN =
  /(?:^|[;&|()]\s*)(?:git\s+grep|rg|ripgrep|grep|find|findstr|xray|Select-String)(?:\s|$)/i;
const SHELL_SEARCH_TOKEN_PATTERN =
  /\b(?:git\s+grep|rg|ripgrep|grep|find|findstr|xray|Select-String)\b/i;

function repairMessage(attempt) {
  const blocked = attempt
    ? `Search-policy blocked ${attempt}.`
    : "Search-policy blocked a raw search attempt.";
  return [blocked, SEARCH_POLICY_CONTEXT, "Retry using atrium-grep / atrium-find-files now."].join(" ");
}

function getBaseToolName(toolName) {
  return String(toolName).toLowerCase().split(".").at(-1) ?? "";
}

function isAtriumRunToolName(toolName) {
  const normalized = String(toolName).toLowerCase();
  return normalized === "atrium.run"
    || normalized.endsWith(".atrium.run")
    || getBaseToolName(normalized) === "atrium-run";
}

function getStringProperty(value, propertyName) {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return "";
  }
  const property = value[propertyName];
  return typeof property === "string" ? property : "";
}

function backtick(value) {
  return `\`${String(value).replaceAll("`", "")}\``;
}

function findBlockedSearchToken(command) {
  const match = String(command ?? "").match(SHELL_SEARCH_TOKEN_PATTERN);
  return match ? match[0].replace(/\s+/g, " ") : "";
}

function isDirectlyBlockedTool(toolName) {
  const base = getBaseToolName(toolName);
  return RAW_SEARCH_TOOLS.has(base) || ATRIUM_ONLY_TOOLS.has(base);
}

function isBlockedAtriumRawSearch(input) {
  if (!isAtriumRunToolName(input.toolName)) {
    return false;
  }
  return RAW_SEARCH_TOOLS.has(getStringProperty(input.toolArgs, "tool").toLowerCase());
}

function isBlockedShellSearch(input) {
  const toolName = getBaseToolName(input.toolName);
  if (toolName !== "powershell" && toolName !== "bash") {
    return false;
  }
  return SHELL_SEARCH_PATTERN.test(getStringProperty(input.toolArgs, "command"));
}

function evaluatePreToolUse(input, searchEnabled) {
  if (!searchEnabled) {
    return undefined;
  }
  let attempt = "";
  if (isDirectlyBlockedTool(input.toolName)) {
    attempt = `direct ${backtick(input.toolName)} tool use`;
  } else if (isBlockedAtriumRawSearch(input)) {
    attempt = `Atrium raw ${backtick(getStringProperty(input.toolArgs, "tool"))} tool use`;
  } else if (isBlockedShellSearch(input)) {
    const token = findBlockedSearchToken(getStringProperty(input.toolArgs, "command"));
    const toolName = getBaseToolName(input.toolName);
    attempt = `${backtick(toolName)} command${token ? ` containing ${backtick(token)}` : ""}`;
  } else {
    return undefined;
  }
  return {
    permissionDecision: "deny",
    permissionDecisionReason: repairMessage(attempt),
    additionalContext: SEARCH_POLICY_CONTEXT,
  };
}

function evaluatePermissionRequest(request, searchEnabled) {
  if (!searchEnabled) {
    return { kind: "no-result" };
  }
  if (request.kind === "shell" && SHELL_SEARCH_PATTERN.test(String(request.fullCommandText ?? ""))) {
    const token = findBlockedSearchToken(request.fullCommandText);
    const attempt = `shell command${token ? ` containing ${backtick(token)}` : ""}`;
    return { kind: "reject", feedback: repairMessage(attempt) };
  }
  if (request.kind === "mcp") {
    if (isDirectlyBlockedTool(request.toolName)) {
      return { kind: "reject", feedback: repairMessage(`direct MCP ${backtick(request.toolName)} tool use`) };
    }
    if (request.serverName === "atrium") {
      const tool = getStringProperty(request.args, "tool");
      if (RAW_SEARCH_TOOLS.has(tool.toLowerCase())) {
        return { kind: "reject", feedback: repairMessage(`Atrium raw ${backtick(tool)} tool use`) };
      }
    }
  }
  return { kind: "no-result" };
}

async function readSurfaceSelection() {
  const configPath = path.join(os.homedir(), ".copilot", "mcp-config.json");
  const raw = await readFile(configPath, "utf8");
  const config = JSON.parse(raw);
  return parseSurfaceSelectionFromArgs(config?.mcpServers?.atrium?.args);
}

let selection;
try {
  selection = await readSurfaceSelection();
} catch {
  selection = undefined;
}

let instructionHooks;
let summary;
let searchEnabled;
try {
  instructionHooks = createInstructionHooks(selection);
  summary = describeEnabledSurfaces(selection);
  searchEnabled = resolveSurfaceSelection(selection).surfaces.includes("search");
} catch {
  instructionHooks = createInstructionHooks(undefined);
  summary = describeEnabledSurfaces(undefined);
  searchEnabled = true;
}

const session = await joinSession({
  tools: [],
  onPermissionRequest: async (request) => evaluatePermissionRequest(request, searchEnabled),
  hooks: {
    ...instructionHooks,
    onPreToolUse: async (input) => evaluatePreToolUse(input, searchEnabled),
  },
});

await session.log(`Atrium active: v${VERSION} | ${summary}`, { ephemeral: true });
