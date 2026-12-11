import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { setTimeout as waitForTimeout } from "node:timers/promises";
import test from "node:test";

import * as backgroundRuns from "../../src/core/backgroundRuns.js";
import { ExecutionQueue } from "../../src/core/executionQueue.js";
import { startExecutableRun } from "../../src/core/runner.js";
import { atriumTempPath } from "../../src/core/tempPaths.js";

interface TestHandle {
  ok: true;
  status: "running";
  operationId: string;
  resultPath: string;
  startedAt: string;
  childPid?: number;
}

interface TestSnapshot {
  ok: boolean;
  status: "running" | "continue" | "completed" | "cancelled" | "failed";
  operationId: string;
  resultPath: string;
  startedAt: string;
  completedAt?: string;
  childPid?: number;
  error?: {
    code: string;
    message: string;
  };
  [key: string]: unknown;
}

interface CancelResponse extends Record<string, unknown> {
  ok: boolean;
  status: "cancelled" | "completed" | "failed";
  cancelled: boolean;
  operationId?: string;
  childPid?: number;
  completedAt?: string;
  alreadyTerminal?: boolean;
  error?: {
    code: string;
    message: string;
  };
}

type CancelFunction = (operationId: string) => Promise<CancelResponse>;

interface DeferredResult {
  promise: Promise<unknown>;
  resolve(value: unknown): void;
}

function createDeferredResult(): DeferredResult {
  let resolvePromise: ((value: unknown) => void) | undefined;
  const promise = new Promise<unknown>((resolve) => {
    resolvePromise = resolve;
  });
  return {
    promise,
    resolve(value: unknown): void {
      resolvePromise?.(value);
    },
  };
}

function isPidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error instanceof Error && "code" in error) {
      const code = String((error as NodeJS.ErrnoException).code);
      if (code === "ESRCH") {
        return false;
      }
      if (code === "EPERM") {
        return true;
      }
    }
    return false;
  }
}

async function waitUntil(predicate: () => boolean | Promise<boolean>, timeoutMs: number): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await predicate()) {
      return;
    }
    await waitForTimeout(10);
  }
  if (await predicate()) {
    return;
  }
  throw new Error(`Timed out after ${timeoutMs}ms waiting for condition`);
}

async function terminatePid(pid: number | undefined): Promise<void> {
  if (pid === undefined || !isPidAlive(pid)) {
    return;
  }
  try {
    process.kill(pid, "SIGKILL");
  } catch {
    // The process may have exited between the liveness check and termination.
  }
  try {
    await waitUntil(() => !isPidAlive(pid), 500);
  } catch {
    // Cleanup is best-effort, while every assertion is still reported normally.
  }
}

async function removeTempDir(path: string): Promise<void> {
  for (let attempt = 0; attempt < 10; attempt += 1) {
    try {
      await rm(path, { recursive: true, force: true });
      return;
    } catch (error) {
      const code = error instanceof Error && "code" in error
        ? String((error as NodeJS.ErrnoException).code)
        : "";
      if (code !== "EBUSY" && code !== "EPERM" && code !== "ENOTEMPTY") {
        throw error;
      }
      await waitForTimeout(50);
    }
  }
  try {
    await rm(path, { recursive: true, force: true });
  } catch (error) {
    const code = error instanceof Error && "code" in error
      ? String((error as NodeJS.ErrnoException).code)
      : "";
    if (code !== "EBUSY" && code !== "EPERM" && code !== "ENOTEMPTY") {
      throw error;
    }
  }
}

function getCancelFunction(): CancelFunction | undefined {
  return (backgroundRuns as unknown as { cancelBackgroundRun?: CancelFunction }).cancelBackgroundRun;
}

