import { strict as assert } from "node:assert";
import { execFileSync, spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { describe, it } from "node:test";
import { adoptBackgroundRun, getBackgroundRun, waitForBackgroundRun } from "../../src/core/backgroundRuns.js";
import { startExecutableRun } from "../../src/core/runner.js";
import { atriumTempPath } from "../../src/core/tempPaths.js";

describe("background run reliability red regression", () => {
  // Guards Linux CI run 48698631705. Shared test handles hid an unref'ed wait
  // deadline. Awaited waits must keep Node alive, but idle watchers must not.
  for (const mode of ["in-process", "persisted", "legacy"] as const) {
    it(`${mode} waits return continue and let an otherwise idle process exit`, async () => {
      const directory = atriumTempPath("test-liveness", reliableOperationId(mode));
      await mkdir(directory, { recursive: true });
      const childScript = `
        import { mkdir, writeFile } from "node:fs/promises";
        import { dirname } from "node:path";
        import { adoptBackgroundRun, waitForBackgroundRun } from ${JSON.stringify(new URL("../../src/core/backgroundRuns.ts", import.meta.url).href)};
        import { atriumTempPath } from ${JSON.stringify(new URL("../../src/core/tempPaths.ts", import.meta.url).href)};
        const mode = ${JSON.stringify(mode)};
        const startedAt = new Date().toISOString();
        let operationId;
        if (mode === "in-process") {
          const handle = await adoptBackgroundRun({ startedAt, result: new Promise(() => {}) });
          operationId = handle.operationId;
        } else {
          operationId = "liveness-fixture";
          const resultPath = atriumTempPath("background-runs", operationId, "result.json");
          await mkdir(dirname(resultPath), { recursive: true });
          await writeFile(resultPath, JSON.stringify({
            ok: true, status: "running", operationId, resultPath, startedAt,
            ...(mode === "persisted" ? { ownerPid: process.pid } : {}),
          }));
        }
        const result = await waitForBackgroundRun(operationId, { requestSafeWaitMs: 50 });
        console.log(result.status);
      `;
      try {
        const stdout = execFileSync(process.execPath, ["--import", "tsx", "--input-type=module", "-e", childScript], {
          encoding: "utf8",
          // Measured at 200 ms. Keep startup headroom within the existing 10s test budget.
          timeout: 10_000,
          env: { ...process.env, TMPDIR: directory, TMP: directory, TEMP: directory },
        });
        assert.equal(stdout.trim(), "continue");
      } finally {
        await rm(directory, { recursive: true, force: true });
      }
    });
  }

  it("adopted background run persists numeric ownerPid matching process.pid into result.json", async () => {
    await withGate(async (gatePath) => {
      let handle: Awaited<ReturnType<typeof adoptBackgroundRun>> | undefined;
      try {
        const running = await startExecutableRun({
          tool: process.execPath,
          args: gateKeptNodeArgs(gatePath, "process.stdout.write('adopted-ok');"),
        });
        handle = await adoptBackgroundRun(running);

        const snapshot = JSON.parse(await readFile(handle.resultPath, "utf8")) as Record<string, unknown>;
        assert.equal(snapshot.ownerPid, process.pid);
        assert.equal(typeof snapshot.childPid, "number");

        await writeFile(gatePath, "exit\n", "utf8");
        await waitUntilStatus(handle.operationId, "completed");
      } finally {
        await writeFile(gatePath, "exit\n", "utf8");
        if (handle !== undefined) {
          await waitUntilStatus(handle.operationId, "completed");
          await rm(atriumTempPath("background-runs", handle.operationId), { recursive: true, force: true });
        }
      }
    });
  });

  it("persisted running snapshot with a dead ownerPid terminates with OwnerProcessExited instead of looping continue", async () => {
    const operationId = reliableOperationId("dead-owner");
    const directory = atriumTempPath("background-runs", operationId);
    const resultPath = join(directory, "result.json");
    const dead = spawn(process.execPath, ["-e", ""], { stdio: "ignore" });
    try {
      await once(dead, "close");
      assert.equal(typeof dead.pid, "number");

      await mkdir(directory, { recursive: true });
      await writeFile(resultPath, `${JSON.stringify({
        ok: true,
        status: "running",
        operationId,
        resultPath,
        startedAt: new Date().toISOString(),
        ownerPid: dead.pid,
      })}\n`, "utf8");

      const snapshot = await waitForBackgroundRun(operationId, { requestSafeWaitMs: 300 }) as Record<string, unknown>;
      assert.equal(snapshot.status, "failed", JSON.stringify(snapshot));
      assert.equal(snapshot.ok, false);
      assertRecord(snapshot.error);
      assert.equal(snapshot.error.code, "OwnerProcessExited");
    } finally {
      await rm(directory, { recursive: true, force: true });
    }
  });

  it("persisted running snapshot with an alive ownerPid or legacy snapshot without ownerPid still returns continue", async () => {
    const liveOperationId = reliableOperationId("live-owner");
    const legacyOperationId = reliableOperationId("legacy-owner");
    const liveDirectory = atriumTempPath("background-runs", liveOperationId);
    const legacyDirectory = atriumTempPath("background-runs", legacyOperationId);
    let liveChild: ChildProcess | undefined;

    await withGate(async (gatePath) => {
      liveChild = spawn(process.execPath, [
        "-e",
        gateKeptNodeSource(gatePath, "process.stdout.write('live-owner\\n');"),
      ], { stdio: "ignore" });
      await once(liveChild, "spawn");
      assert.equal(typeof liveChild.pid, "number");

      try {
        await mkdir(liveDirectory, { recursive: true });
        await mkdir(legacyDirectory, { recursive: true });

        const liveResultPath = join(liveDirectory, "result.json");
        await writeFile(liveResultPath, `${JSON.stringify({
          ok: true,
          status: "running",
          operationId: liveOperationId,
          resultPath: liveResultPath,
          startedAt: new Date().toISOString(),
          ownerPid: liveChild.pid,
        })}\n`, "utf8");

        const liveSnapshot = await waitForBackgroundRun(liveOperationId, { requestSafeWaitMs: 300 }) as Record<string, unknown>;
        assert.equal(liveSnapshot.status, "continue", JSON.stringify(liveSnapshot));

        const legacyResultPath = join(legacyDirectory, "result.json");
        await writeFile(legacyResultPath, `${JSON.stringify({
          ok: true,
          status: "running",
          operationId: legacyOperationId,
          resultPath: legacyResultPath,
          startedAt: new Date().toISOString(),
        })}\n`, "utf8");

        const legacySnapshot = await waitForBackgroundRun(legacyOperationId, { requestSafeWaitMs: 300 }) as Record<string, unknown>;
        assert.equal(legacySnapshot.status, "continue", JSON.stringify(legacySnapshot));
      } finally {
        await writeFile(gatePath, "exit\n", "utf8");
        await waitForChildExit(liveChild);
        await rm(liveDirectory, { recursive: true, force: true });
        await rm(legacyDirectory, { recursive: true, force: true });
      }
    });
  });

  it("concurrent getBackgroundRun and waitForBackgroundRun during rapid persistSnapshot updates never return UnknownRun", async () => {
    const operationId = reliableOperationId("concurrent-replacement");
    const directory = atriumTempPath("background-runs", operationId);
    const resultPath = join(directory, "result.json");
    let child: ChildProcess | undefined;

    await withGate(async (gatePath) => {
      child = spawn(process.execPath, [
        "-e",
        [
          "const fs=require('node:fs');",
          `const gate=${JSON.stringify(gatePath)};`,
          "const timer=setInterval(()=>{process.stdout.write('tick\\\\n');if(fs.existsSync(gate)){clearInterval(timer);process.exit(0);}},2);",
        ].join(""),
      ], { stdio: "ignore" });
      await once(child, "spawn");
      assert.equal(typeof child.pid, "number");

      try {
        await mkdir(directory, { recursive: true });
        await writeSnapshotReplacement(resultPath, {
          ok: true,
          status: "running",
          operationId,
          resultPath,
          startedAt: new Date().toISOString(),
          ownerPid: child.pid,
          stdoutBytes: 0,
        });

        const unknowns: Record<string, unknown>[] = [];
        const pollGet = (async () => {
          for (let index = 0; index < 100; index += 1) {
            const snapshot = await getBackgroundRun(operationId) as Record<string, unknown>;
            if ((snapshot.error as { code?: unknown } | undefined)?.code === "UnknownRun") {
              unknowns.push(snapshot);
            }
            await new Promise((resolve) => setImmediate(resolve));
          }
        })();
        const pollWait = (async () => {
          for (let index = 0; index < 100; index += 1) {
            const snapshot = await waitForBackgroundRun(operationId, { requestSafeWaitMs: 5 }) as Record<string, unknown>;
            if ((snapshot.error as { code?: unknown } | undefined)?.code === "UnknownRun") {
              unknowns.push(snapshot);
            }
            await new Promise((resolve) => setImmediate(resolve));
          }
        })();
        const rapidReplacement = (async () => {
          for (let index = 1; index <= 100; index += 1) {
            await writeSnapshotReplacement(resultPath, {
              ok: true,
              status: "running",
              operationId,
              resultPath,
              startedAt: new Date().toISOString(),
              ownerPid: child?.pid,
              stdoutBytes: index,
            });
            await new Promise((resolve) => setImmediate(resolve));
          }
        })();

        await Promise.all([pollGet, pollWait, rapidReplacement]);
        assert.deepEqual(unknowns, [], `rapid replacement returned UnknownRun: ${JSON.stringify(unknowns)}`);

        await rm(resultPath, { force: true });
        await rm(`${resultPath}.previous`, { force: true });
        const absentGet = getBackgroundRun(operationId);
        const absentWait = waitForBackgroundRun(operationId, { requestSafeWaitMs: 5 });
        await new Promise((resolve) => setTimeout(resolve, 20));
        await writeSnapshotReplacement(resultPath, {
          ok: true,
          status: "running",
          operationId,
          resultPath,
          startedAt: new Date().toISOString(),
          ownerPid: child.pid,
          stdoutBytes: 101,
        });

        const [absentGetSnapshot, absentWaitSnapshot] = await Promise.all([absentGet, absentWait]);
        assert.notEqual(absentGetSnapshot.error?.code, "UnknownRun", JSON.stringify(absentGetSnapshot));
        const absentWaitErrorCode = absentWaitSnapshot.status === "continue" ? undefined : absentWaitSnapshot.error?.code;
        assert.notEqual(absentWaitErrorCode, "UnknownRun", JSON.stringify(absentWaitSnapshot));
      } finally {
        await writeFile(gatePath, "exit\n", "utf8");
        if (child !== undefined) {
          await waitForChildExit(child);
        }
        await rm(directory, { recursive: true, force: true });
      }
    });
  });
});

function gateKeptNodeSource(gatePath: string, prelude: string): string {
  return [
    "const fs=require('node:fs');",
    `const gate=${JSON.stringify(gatePath)};`,
    prelude,
    "const timer=setInterval(()=>{if(fs.existsSync(gate)){clearInterval(timer);process.exit(0);}},10);",
  ].join("");
}

function gateKeptNodeArgs(gatePath: string, prelude: string): string[] {
  return ["-e", gateKeptNodeSource(gatePath, prelude)];
}

async function withGate<T>(callback: (gatePath: string) => Promise<T>): Promise<T> {
  const gateDir = atriumTempPath("test-gates");
  const gatePath = join(gateDir, `reliability-gate-${Date.now()}-${process.pid}-${Math.random().toString(16).slice(2)}.flag`);
  await mkdir(gateDir, { recursive: true });
  try {
    return await callback(gatePath);
  } finally {
    await rm(gatePath, { force: true });
  }
}

async function waitUntilStatus(operationId: string, status: string): Promise<Record<string, unknown>> {
  const deadline = Date.now() + 5_000;
  let snapshot = await waitForBackgroundRun(operationId, { requestSafeWaitMs: 50 }) as Record<string, unknown>;
  while (snapshot.status !== status && Date.now() < deadline) {
    await new Promise((resolve) => setImmediate(resolve));
    snapshot = await waitForBackgroundRun(operationId, { requestSafeWaitMs: 50 }) as Record<string, unknown>;
  }
  assert.equal(snapshot.status, status, JSON.stringify(snapshot));
  return snapshot;
}

async function waitForChildExit(child: ChildProcess): Promise<void> {
  if (child.exitCode !== null || child.signalCode !== null) {
    return;
  }
  await once(child, "close");
}

async function writeSnapshotReplacement(resultPath: string, snapshot: Record<string, unknown>): Promise<void> {
  const replacementPath = `${resultPath}.${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}.next`;
  const previousPath = `${resultPath}.previous`;
  await rm(previousPath, { force: true });
  await writeFile(replacementPath, `${JSON.stringify(snapshot)}\n`, "utf8");

  let movedPrevious = false;
  try {
    await rename(resultPath, previousPath);
    movedPrevious = true;
  } catch (error) {
    if (!(error instanceof Error && "code" in error && error.code === "ENOENT")) {
      throw error;
    }
  }

  try {
    await rename(replacementPath, resultPath);
  } catch (error) {
    if (movedPrevious) {
      await rename(previousPath, resultPath);
    }
    throw error;
  }

  if (movedPrevious) {
    await rm(previousPath, { force: true });
  }
}

function reliableOperationId(label: string): string {
  return `atrium-${label}-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
}

function assertRecord(value: unknown): asserts value is Record<string, unknown> {
  assert.equal(typeof value, "object");
  assert.notEqual(value, null);
  assert.equal(Array.isArray(value), false);
}
