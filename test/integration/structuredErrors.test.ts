import assert from "node:assert/strict";
import test from "node:test";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";

import { createAtriumServer } from "../../src/server.js";

type Envelope = {
  ok: boolean;
  tool?: string;
  timingMs?: number;
  invocation?: {
    tool?: string;
    args?: unknown[];
    stdin?: unknown;
  };
  error: {
    code: string;
    message: string;
  };
};

async function withClient(
  run: (client: Client) => Promise<void>,
  options: Parameters<typeof createAtriumServer>[0] = {},
): Promise<void> {
  const server = createAtriumServer(options);
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  const client = new Client({
    name: "structured-errors-test",
    version: "1.0.0",
  });

  await server.connect(serverTransport);
  await client.connect(clientTransport);

  try {
    await run(client);
  } finally {
    await client.close();
    await server.close();
  }
}

function parseEnvelope(response: Awaited<ReturnType<Client["callTool"]>>): Envelope {
  assert.ok(Array.isArray(response.content));
  assert.equal(response.content[0]?.type, "text");
  const text = response.content[0].type === "text" ? response.content[0].text : "";
  return JSON.parse(text) as Envelope;
}

test("find-files with a missing root returns a structured JSON InvalidRoot error envelope", async () => {
  const tempRoot = mkdtempSync(join(tmpdir(), "atrium-structured-errors-"));
  const missingRoot = join(tempRoot, "missing-find-files-root");

  try {
    await withClient(async (client) => {
      const response = await client.callTool({
        name: "find-files",
        arguments: { root: missingRoot },
      });

      assert.notEqual(response.isError, true);
      const envelope = parseEnvelope(response);
      assert.equal(envelope.ok, false);
      assert.equal(envelope.error.code, "InvalidRoot");
      assert.match(envelope.error.message, new RegExp(missingRoot.replace(/[.*+?^${}()|[\]\\]/g, "\\$&")));
      assert.equal(typeof envelope.timingMs, "number");
    });
  } finally {
    rmSync(tempRoot, { recursive: true, force: true });
  }
});

test("grep and grep-code with a missing root return structured JSON InvalidRoot error envelopes", async () => {
  const tempRoot = mkdtempSync(join(tmpdir(), "atrium-structured-errors-"));
  const missingRoot = join(tempRoot, "missing-search-root");

  try {
    await withClient(async (client) => {
      for (const toolName of ["grep", "grep-code"]) {
        const response = await client.callTool({
          name: toolName,
          arguments: {
            root: missingRoot,
            query: "needle",
          },
        });

        const envelope = parseEnvelope(response);
        assert.equal(envelope.ok, false);
        assert.equal(envelope.error.code, "InvalidRoot");
        assert.equal(typeof envelope.timingMs, "number");
      }
    });
  } finally {
    rmSync(tempRoot, { recursive: true, force: true });
  }
});

test("search tools convert unexpected searchClient rejections into structured JSON SearchError envelopes", async () => {
  await withClient(async (client) => {
    for (const toolName of ["find-files", "grep"]) {
      const response = await client.callTool({
        name: toolName,
        arguments: toolName === "find-files"
          ? { root: "." }
          : { root: ".", query: "needle" },
      });

      const envelope = parseEnvelope(response);
      assert.equal(envelope.ok, false);
      assert.equal(envelope.error.code, "SearchError");
      assert.match(envelope.error.message, /boom search/);
    }
  }, {
    searchClient: {
      async run() {
        throw new Error("boom search");
      },
    },
  });
});

test("run with missing {file} arg or stdin keeps isError true and returns structured JSON InputFileError", async () => {
  const tempRoot = mkdtempSync(join(tmpdir(), "atrium-structured-errors-"));
  const missingArg = join(tempRoot, "missing-arg.txt");
  const missingStdin = join(tempRoot, "missing-stdin.txt");

  try {
    await withClient(async (client) => {
      const argResponse = await client.callTool({
        name: "run",
        arguments: {
          tool: process.execPath,
          args: [{ file: missingArg }],
        },
      });

      assert.equal(argResponse.isError, true);
      const argEnvelope = parseEnvelope(argResponse);
      assert.equal(argEnvelope.ok, false);
      assert.equal(argEnvelope.error.code, "InputFileError");
      assert.equal(argEnvelope.tool, process.execPath);
      assert.deepEqual(argEnvelope.invocation?.args, [{ file: missingArg }]);

      const stdinResponse = await client.callTool({
        name: "run",
        arguments: {
          tool: process.execPath,
          stdin: { file: missingStdin },
        },
      });

      assert.equal(stdinResponse.isError, true);
      const stdinEnvelope = parseEnvelope(stdinResponse);
      assert.equal(stdinEnvelope.ok, false);
      assert.equal(stdinEnvelope.error.code, "InputFileError");
      assert.match(stdinEnvelope.error.message, /missing-stdin\.txt/);
      assert.equal(stdinEnvelope.tool, process.execPath);
      assert.equal("stdin" in (stdinEnvelope.invocation ?? {}), false);
    });
  } finally {
    rmSync(tempRoot, { recursive: true, force: true });
  }
});