test("exposes childPid on handoff and continue envelopes and cancels owned process trees cleanly", { timeout: 20_000 }, async () => {
  const tempDir = await mkdtemp(join(tmpdir(), "atrium-operation-cancel-"));
  const grandchildPidFile = join(tempDir, "grandchild.pid");
  let handle: TestHandle | undefined;
  let childPid: number | undefined;
  let grandchildPid: number | undefined;

  const sibling = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000);"], {
    stdio: "ignore",
    windowsHide: true,
  });

  try {
    assert.equal(typeof sibling.pid, "number");
    const siblingPid = sibling.pid as number;

    const childScript = [
      "const fs = require(\"node:fs\");",
      "const { spawn } = require(\"node:child_process\");",
      `const grandchild = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000);"], { stdio: "ignore", windowsHide: true });`,
      `fs.writeFileSync(${JSON.stringify(grandchildPidFile)}, String(grandchild.pid));`,
      "setInterval(() => {}, 1000);",
    ].join("");

    const running = await startExecutableRun({
      tool: process.execPath,
      args: ["-e", childScript],
      cwd: tmpdir(),
      timeoutMs: 60_000,
    });
    childPid = running.getPid?.();
    handle = await backgroundRuns.adoptBackgroundRun(running) as unknown as TestHandle;

    assert.equal(typeof handle.childPid, "number");
    assert.equal(Number.isInteger(handle.childPid), true);
    assert.ok((handle.childPid as number) > 0);

    const pending = await backgroundRuns.waitForBackgroundRun(handle.operationId, {
      requestSafeWaitMs: 1,
    }) as unknown as TestSnapshot;
    assert.equal(pending.status, "continue");
    assert.equal(pending.childPid, handle.childPid);

    await waitUntil(async () => {
      try {
        const text = await readFile(grandchildPidFile, "utf8");
        const parsed = Number(text.trim());
        if (!Number.isInteger(parsed) || parsed <= 0) {
          return false;
        }
        grandchildPid = parsed;
        return true;
      } catch {
        return false;
      }
    }, 3000);

    assert.equal(isPidAlive(handle.childPid as number), true);
    assert.equal(isPidAlive(grandchildPid as number), true);

    const cancelBackgroundRun = getCancelFunction();
    assert.equal(typeof cancelBackgroundRun, "function");

    const cancelled = await (cancelBackgroundRun as CancelFunction)(handle.operationId);
    assert.equal(cancelled.ok, true);
    assert.equal(cancelled.status, "cancelled");
    assert.equal(cancelled.cancelled, true);
    assert.equal(cancelled.operationId, handle.operationId);
    assert.equal(cancelled.childPid, handle.childPid);
    assert.equal(typeof cancelled.completedAt, "string");

    await waitUntil(() => !isPidAlive(handle?.childPid as number), 5000);
    await waitUntil(() => !isPidAlive(grandchildPid as number), 5000);
    assert.equal(isPidAlive(siblingPid), true);

    const fetched = await backgroundRuns.getBackgroundRun(handle.operationId) as unknown as TestSnapshot;
    assert.equal(fetched.ok, false);
    assert.equal(fetched.status, "cancelled");
    assert.equal(fetched.childPid, handle.childPid);
    assert.equal(fetched.error?.code, "Cancelled");

    const waited = await backgroundRuns.waitForBackgroundRun(handle.operationId, {
      requestSafeWaitMs: 1,
    }) as unknown as TestSnapshot;
    assert.equal(waited.ok, false);
    assert.equal(waited.status, "cancelled");
    assert.equal(waited.childPid, handle.childPid);
    assert.equal(waited.error?.code, "Cancelled");

    const persisted = JSON.parse(await readFile(handle.resultPath, "utf8")) as TestSnapshot;
    assert.equal(persisted.status, "cancelled");
    assert.equal(persisted.childPid, handle.childPid);
  } finally {
    if (grandchildPid === undefined) {
      try {
        const text = await readFile(grandchildPidFile, "utf8");
        const parsed = Number(text.trim());
        if (Number.isInteger(parsed) && parsed > 0) {
          grandchildPid = parsed;
        }
      } catch {
        // The grandchild may not have written its PID yet.
      }
    }
    await terminatePid(grandchildPid);
    await terminatePid(childPid ?? handle?.childPid);
    if (typeof sibling.pid === "number") {
      await terminatePid(sibling.pid);
    } else {
      sibling.kill("SIGKILL");
    }
    await removeTempDir(tempDir);
  }
});

test("omits childPid for non-subprocess background tasks and preserves cancelled state on late settlement", { timeout: 10_000 }, async () => {
  const deferred = createDeferredResult();
  const runningTask = {
    startedAt: new Date().toISOString(),
    result: deferred.promise,
  };

  const handle = await backgroundRuns.adoptBackgroundRun(runningTask) as unknown as TestHandle;
  assert.equal(handle.childPid, undefined);

  const pending = await backgroundRuns.waitForBackgroundRun(handle.operationId, {
    requestSafeWaitMs: 1,
  }) as unknown as TestSnapshot;
  assert.equal(pending.childPid, undefined);

  const cancelBackgroundRun = getCancelFunction();
  assert.equal(typeof cancelBackgroundRun, "function");

  const cancelled = await (cancelBackgroundRun as CancelFunction)(handle.operationId);
  assert.equal(cancelled.ok, true);
  assert.equal(cancelled.status, "cancelled");
  assert.equal(cancelled.cancelled, true);

  deferred.resolve({ ok: true });
  await deferred.promise;
  await waitUntil(async () => {
    const snapshot = await backgroundRuns.getBackgroundRun(handle.operationId) as unknown as TestSnapshot;
    return snapshot.status === "cancelled";
  }, 1000);

  const fetched = await backgroundRuns.getBackgroundRun(handle.operationId) as unknown as TestSnapshot;
  assert.equal(fetched.status, "cancelled");
});

