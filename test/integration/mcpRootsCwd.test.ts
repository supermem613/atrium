import assert from "node:assert/strict";
import { mkdir, mkdtemp, realpath, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { ListRootsRequestSchema } from "@modelcontextprotocol/sdk/types.js";
import { createAtriumServer } from "../../src/server.js";

interface RunResult {
  ok: boolean;
  stdout?: string;
  invocation: {
    tool: string;
    args: unknown[];
    cwd?: string;
  };
}

async function callRun(
  client: Client,
  arguments_: {
    tool: string;
    args: string[];
    cwd?: string;
  },
): Promise<RunResult> {
  const response = await client.callTool({
    name: "run",
    arguments: arguments_,
  });
  assert.ok(Array.isArray(response.content));
  const textBlock = response.content.find(
    (block): block is { type: "text"; text: string } =>
      typeof block === "object" &&
      block !== null &&
      "type" in block &&
      block.type === "text" &&
      "text" in block &&
      typeof block.text === "string",
  );
  assert.ok(textBlock);
  return JSON.parse(textBlock.text) as RunResult;
}

test("atrium.run defaults child cwd to the active MCP client file root when cwd is omitted", async () => {
  const tempDir = await mkdtemp(join(tmpdir(), "atrium-roots-cwd-"));
  const dirA = join(tempDir, "dirA");
  await mkdir(dirA, { recursive: true });

  const server = createAtriumServer();
  const client = new Client(
    { name: "roots-cwd-test", version: "1.0.0" },
    { capabilities: { roots: { listChanged: true } } },
  );
  client.setRequestHandler(ListRootsRequestSchema, async () => ({
    roots: [
      {
        uri: pathToFileURL(dirA).href,
        name: "dirA",
      },
    ],
  }));

  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  try {
    await server.connect(serverTransport);
    await client.connect(clientTransport);

    const result = await callRun(client, {
      tool: process.execPath,
      args: ["-e", "process.stdout.write(process.cwd())"],
    });

    assert.equal(await realpath(result.stdout as string), await realpath(dirA));
    assert.equal(result.invocation.cwd, undefined);
  } finally {
    await client.close();
    await server.close();
    await rm(tempDir, { recursive: true, force: true });
  }
});

test("atrium.run follows updated MCP roots after notifications/roots/list_changed", async () => {
  const tempDir = await mkdtemp(join(tmpdir(), "atrium-roots-update-"));
  const dirA = join(tempDir, "dirA");
  const dirB = join(tempDir, "dirB");
  await mkdir(dirA, { recursive: true });
  await mkdir(dirB, { recursive: true });

  let activeRoots = [
    {
      uri: pathToFileURL(dirA).href,
      name: "dirA",
    },
  ];

  const server = createAtriumServer();
  const client = new Client(
    { name: "roots-update-test", version: "1.0.0" },
    { capabilities: { roots: { listChanged: true } } },
  );
  client.setRequestHandler(ListRootsRequestSchema, async () => ({
    roots: activeRoots,
  }));

  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  try {
    await server.connect(serverTransport);
    await client.connect(clientTransport);

    activeRoots = [
      {
        uri: pathToFileURL(dirB).href,
        name: "dirB",
      },
    ];
    await client.sendRootsListChanged();

    const result = await callRun(client, {
      tool: process.execPath,
      args: ["-e", "process.stdout.write(process.cwd())"],
    });

    assert.equal(await realpath(result.stdout as string), await realpath(dirB));
  } finally {
    await client.close();
    await server.close();
    await rm(tempDir, { recursive: true, force: true });
  }
});

test("explicit cwd overrides the active MCP client root and remains disclosed in invocation", async () => {
  const tempDir = await mkdtemp(join(tmpdir(), "atrium-roots-explicit-"));
  const dirA = join(tempDir, "dirA");
  const dirB = join(tempDir, "dirB");
  await mkdir(dirA, { recursive: true });
  await mkdir(dirB, { recursive: true });

  const server = createAtriumServer();
  const client = new Client(
    { name: "roots-explicit-test", version: "1.0.0" },
    { capabilities: { roots: { listChanged: true } } },
  );
  client.setRequestHandler(ListRootsRequestSchema, async () => ({
    roots: [
      {
        uri: pathToFileURL(dirB).href,
        name: "dirB",
      },
    ],
  }));

  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  try {
    await server.connect(serverTransport);
    await client.connect(clientTransport);

    const result = await callRun(client, {
      tool: process.execPath,
      args: ["-e", "process.stdout.write(process.cwd())"],
      cwd: dirA,
    });

    assert.equal(await realpath(result.stdout as string), await realpath(dirA));
    assert.equal(result.invocation.cwd, dirA);
  } finally {
    await client.close();
    await server.close();
    await rm(tempDir, { recursive: true, force: true });
  }
});

test("clients without roots capability fall back to server process.cwd() without stalling", async () => {
  const server = createAtriumServer();
  const client = new Client(
    { name: "no-roots-test", version: "1.0.0" },
    { capabilities: {} },
  );

  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  try {
    await server.connect(serverTransport);
    await client.connect(clientTransport);

    const result = await callRun(client, {
      tool: process.execPath,
      args: ["-e", "process.stdout.write(process.cwd())"],
    });

    assert.equal(result.ok, true);
    assert.equal(await realpath(result.stdout as string), await realpath(process.cwd()));
  } finally {
    await client.close();
    await server.close();
  }
});
