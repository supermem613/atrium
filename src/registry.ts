import {
  contentMaxOptionDescription,
  fileMaxOptionDescription,
  searchRepositoryExcludeOptionDescription,
  surfaceOptionDescription,
} from "./mcp/surfaces.js";

export type CommandEffect = "read" | "write" | "network" | "local";

export type FlagType = "boolean" | "string" | "number";

export interface FlagSpec {
  name: string;
  type: FlagType;
  summary: string;
  default?: boolean | string | number;
}

export interface CommandSpec {
  path: string[];
  summary: string;
  effect: CommandEffect;
  input: {
    positionals: string[];
    flags: FlagSpec[];
  };
  output: {
    documented: boolean;
    schema?: string;
  };
  examples: string[];
}

export const commandSpecs: CommandSpec[] = [
  {
    path: ["doctor"],
    summary: "Verify environment and configuration.",
    effect: "read",
    input: {
      positionals: [],
      flags: [
        {
          name: "--json",
          type: "boolean",
          summary: "Emit machine-readable JSON instead of human output.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "HealthCheckResult[]",
    },
    examples: ["doctor --json"],
  },
  {
    path: ["schema"],
    summary: "Emit the machine-readable command catalog.",
    effect: "read",
    input: {
      positionals: ["path"],
      flags: [
        {
          name: "--summary",
          type: "boolean",
          summary: "Return only version, command count, and command paths.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "CommandCatalog",
    },
    examples: ["schema", "schema doctor --summary"],
  },
  {
    path: ["mcp-config"],
    summary: "Emit MCP config JSON for registering linked Atrium with Copilot CLI.",
    effect: "read",
    input: {
      positionals: [],
      flags: [
        {
          name: "--surface",
          type: "string",
          summary: surfaceOptionDescription,
        },
        {
          name: "--search-repository-exclude",
          type: "string",
          summary: searchRepositoryExcludeOptionDescription,
        },
      ],
    },
    output: {
      documented: true,
      schema: "McpConfig",
    },
    examples: ["mcp-config"],
  },
  {
    path: ["mcp-server"],
    summary: "Start the Atrium stdio MCP server.",
    effect: "local",
    input: {
      positionals: [],
      flags: [
        {
          name: "--surface",
          type: "string",
          summary: surfaceOptionDescription,
        },
        {
          name: "--search-repository-exclude",
          type: "string",
          summary: searchRepositoryExcludeOptionDescription,
        },
      ],
    },
    output: {
      documented: false,
      schema: "MCP stdio transport",
    },
    examples: ["mcp-server"],
  },
  {
    path: ["mcp-schema"],
    summary: "Investigate an MCP schema call locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "read",
    input: {
      positionals: ["tool"],
      flags: [
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumMcpSchemaResult",
    },
    examples: ["mcp-schema node", "mcp-schema node --perf"],
  },
  {
    path: ["mcp-run"],
    summary: "Investigate an MCP run call locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "local",
    input: {
      positionals: ["tool", "args"],
      flags: [
        {
          name: "--cwd",
          type: "string",
          summary: "Working directory for the command.",
        },
        {
          name: "--stdin",
          type: "string",
          summary: "stdin content to pass to the command.",
        },
        {
          name: "--stdin-file",
          type: "string",
          summary: "Read stdin content from a UTF-8 file.",
        },
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
        {
          name: "--request-timeout-ms",
          type: "number",
          summary: "MCP client request timeout in milliseconds for the local debug client.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumRunResultV2",
    },
    examples: ["mcp-run node --perf -- --version", "mcp-run node --perf -- -e \"setTimeout(() => console.log('done'), 90000)\""],
  },
  {
    path: ["mcp-operation-wait"],
    summary: "Investigate a durable MCP operation wait locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "read",
    input: {
      positionals: ["operationId"],
      flags: [
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumOperationWaitResult",
    },
    examples: ["mcp-operation-wait atrium-mabc1234-00000000-0000-0000-0000-000000000000", "mcp-operation-wait atrium-mabc1234-00000000-0000-0000-0000-000000000000 --perf"],
  },
  {
    path: ["mcp-operation-cancel"],
    summary: "Investigate a durable MCP operation cancel locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "write",
    input: {
      positionals: ["operationId"],
      flags: [
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumOperationCancelResult",
    },
    examples: ["mcp-operation-cancel atrium-mabc1234-00000000-0000-0000-0000-000000000000", "mcp-operation-cancel atrium-mabc1234-00000000-0000-0000-0000-000000000000 --perf"],
  },
  {
    path: ["mcp-read"],
    summary: "Investigate an MCP read call locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "read",
    input: {
      positionals: ["path"],
      flags: [
        {
          name: "--start-line",
          type: "number",
          summary: "1-based line number to start the read window.",
        },
        {
          name: "--end-line",
          type: "number",
          summary: "1-based line number to end the read window.",
        },
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumReadResult",
    },
    examples: ["mcp-read /tmp/file.txt --start-line 2 --end-line 3", "mcp-read /tmp/file.txt --perf"],
  },
  {
    path: ["mcp-find-files"],
    summary: "Investigate an MCP find-files call locally with Atrium's native file discovery; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "read",
    input: {
      positionals: ["root"],
      flags: [
        {
          name: "--glob",
          type: "string",
          summary: "Glob pattern to constrain file paths.",
        },
        {
          name: "--exclude",
          type: "string",
          summary: "Glob pattern to exclude.",
        },
        {
          name: "--max",
          type: "number",
          summary: fileMaxOptionDescription,
        },
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumFindFilesResult",
    },
    examples: ["mcp-find-files /tmp --glob \"**/*.txt\" --max 5", "mcp-find-files /tmp --perf"],
  },
  {
    path: ["mcp-grep"],
    summary: "Investigate an MCP grep call locally with Atrium's in-process native search; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "read",
    input: {
      positionals: ["root"],
      flags: [
        {
          name: "--query",
          type: "string",
          summary: "One or more query patterns to match.",
        },
        {
          name: "--regex",
          type: "boolean",
          summary: "Treat query patterns as regular expressions.",
        },
        {
          name: "--glob",
          type: "string",
          summary: "Glob pattern to constrain searched paths.",
        },
        {
          name: "--exclude",
          type: "string",
          summary: "Glob pattern to exclude.",
        },
        {
          name: "--max",
          type: "number",
          summary: contentMaxOptionDescription,
        },
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumGrepResult",
    },
    examples: ["mcp-grep /tmp --query alpha --max 5", "mcp-grep /tmp --perf"],
  },
  {
    path: ["mcp-grep-code"],
    summary: "Investigate an MCP grep-code call locally with Atrium's native ignore-aware search; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
    effect: "read",
    input: {
      positionals: ["root"],
      flags: [
        {
          name: "--query",
          type: "string",
          summary: "One or more query patterns to match.",
        },
        {
          name: "--regex",
          type: "boolean",
          summary: "Treat query patterns as regular expressions.",
        },
        {
          name: "--glob",
          type: "string",
          summary: "Glob pattern to constrain searched paths.",
        },
        {
          name: "--exclude",
          type: "string",
          summary: "Glob pattern to exclude.",
        },
        {
          name: "--max",
          type: "number",
          summary: contentMaxOptionDescription,
        },
        {
          name: "--perf",
          type: "boolean",
          summary: "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "AtriumGrepCodeResult",
    },
    examples: ["mcp-grep-code /tmp --query alpha --max 5", "mcp-grep-code /tmp --perf"],
  },
  {
    path: ["install-plugin"],
    summary: "Install the Atrium Copilot CLI plugin from this checkout.",
    effect: "write",
    input: {
      positionals: [],
      flags: [
        {
          name: "--json",
          type: "boolean",
          summary: "Emit machine-readable JSON instead of human output.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "PluginInstallResult",
    },
    examples: ["install-plugin --json"],
  },
  {
    path: ["update"],
    summary: "Self-update this atrium checkout with auto-detected sd or git pull, bun install, and rebuild.",
    effect: "write",
    input: {
      positionals: [],
      flags: [
        {
          name: "--json",
          type: "boolean",
          summary: "Emit machine-readable JSON instead of human output.",
        },
      ],
    },
    output: {
      documented: true,
      schema: "UpdateResult",
    },
    examples: ["update --json"],
  },
];

function pathMatchesPrefix(path: string[], prefix: string[]): boolean {
  return prefix.every((part, index) => path[index] === part);
}

export function buildSchema(cliVersion: string, pathPrefix: string[] = [], summary = false) {
  const commands = commandSpecs.filter((command) => pathMatchesPrefix(command.path, pathPrefix));
  if (summary) {
    return {
      schemaVersion: 1,
      cliVersion,
      commandCount: commands.length,
      commandPaths: commands.map((command) => command.path),
    };
  }

  return {
    schemaVersion: 1,
    cliVersion,
    envelope: {
      stdout: "JSON only for non-interactive commands when --json or schema is used",
      stderr: "progress, diagnostics, and human narration",
      successEnvelope: ["ok", "command", "data", "warnings"],
      errorEnvelope: ["ok", "command", "error", "hint"],
    },
    globalFlags: [
      {
        name: "--help",
        type: "boolean",
        summary: "Show command help.",
      },
      {
        name: "--version",
        type: "boolean",
        summary: "Show CLI version.",
      },
    ],
    commands,
    errorCodes: [],
    exitCodes: [
      {
        code: 0,
        meaning: "Success.",
      },
      {
        code: 1,
        meaning: "Command failed.",
      },
    ],
  };
}