test("handles idempotent cancel, completed runs, queued runs, UnknownRun, dead-owner refusal, and cancel.json IPC", { timeout: 30_000 }, async () => {
  const tempDirs: string[] = [];
  const pids: number[] = [];

  try {
    const cancelledTempDir = await mkdtemp(join(tmpdir(), "atrium-cancel-idempotent-"));
    tempDirs.push(cancelledTempDir);
    const cancelledRunning = await startExecutableRun({
      tool: process.execPath,
      args: ["-e", "setInterval(() => {}, 1000);"],
      cwd: tmpdir(),
      timeoutMs: 60_000,
    });
    const cancelledHandle = await backgroundRuns.adoptBackgroundRun(cancelledRunning) as unknown as TestHandle;
    const cancelledPid = cancelledRunning.getPid?.();
    if (typeof cancelledPid === "number") {
      pids.push(cancelledPid);
    }

    const cancelBackgroundRun = getCancelFunction();
    assert.equal(typeof cancelBackgroundRun, "function");

    const firstCancel = await (cancelBackgroundRun as CancelFunction)(cancelledHandle.operationId);
    assert.equal(firstCancel.status, "cancelled");
    assert.equal(firstCancel.cancelled, true);

    const repeatCancel = await (cancelBackgroundRun as CancelFunction)(cancelledHandle.operationId);
    assert.equal(repeatCancel.ok, true);
    assert.equal(repeatCancel.status, "cancelled");
    assert.equal(repeatCancel.cancelled, false);
    assert.equal(repeatCancel.alreadyTerminal, true);

    const completedTempDir = await mkdtemp(join(tmpdir(), "atrium-cancel-completed-"));
    tempDirs.push(completedTempDir);
    const completedRunning = await startExecutableRun({
      tool: process.execPath,
      args: ["-e", "process.exit(0);"],
      cwd: tmpdir(),
      timeoutMs: 60_000,
    });
    const completedHandle = await backgroundRuns.adoptBackgroundRun(completedRunning) as unknown as TestHandle;
    await waitUntil(async () => {
      const snapshot = await backgroundRuns.getBackgroundRun(completedHandle.operationId) as unknown as TestSnapshot;
      return snapshot.status !== "running";
    }, 3000);

    const completedCancel = await (cancelBackgroundRun as CancelFunction)(completedHandle.operationId);
    assert.equal(completedCancel.ok, true);
    assert.equal(completedCancel.status, "completed");
    assert.equal(completedCancel.cancelled, false);
    assert.equal(completedCancel.alreadyTerminal, true);

    const unknownCancel = await (cancelBackgroundRun as CancelFunction)("unknown-operation");
    assert.equal(unknownCancel.ok, false);
    assert.equal(unknownCancel.status, "failed");
    assert.equal(unknownCancel.cancelled, false);
    assert.equal(unknownCancel.error?.code, "UnknownRun");

    const unsafeCancel = await (cancelBackgroundRun as CancelFunction)("..\\outside");
    assert.equal(unsafeCancel.ok, false);
    assert.equal(unsafeCancel.status, "failed");
    assert.equal(unsafeCancel.cancelled, false);
    assert.equal(unsafeCancel.error?.code, "UnknownRun");

    const queueTempDir = await mkdtemp(join(tmpdir(), "atrium-cancel-queue-"));
    tempDirs.push(queueTempDir);
    const markerFile = join(queueTempDir, "spawned.marker");
    const queue = new ExecutionQueue(1);

    const run1 = await startExecutableRun({
      tool: process.execPath,
      args: ["-e", "setInterval(() => {}, 1000);"],
      cwd: tmpdir(),
      timeoutMs: 60_000,
    }, { executionQueue: queue });
    await backgroundRuns.adoptBackgroundRun(run1);
    await waitUntil(() => typeof run1.getPid === "function" && typeof run1.getPid() === "number", 3000);
    const run1Pid = run1.getPid?.();
    if (typeof run1Pid === "number") {
      pids.push(run1Pid);
    }

    const run2Script = `require("node:fs").writeFileSync(${JSON.stringify(markerFile)}, "spawned"); setInterval(() => {}, 1000);`;
    const run2 = await startExecutableRun({
      tool: process.execPath,
      args: ["-e", run2Script],
      cwd: tmpdir(),
      timeoutMs: 60_000,
    }, { executionQueue: queue });
    const run2Handle = await backgroundRuns.adoptBackgroundRun(run2) as unknown as TestHandle;
    const queuedCancel = await (cancelBackgroundRun as CancelFunction)(run2Handle.operationId);
    assert.equal(queuedCancel.status, "cancelled");
    await terminatePid(run1Pid);
    await run1.result;

    await waitUntil(async () => {
      const snapshot = await backgroundRuns.getBackgroundRun(run2Handle.operationId) as unknown as TestSnapshot;
      return snapshot.status === "cancelled";
    }, 3000);
    const run2Snapshot = await backgroundRuns.getBackgroundRun(run2Handle.operationId) as unknown as TestSnapshot;
    assert.equal(run2Snapshot.status, "cancelled");

    try {
      await readFile(markerFile, "utf8");
      assert.fail("queued run wrote its marker after cancellation");
    } catch (error) {
      if (error instanceof assert.AssertionError) {
        throw error;
      }
    }

    const sibling = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000);"], {
      stdio: "ignore",
      windowsHide: true,
    });
    assert.equal(typeof sibling.pid, "number");
    const siblingPid = sibling.pid as number;

    try {
      const deadOwnerOperationId = `atrium-dead-owner-${randomUUID()}`;
      const deadOwnerDir = atriumTempPath("background-runs", deadOwnerOperationId);
      await mkdir(deadOwnerDir, { recursive: true });
      const deadOwnerResultPath = join(deadOwnerDir, "result.json");
      await writeFile(deadOwnerResultPath, `${JSON.stringify({
        ok: true,
        status: "running",
        operationId: deadOwnerOperationId,
        resultPath: deadOwnerResultPath,
        startedAt: new Date().toISOString(),
        ownerPid: 99999999,
        childPid: siblingPid,
      })}\n`, "utf8");

      const deadOwnerCancel = await (cancelBackgroundRun as CancelFunction)(deadOwnerOperationId);
      assert.equal(deadOwnerCancel.ok, false);
      assert.equal(deadOwnerCancel.status, "failed");
      assert.equal(deadOwnerCancel.cancelled, false);
      assert.equal(deadOwnerCancel.error?.code, "OwnerProcessExited");
      assert.equal(isPidAlive(siblingPid), true);
    } finally {
      await terminatePid(sibling.pid);
    }

    const ipcTempDir = await mkdtemp(join(tmpdir(), "atrium-cancel-ipc-"));
    tempDirs.push(ipcTempDir);
    const ipcRunning = await startExecutableRun({
      tool: process.execPath,
      args: ["-e", "setInterval(() => {}, 1000);"],
      cwd: tmpdir(),
      timeoutMs: 60_000,
    });
    const ipcHandle = await backgroundRuns.adoptBackgroundRun(ipcRunning) as unknown as TestHandle;
    const ipcPid = ipcRunning.getPid?.();
    if (typeof ipcPid === "number") {
      pids.push(ipcPid);
    }

    await mkdir(dirname(ipcHandle.resultPath), { recursive: true });
    await writeFile(join(dirname(ipcHandle.resultPath), "cancel.json"), `${JSON.stringify({
      operationId: ipcHandle.operationId,
      ownerPid: process.pid,
      requestedAt: new Date().toISOString(),
      childPid: ipcHandle.childPid,
    })}\n`, "utf8");

    const ipcWaited = await backgroundRuns.waitForBackgroundRun(ipcHandle.operationId, {
      requestSafeWaitMs: 4000,
    }) as unknown as TestSnapshot;
    assert.equal(ipcWaited.status, "cancelled");
    assert.equal(typeof ipcWaited.childPid, "number");
    await waitUntil(() => !isPidAlive(ipcWaited.childPid as number), 5000);
  } finally {
    for (const pid of pids) {
      await terminatePid(pid);
    }
    for (const tempDir of tempDirs) {
      await removeTempDir(tempDir);
    }
  }
});
