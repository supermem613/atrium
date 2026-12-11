import { describe, it } from "node:test";
import { strict as assert } from "node:assert";
import { setImmediate } from "node:timers/promises";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { InMemoryTransport } from "@modelcontextprotocol/sdk/inMemory.js";
import { AtriumServerOptions, createAtriumServer } from "../../src/server.js";

describe("MCP operation-cancel", () => {
  it("advertises operation-cancel in core MCP tools and cancels running operations cleanly", async () => {
    await withInMemoryClient(async (client) => {
      let childPid: number | undefined;

      try {
        const listedTools = await client.listTools();
        const cancelTool = listedTools.tools.find((tool) => tool.name === "operation-cancel");
        assert.ok(cancelTool, "expected operation-cancel tool to be listed");

        const inputSchema = cancelTool.inputSchema as Record<string, unknown>;
        const properties = inputSchema.properties as Record<string, unknown> | undefined;
        assert.ok(properties, "operation-cancel should expose properties");
        assertRecord(properties.operationId);
        assert.equal(properties.operationId.type, "string");
        assert.equal(properties.operationId.minLength, 1);
        assert.deepEqual(inputSchema.required, ["operationId"]);

        const started = await callJson(client, "run", {
          tool: process.execPath,
          args: ["-e", "setInterval(() => {}, 1000);"],
        });
        assert.equal(started.status, "running");
        assert.equal(typeof started.childPid, "number");
        assert.equal(typeof started.operationId, "string");
        childPid = started.childPid as number;

        const pending = await callJson(client, "operation-wait", {
          operationId: started.operationId,
        });
        assert.equal(pending.status, "continue");
        assert.equal(pending.childPid, started.childPid);

        const cancelled = await callJson(client, "operation-cancel", {
          operationId: started.operationId,
        });
        assert.equal(cancelled.ok, true);
        assert.equal(cancelled.status, "cancelled");
        assert.equal(cancelled.cancelled, true);
        assert.equal(cancelled.childPid, started.childPid);

        const deadline = Date.now() + 5_000;
        let childExited = false;
        while (Date.now() < deadline) {
          try {
            process.kill(childPid, 0);
          } catch (error) {
            if (isEsrch(error)) {
              childExited = true;
              break;
            }
            throw error;
          }
          await setImmediate();
        }
        assert.equal(childExited, true);

        const waitAfterCancel = await callJson(client, "operation-wait", {
          operationId: started.operationId,
        });
        assert.equal(waitAfterCancel.ok, false);
        assert.equal(waitAfterCancel.status, "cancelled");
        assertRecord(waitAfterCancel.error);
        assert.equal(waitAfterCancel.error.code, "Cancelled");

        const cancelledAgain = await callJson(client, "operation-cancel", {
          operationId: started.operationId,
        });
        assert.equal(cancelledAgain.ok, true);
        assert.equal(cancelledAgain.status, "cancelled");
        assert.equal(cancelledAgain.cancelled, false);
        assert.equal(cancelledAgain.alreadyTerminal, true);
      } finally {
        if (childPid !== undefined) {
          try {
            process.kill(childPid);
          } catch {
            // Child already exited before cleanup.
          }
        }
      }
    }, { backgroundHandoffAfterMs: 5, waitTimeoutMs: 50 });
  });

  it("resolves atrium-operation-cancel through schema and reports UnknownRun for missing ids", async () => {
    await withInMemoryClient(async (client) => {
      const schema = await callJson(client, "schema", {
        tool: "atrium-operation-cancel",
      });
      assert.equal(schema.ok, true);
      assert.equal(schema.source, "atrium");
      assertRecord(schema.data);
      assert.equal(schema.data.name, "operation-cancel");

      const missing = await callJson(client, "operation-cancel", {
        operationId: "missing-operation-id",
      });
      assert.equal(missing.ok, false);
      assert.equal(missing.status, "failed");
      assert.equal(missing.cancelled, false);
      assertRecord(missing.error);
      assert.equal(missing.error.code, "UnknownRun");
    }, { backgroundHandoffAfterMs: 5, waitTimeoutMs: 50 });
  });
});

async function withInMemoryClient<T>(
  callback: (client: Client) => Promise<T>,
  options?: AtriumServerOptions,
): Promise<T> {
  const [clientTransport, serverTransport] = InMemoryTransport.createLinkedPair();
  const client = new Client({ name: "atrium-test", version: "0.5.0" });
  const server = createAtriumServer(options);

  await Promise.all([
    client.connect(clientTransport),
    server.connect(serverTransport),
  ]);

  try {
    return await callback(client);
  } finally {
    await client.close();
    await server.close();
  }
}

async function callJson(
  client: Client,
  name: string,
  args: Record<string, unknown>,
): Promise<Record<string, unknown>> {
  const response = await client.callTool({ name, arguments: args });
  if (!("content" in response) || !Array.isArray(response.content)) {
    throw new Error("Expected MCP tool text content.");
  }

  const firstContent = response.content[0];
  assertRecord(firstContent);
  assert.equal(firstContent.type, "text");
  assertString(firstContent.text);
  return JSON.parse(firstContent.text) as Record<string, unknown>;
}

function assertRecord(value: unknown): asserts value is Record<string, unknown> {
  assert.equal(typeof value, "object");
  assert.notEqual(value, null);
  assert.equal(Array.isArray(value), false);
}

function assertString(value: unknown): asserts value is string {
  assert.equal(typeof value, "string");
}

function isEsrch(error: unknown): boolean {
  return error instanceof Error &&
    "code" in error &&
    (error as NodeJS.ErrnoException).code === "ESRCH";
}
