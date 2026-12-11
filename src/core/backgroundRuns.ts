import { access, mkdir, readFile, rename, rm, watch, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { randomUUID } from "node:crypto";
import { setImmediate as waitForImmediate, setTimeout as waitForTimeout } from "node:timers/promises";
import { OutputValue } from "./artifacts.js";
import { sanitizePerfAttributes } from "./perf.js";
import { RunExecutableInput, RunningExecutable, RunningExecutableProgress } from "./runner.js";
import { atriumTempPath } from "./tempPaths.js";

export type BackgroundRunStatus = "running" | "completed" | "failed" | "cancelled";

export const defaultLongRunningTimeoutMs = 14_400_000;
export const defaultRequestSafeResponseBudgetMs = 10_000;
export const defaultWaitTimeoutMs = defaultRequestSafeResponseBudgetMs;

// Single resolution point for the handoff and wait budgets. Tests assert the
// resolved default here instead of waiting one out, so this must stay the only
// place server.ts substitutes a missing budget.
export function resolveRequestSafeBudgetMs(override?: number): number {
  return override ?? defaultRequestSafeResponseBudgetMs;
}

export interface OperationNextCheck {
  tool: "atrium.operation-wait";
  arguments: {
    operationId: string;
  };
  callInMs: number;
}

export interface BackgroundRunHandle {
  ok: true;
  status: "running";
  operationId: string;
  resultPath: string;
  startedAt: string;
  childPid?: number;
  nextCheck: OperationNextCheck;
  message: string;
  stdoutBytes?: number;
  stderrBytes?: number;
}

export interface BackgroundRunCancelResult extends Record<string, unknown> {
  ok: boolean;
  status: "cancelled" | "completed" | "failed";
  cancelled: boolean;
  operationId: string;
  resultPath: string;
  startedAt: string;
  completedAt?: string;
  alreadyTerminal?: boolean;
  ownerPid?: number;
  childPid?: number;
  message?: string;
  error?: {
    code: string;
    message: string;
  };
}

export interface BackgroundRunSnapshot extends Record<string, unknown> {
  ok: boolean;
  status: BackgroundRunStatus;
  operationId: string;
  resultPath: string;
  startedAt: string;
  completedAt?: string;
  ownerPid?: number;
  childPid?: number;
  result?: unknown;
  error?: {
    code: string;
    message: string;
  };
  nextCheck?: OperationNextCheck;
  message?: string;
  stdout?: OutputValue;
  stderr?: OutputValue;
  stdoutBytes?: number;
  stderrBytes?: number;
}

export interface BackgroundRunWaitOptions {
  requestSafeWaitMs?: number;
}

export type BackgroundRunWaitResult = BackgroundRunSnapshot | BackgroundRunWaitContinue;

export interface BackgroundRunWaitContinue extends Record<string, unknown> {
  ok: true;
  status: "continue";
  operationId: string;
  resultPath: string;
  startedAt: string;
  childPid?: number;
  nextWaitAfterMs: number;
  mustReissueWait: true;
  nextCheck: OperationNextCheck;
  message: string;
  stdoutBytes?: number;
  stderrBytes?: number;
}

interface BackgroundRunRecord {
  operationId: string;
  resultPath: string;
  startedAt: string;
  completedAt?: string;
  status: BackgroundRunStatus;
  ownerPid: number;
  childPid?: number;
  getChildPid: () => number | undefined;
  result?: unknown;
  error?: {
    code: string;
    message: string;
  };
  progress: RunningExecutableProgress;
  syncProgress: () => void;
  completion: Promise<void>;
  cancelOperation?: () => Promise<void>;
  cancelPromise?: Promise<BackgroundRunCancelResult>;
  cancelledSettled: boolean;
  waiters: Set<(event: "wake") => void>;
  watcherController?: AbortController;
}

const runs = new Map<string, BackgroundRunRecord>();

export interface RunningBackgroundTask {
  startedAt: string;
  progress?: Readonly<RunningExecutableProgress>;
  result: Promise<unknown>;
  cancel?: () => Promise<void> | void;
}

export async function adoptBackgroundRun(running: RunningExecutable | RunningBackgroundTask): Promise<BackgroundRunHandle> {
  const operationId = createOperationId();
  const directory = atriumTempPath("background-runs", operationId);
  const resultPath = join(directory, "result.json");
  const record: BackgroundRunRecord = {
    operationId,
    resultPath,
    startedAt: running.startedAt,
    status: "running",
    ownerPid: process.pid,
    getChildPid: () => isRunningExecutable(running) ? running.getPid?.() : undefined,
    progress: createProgressSnapshot(),
    syncProgress: () => {},
    completion: Promise.resolve(),
    cancelledSettled: false,
    waiters: new Set(),
  };
  record.cancelOperation = isRunningExecutable(running)
    ? running.cancel
    : running.cancel !== undefined
      ? async () => {
        await running.cancel?.();
      }
      : undefined;
  record.childPid = record.getChildPid();
  record.progress = isRunningExecutable(running) ? copyProgressSnapshot(running.progress) : createProgressSnapshot();
  record.syncProgress = () => {
    if (!isRunningExecutable(running)) {
      return;
    }

    record.progress = copyProgressSnapshot(running.progress);
    record.childPid = record.getChildPid();
  };
  await mkdir(directory, { recursive: true });
  if (isRunningExecutable(running) && running.getPid !== undefined) {
    const childPidDeadline = Date.now() + 200;
    let resultSettled = false;
    void running.result.then(
      () => {
        resultSettled = true;
      },
      () => {
        resultSettled = true;
      },
    );
    while (record.childPid === undefined && !resultSettled && Date.now() < childPidDeadline) {
      await waitForImmediate();
      record.childPid = record.getChildPid();
    }
  }
  runs.set(operationId, record);
  await persistSnapshot(record);
  startBackgroundRunCancelWatcher(record);
  record.completion = executeBackgroundRun(record, running);

  return toHandle(record);
}

export async function cancelBackgroundRun(operationId: string): Promise<BackgroundRunCancelResult> {
  if (!isSafeOperationId(operationId)) {
    return {
      ok: false,
      status: "failed",
      cancelled: false,
      operationId,
      resultPath: "",
      startedAt: "",
      error: {
        code: "UnknownRun",
        message: "Operation id must be a single safe path segment.",
      },
    };
  }

  const record = runs.get(operationId);
  if (record !== undefined) {
    record.syncProgress();

    if (record.status === "completed" || record.status === "failed") {
      return terminalInMemoryCancelResult(record);
    }
    if (record.status === "cancelled") {
      if (record.cancelledSettled) {
        return terminalInMemoryCancelResult(record);
      }
      if (record.cancelPromise !== undefined) {
        return record.cancelPromise;
      }
      return terminalInMemoryCancelResult(record);
    }

    record.status = "cancelled";
    record.syncProgress();
    stopBackgroundRunCancelWatcher(record);
    wakeBackgroundRunWaiters(record);

    record.cancelPromise = (async (): Promise<BackgroundRunCancelResult> => {
      try {
        await record.cancelOperation?.();
      } catch {
        // Cancellation still transitions the owned run to a deterministic terminal state.
      }
      record.completedAt = new Date().toISOString();
      record.error = {
        code: "Cancelled",
        message: "Operation was cancelled.",
      };
      record.syncProgress();
      try {
        await persistSnapshot(record);
      } catch {
        // Return the in-memory terminal state even if persistence is temporarily unavailable.
      }
      record.cancelledSettled = true;
      wakeBackgroundRunWaiters(record);
      return {
        ok: true,
        status: "cancelled",
        cancelled: true,
        operationId: record.operationId,
        resultPath: record.resultPath,
        startedAt: record.startedAt,
        completedAt: record.completedAt,
        ownerPid: record.ownerPid,
        ...(record.childPid !== undefined ? { childPid: record.childPid } : {}),
        message: "Operation cancelled.",
      };
    })();
    return record.cancelPromise;
  }

  const persisted = await readAvailablePersistedSnapshot(operationId);
  if (persisted.error?.code === "UnknownRun") {
    return {
      ok: false,
      status: "failed",
      cancelled: false,
      operationId,
      resultPath: persisted.resultPath,
      startedAt: persisted.startedAt,
      error: {
        code: "UnknownRun",
        message: persisted.error.message,
      },
    };
  }

  if (persisted.status === "completed" || persisted.status === "failed" || persisted.status === "cancelled") {
    return terminalPersistedCancelResult(persisted);
  }

  if (typeof persisted.ownerPid !== "number") {
    return {
      ok: false,
      status: "failed",
      cancelled: false,
      operationId,
      resultPath: persisted.resultPath,
      startedAt: persisted.startedAt,
      ownerPid: undefined,
      ...(persisted.childPid !== undefined ? { childPid: persisted.childPid } : {}),
      error: {
        code: "CancelNotAcknowledged",
        message: "The owner process could not be verified.",
      },
    };
  }

  if (!isProcessAlive(persisted.ownerPid)) {
    const reconciled = await reconcileAbandonedRun(operationId, persisted);
    return {
      ok: false,
      status: "failed",
      cancelled: false,
      operationId,
      resultPath: reconciled.resultPath,
      startedAt: reconciled.startedAt,
      completedAt: reconciled.completedAt,
      ownerPid: typeof reconciled.ownerPid === "number" ? reconciled.ownerPid : persisted.ownerPid,
      ...(typeof reconciled.childPid === "number"
        ? { childPid: reconciled.childPid }
        : persisted.childPid !== undefined
          ? { childPid: persisted.childPid }
          : {}),
      error: reconciled.error ?? {
        code: "OwnerProcessExited",
        message: `Owner process ${persisted.ownerPid} exited before the background run completed.`,
      },
    };
  }

  await writeCancelJson(persisted);
  const acknowledged = await waitForPersistedCancellation(persisted);
  if (acknowledged !== undefined) {
    if (acknowledged.status === "cancelled") {
      return {
        ok: true,
        status: "cancelled",
        cancelled: true,
        operationId,
        resultPath: acknowledged.resultPath,
        startedAt: acknowledged.startedAt,
        completedAt: acknowledged.completedAt,
        ownerPid: acknowledged.ownerPid,
        ...(acknowledged.childPid !== undefined ? { childPid: acknowledged.childPid } : {}),
        message: "Operation cancelled.",
      };
    }
    return terminalPersistedCancelResult(acknowledged);
  }

  const latest = await readAvailablePersistedSnapshot(operationId);
  const latestStatus = latest.status === "cancelled"
    ? "cancelled"
    : latest.status === "completed"
      ? "completed"
      : "failed";
  if (latest.status === "cancelled") {
    return {
      ok: true,
      status: "cancelled",
      cancelled: true,
      operationId,
      resultPath: latest.resultPath,
      startedAt: latest.startedAt,
      completedAt: latest.completedAt,
      ownerPid: latest.ownerPid,
      ...(latest.childPid !== undefined ? { childPid: latest.childPid } : {}),
      message: "Operation cancelled.",
    };
  }
  if (latest.status === "completed") {
    return terminalPersistedCancelResult(latest);
  }

  return {
    ok: false,
    status: latestStatus,
    cancelled: false,
    operationId,
    resultPath: latest.resultPath,
    startedAt: latest.startedAt,
    completedAt: latest.completedAt,
    ownerPid: latest.ownerPid,
    ...(latest.childPid !== undefined ? { childPid: latest.childPid } : {}),
    error: {
      code: "CancelNotAcknowledged",
      message: "The operation cancellation was not acknowledged within 5000ms.",
    },
  };
}

export async function getBackgroundRun(operationId: string): Promise<BackgroundRunSnapshot> {
  if (!isSafeOperationId(operationId)) {
    return unknownRun(operationId, "", "Operation id must be a single safe path segment.");
  }

  const record = runs.get(operationId);
  if (record === undefined) {
    const persisted = await readAvailablePersistedSnapshot(operationId);
    if (persisted.status === "running") {
      return reconcileAbandonedRun(operationId, persisted);
    }
    return persisted;
  }

  return toSnapshot(record);
}

export async function waitForBackgroundRun(operationId: string, options: BackgroundRunWaitOptions = {}): Promise<BackgroundRunWaitResult> {
  if (!isSafeOperationId(operationId)) {
    return unknownRun(operationId, "", "Operation id must be a single safe path segment.");
  }

  const waitMs = Math.max(0, Math.min(options.requestSafeWaitMs ?? defaultWaitTimeoutMs, defaultWaitTimeoutMs));
  const record = runs.get(operationId);
  if (record === undefined) {
    const persisted = await readAvailablePersistedSnapshot(operationId);
    const reconciled = persisted.status === "running"
      ? await reconcileAbandonedRun(operationId, persisted)
      : persisted;
    if (reconciled.status !== "running") {
      return reconciled;
    }
    return waitForPersistedSnapshot(operationId, reconciled, waitMs);
  }

  if (record.status !== "running") {
    return toSnapshot(record);
  }

  record.syncProgress();
  const waitForNextEvent = waitForNextBackgroundEvent(record, waitMs);
  await waitForNextEvent;
  if (record.status !== "running") {
    return toSnapshot(record);
  }

  record.syncProgress();
  return toContinue(toSnapshot(record));
}

async function waitForPersistedSnapshot(
  operationId: string,
  initial: BackgroundRunSnapshot,
  waitMs: number,
): Promise<BackgroundRunWaitResult> {
  const reconciledInitial = await reconcileAbandonedRun(operationId, initial);
  if (reconciledInitial.status !== "running") {
    return reconciledInitial;
  }

  const controller = new AbortController();
  const timeoutHandle = setTimeout(() => controller.abort(), waitMs);
  timeoutHandle.unref();
  try {
    const changes = watch(dirname(reconciledInitial.resultPath), { signal: controller.signal });
    const current = await reconcileAbandonedRun(
      operationId,
      await readAvailablePersistedSnapshot(operationId),
    );
    if (current.status !== "running") {
      return current;
    }

    const watchChanges = (async (): Promise<BackgroundRunSnapshot | undefined> => {
      for await (const change of changes) {
        if (change.filename !== null && change.filename.toString() !== "result.json") {
          continue;
        }
        const snapshot = await reconcileAbandonedRun(
          operationId,
          await readAvailablePersistedSnapshot(operationId),
        );
        if (snapshot.error?.code === "UnknownRun") {
          continue;
        }
        if (snapshot.status !== "running") {
          return snapshot;
        }
      }
      return undefined;
    })().catch(() => undefined);

    const racers: Array<Promise<BackgroundRunSnapshot | undefined>> = [watchChanges];
    if (typeof reconciledInitial.ownerPid === "number") {
      const ownerPid = reconciledInitial.ownerPid;
      const periodicLiveness = (async (): Promise<BackgroundRunSnapshot | undefined> => {
        while (!controller.signal.aborted) {
          await waitForTimeout(100, undefined, { signal: controller.signal });
          if (controller.signal.aborted) {
            return undefined;
          }
          if (!isProcessAlive(ownerPid)) {
            const snapshot = await reconcileAbandonedRun(
              operationId,
              await readAvailablePersistedSnapshot(operationId),
            );
            if (snapshot.status !== "running") {
              return snapshot;
            }
          }
        }
        return undefined;
      })().catch(() => undefined);
      racers.push(periodicLiveness);
    }

    const terminal = await Promise.race(racers);
    if (terminal !== undefined) {
      return terminal.status === "running" ? toContinue(terminal) : terminal;
    }
  } catch (error) {
    if (!(error instanceof Error) || error.name !== "AbortError") {
      throw error;
    }
  } finally {
    clearTimeout(timeoutHandle);
    controller.abort();
  }
  const latest = await reconcileAbandonedRun(
    operationId,
    await readAvailablePersistedSnapshot(operationId),
  );
  return latest.status === "running" ? toContinue(latest) : latest;
}

async function readAvailablePersistedSnapshot(operationId: string): Promise<BackgroundRunSnapshot> {
  const deadline = Date.now() + 100;
  let snapshot = await readPersistedSnapshot(operationId);
  if (snapshot.error?.code !== "UnknownRun") {
    return snapshot;
  }

  const directory = join(atriumTempPath("background-runs", operationId));
  try {
    await access(directory);
  } catch {
    return snapshot;
  }

  while (snapshot.error?.code === "UnknownRun" && Date.now() < deadline) {
    await waitForImmediate();
    snapshot = await readPersistedSnapshot(operationId);
  }
  return snapshot;
}

export function isProcessAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    if (error instanceof Error && "code" in error) {
      const code = String((error as NodeJS.ErrnoException).code);
      if (code === "EPERM") {
        return true;
      }
      if (code === "ESRCH") {
        return false;
      }
    }
    return false;
  }
}

export async function reconcileAbandonedRun(
  operationId: string,
  snapshot: BackgroundRunSnapshot,
): Promise<BackgroundRunSnapshot> {
  if (
    snapshot.status !== "running"
    || typeof snapshot.ownerPid !== "number"
    || isProcessAlive(snapshot.ownerPid)
  ) {
    return snapshot;
  }

  const refreshed = await readAvailablePersistedSnapshot(operationId);
  if (
    refreshed.status !== "running"
    || typeof refreshed.ownerPid !== "number"
    || refreshed.ownerPid !== snapshot.ownerPid
  ) {
    return refreshed;
  }

  const childPid = typeof refreshed.childPid === "number" ? refreshed.childPid : undefined;
  let childLiveness = "";
  if (childPid !== undefined) {
    childLiveness = isProcessAlive(childPid)
      ? ` Child process ${childPid} is still alive.`
      : ` Child process ${childPid} is no longer alive.`;
  }

  const failed: BackgroundRunSnapshot = {
    ok: false,
    status: "failed",
    operationId,
    resultPath: refreshed.resultPath,
    startedAt: refreshed.startedAt,
    completedAt: new Date().toISOString(),
    ownerPid: snapshot.ownerPid,
    ...(childPid !== undefined ? { childPid } : {}),
    error: {
      code: "OwnerProcessExited",
      message: `Owner process ${snapshot.ownerPid} exited before the background run completed.${childLiveness}`,
    },
  };

  try {
    await persistSnapshotAtPath(refreshed.resultPath, failed);
  } catch {
    // Best-effort reconciliation: return the terminal snapshot even if persistence fails.
  }
  return failed;
}

export function withLongRunningDefault(input: RunExecutableInput): RunExecutableInput {
  return {
    ...input,
    timeoutMs: input.timeoutMs ?? defaultLongRunningTimeoutMs,
  };
}

export function buildBackgroundRunPerfSpans(
  snapshot: BackgroundRunSnapshot | BackgroundRunWaitContinue | BackgroundRunCancelResult,
): Array<{ name: string; attributes: Record<string, unknown> }> {
  if (snapshot.status === "running" || snapshot.status === "continue") {
    return [{ name: "continue", attributes: sanitizePerfAttributes({ continue: { status: snapshot.status } }) }];
  }

  return [{ name: snapshot.status, attributes: sanitizePerfAttributes({ status: snapshot.status, ok: snapshot.ok }) }];
}

async function executeBackgroundRun(record: BackgroundRunRecord, running: RunningExecutable | RunningBackgroundTask): Promise<void> {
  try {
    const settled = await running.result;
    if (record.status === "cancelled") {
      return;
    }
    record.result = settled;
    record.status = "completed";
  } catch (error) {
    if (record.status === "cancelled") {
      return;
    }
    record.status = "failed";
    record.error = {
      code: "RunError",
      message: error instanceof Error ? error.message : String(error),
    };
  } finally {
    if (record.status !== "cancelled") {
      record.completedAt = new Date().toISOString();
      stopBackgroundRunCancelWatcher(record);
      await persistSnapshot(record);
    }
    wakeBackgroundRunWaiters(record);
  }
}

async function persistSnapshot(record: BackgroundRunRecord): Promise<void> {
  record.syncProgress();
  await persistSnapshotAtPath(record.resultPath, toSnapshot(record));
}

async function persistSnapshotAtPath(resultPath: string, snapshot: BackgroundRunSnapshot): Promise<void> {
  const temporaryPath = `${resultPath}.${randomUUID()}.tmp`;
  await writeFile(temporaryPath, `${JSON.stringify(snapshot)}\n`, "utf8");

  for (let attempt = 1; attempt <= 5; attempt += 1) {
    try {
      await rename(temporaryPath, resultPath);
      return;
    } catch (error) {
      const code = error instanceof Error && "code" in error
        ? String((error as NodeJS.ErrnoException).code)
        : "";
      const transient = code === "EPERM" || code === "EBUSY" || code === "EACCES";
      if (!transient || attempt === 5) {
        await rm(temporaryPath, { force: true });
        throw error;
      }
      await waitForTimeout(attempt * 2);
    }
  }

  await rm(temporaryPath, { force: true });
}

function toHandle(record: BackgroundRunRecord): BackgroundRunHandle {
  return {
    ok: true,
    status: "running",
    operationId: record.operationId,
    resultPath: record.resultPath,
    startedAt: record.startedAt,
    ...(record.childPid !== undefined ? { childPid: record.childPid } : {}),
    nextCheck: nextCheck(record.operationId),
    message: runningMessage(),
    stdoutBytes: record.progress.stdoutBytes,
    stderrBytes: record.progress.stderrBytes,
  };
}

function toSnapshot(record: BackgroundRunRecord): BackgroundRunSnapshot {
  const outputValue = typeof record.result === "object" && record.result !== null
    ? (record.result as { stdout?: OutputValue; stderr?: OutputValue }).stdout
    : undefined;
  const errorValue = typeof record.result === "object" && record.result !== null
    ? (record.result as { stdout?: OutputValue; stderr?: OutputValue }).stderr
    : undefined;
  const snapshot: BackgroundRunSnapshot = {
    ok: record.status === "running" || record.status === "completed",
    status: record.status,
    operationId: record.operationId,
    resultPath: record.resultPath,
    startedAt: record.startedAt,
    completedAt: record.completedAt,
    ownerPid: record.ownerPid,
    ...(record.childPid !== undefined ? { childPid: record.childPid } : {}),
    result: record.result,
    error: record.error,
  };

  if (record.status === "running") {
    return {
      ...snapshot,
      nextCheck: nextCheck(record.operationId),
      message: runningMessage(),
      stdoutBytes: record.progress.stdoutBytes,
      stderrBytes: record.progress.stderrBytes,
    };
  }

  return {
    ...snapshot,
    stdout: outputValue,
    stderr: errorValue,
  };
}

async function readPersistedSnapshot(operationId: string): Promise<BackgroundRunSnapshot> {
  const resultPath = join(atriumTempPath("background-runs", operationId), "result.json");
  try {
    return await readSnapshotPath(operationId, resultPath);
  } catch (error) {
    if (error instanceof Error && "code" in error && error.code === "ENOENT") {
      try {
        return await readSnapshotPath(operationId, `${resultPath}.previous`);
      } catch (previousError) {
        return unknownRun(operationId, resultPath, previousError instanceof Error ? previousError.message : String(previousError));
      }
    }
    return unknownRun(operationId, resultPath, error instanceof Error ? error.message : String(error));
  }
}

async function readSnapshotPath(operationId: string, path: string): Promise<BackgroundRunSnapshot> {
  const parsed = JSON.parse(await readFile(path, "utf8")) as PersistedSnapshot;
  const snapshot = normalizePersistedSnapshot(parsed);
  if (snapshot !== undefined) {
    return snapshot;
  }
  return unknownRun(operationId, path, "Persisted background run snapshot is malformed.");
}

type PersistedSnapshot = Partial<BackgroundRunSnapshot> & { runId?: string; progress?: RunningExecutableProgress };

function normalizePersistedSnapshot(value: PersistedSnapshot): BackgroundRunSnapshot | undefined {
  if (!isPersistedSnapshotLike(value)) {
    return undefined;
  }

  // Legacy snapshots persisted only runId before operationId became the single id.
  const operationId = value.operationId ?? value.runId ?? "";
  const stdoutBytes = typeof value.stdoutBytes === "number"
    ? value.stdoutBytes
    : value.progress === undefined
      ? undefined
      : Buffer.byteLength(value.progress.stdout ?? "", "utf8");
  const stderrBytes = typeof value.stderrBytes === "number"
    ? value.stderrBytes
    : value.progress === undefined
      ? undefined
      : Buffer.byteLength(value.progress.stderr ?? "", "utf8");
  const snapshot: BackgroundRunSnapshot = {
    ok: value.ok ?? (value.status === "running" || value.status === "completed"),
    status: value.status,
    operationId,
    resultPath: value.resultPath,
    startedAt: value.startedAt,
    completedAt: value.completedAt,
    ...(typeof value.ownerPid === "number" ? { ownerPid: value.ownerPid } : {}),
    ...(typeof value.childPid === "number" ? { childPid: value.childPid } : {}),
    result: value.result,
    error: value.error,
    ...(typeof stdoutBytes === "number" ? { stdoutBytes } : {}),
    ...(typeof stderrBytes === "number" ? { stderrBytes } : {}),
  };

  if (value.status === "running") {
    return {
      ...snapshot,
      nextCheck: nextCheck(operationId),
      message: runningMessage(),
    };
  }

  return snapshot;
}

function isPersistedSnapshotLike(value: PersistedSnapshot): value is PersistedSnapshot & {
  status: BackgroundRunStatus;
  resultPath: string;
  startedAt: string;
} {
  return typeof value === "object"
    && value !== null
    && (value.status === "running" || value.status === "completed" || value.status === "failed" || value.status === "cancelled")
    && (typeof value.operationId === "string" || typeof value.runId === "string")
    && typeof value.resultPath === "string"
    && typeof value.startedAt === "string";
}

function nextCheck(operationId: string): OperationNextCheck {
  return {
    tool: "atrium.operation-wait",
    arguments: {
      operationId,
    },
    callInMs: 0,
  };
}

function runningMessage(): string {
  return "Still running. Call atrium.operation-wait with this operationId. Repeat until status is completed, failed, or cancelled.";
}

function toContinue(snapshot: BackgroundRunSnapshot): BackgroundRunWaitContinue {
  return {
    ok: true,
    status: "continue",
    operationId: snapshot.operationId,
    resultPath: snapshot.resultPath,
    startedAt: snapshot.startedAt,
    ...(snapshot.childPid !== undefined ? { childPid: snapshot.childPid } : {}),
    nextWaitAfterMs: 0,
    mustReissueWait: true,
    nextCheck: nextCheck(snapshot.operationId),
    message: runningMessage(),
    stdoutBytes: snapshot.stdoutBytes ?? 0,
    stderrBytes: snapshot.stderrBytes ?? 0,
  };
}

async function waitForNextBackgroundEvent(record: BackgroundRunRecord, timeoutMs: number): Promise<void> {
  let timeoutHandle: NodeJS.Timeout | undefined;
  const deadlinePromise = new Promise<"timeout">((resolve) => {
    timeoutHandle = setTimeout(() => resolve("timeout"), timeoutMs);
    timeoutHandle.unref();
  });
  let resolveWake: ((event: "wake") => void) | undefined;
  const wakePromise = new Promise<"wake">((resolve) => {
    resolveWake = resolve;
    record.waiters.add(resolve);
  });

  try {
    const event = await Promise.race([
      record.completion.then(() => "completion" as const),
      wakePromise,
      deadlinePromise,
    ]);

    record.syncProgress();
    if (event === "completion") {
      return;
    }
  } finally {
    if (resolveWake !== undefined) {
      record.waiters.delete(resolveWake);
    }
    if (timeoutHandle !== undefined) {
      clearTimeout(timeoutHandle);
    }
  }
}

function unknownRun(operationId: string, resultPath: string, cause: string): BackgroundRunSnapshot {
  return {
    ok: false,
    status: "failed",
    operationId,
    resultPath,
    startedAt: "",
    error: {
      code: "UnknownRun",
      message: `No background run found for operationId=${operationId}: ${cause}`,
    },
  };
}

function wakeBackgroundRunWaiters(record: BackgroundRunRecord): void {
  for (const resolve of record.waiters) {
    resolve("wake");
  }
  record.waiters.clear();
}

function terminalInMemoryCancelResult(record: BackgroundRunRecord): BackgroundRunCancelResult {
  const terminalStatus: "cancelled" | "completed" | "failed" =
    record.status === "completed" || record.status === "failed" || record.status === "cancelled"
      ? record.status
      : "failed";
  const message = terminalStatus === "cancelled"
    ? "Operation already cancelled."
    : terminalStatus === "completed"
      ? "Operation already completed."
      : "Operation already failed.";
  return {
    ok: true,
    status: terminalStatus,
    cancelled: false,
    alreadyTerminal: true,
    operationId: record.operationId,
    resultPath: record.resultPath,
    startedAt: record.startedAt,
    ...(record.completedAt !== undefined ? { completedAt: record.completedAt } : {}),
    ownerPid: record.ownerPid,
    ...(record.childPid !== undefined ? { childPid: record.childPid } : {}),
    message,
    ...(record.error !== undefined ? { error: record.error } : {}),
  };
}

function terminalPersistedCancelResult(snapshot: BackgroundRunSnapshot): BackgroundRunCancelResult {
  const terminalStatus: "cancelled" | "completed" | "failed" =
    snapshot.status === "completed" || snapshot.status === "failed" || snapshot.status === "cancelled"
      ? snapshot.status
      : "failed";
  const message = terminalStatus === "cancelled"
    ? "Operation already cancelled."
    : terminalStatus === "completed"
      ? "Operation already completed."
      : "Operation already failed.";
  return {
    ok: true,
    status: terminalStatus,
    cancelled: false,
    alreadyTerminal: true,
    operationId: snapshot.operationId,
    resultPath: snapshot.resultPath,
    startedAt: snapshot.startedAt,
    ...(snapshot.completedAt !== undefined ? { completedAt: snapshot.completedAt } : {}),
    ...(typeof snapshot.ownerPid === "number" ? { ownerPid: snapshot.ownerPid } : {}),
    ...(typeof snapshot.childPid === "number" ? { childPid: snapshot.childPid } : {}),
    message,
    ...(snapshot.error !== undefined ? { error: snapshot.error } : {}),
  };
}

function stopBackgroundRunCancelWatcher(record: BackgroundRunRecord): void {
  if (record.watcherController !== undefined) {
    record.watcherController.abort();
    record.watcherController = undefined;
  }
}

function startBackgroundRunCancelWatcher(record: BackgroundRunRecord): void {
  const controller = new AbortController();
  record.watcherController = controller;
  const directory = dirname(record.resultPath);
  const cancelPath = join(directory, "cancel.json");

  void (async (): Promise<void> => {
    try {
      try {
        await access(cancelPath);
        if (record.status === "running") {
          await cancelBackgroundRun(record.operationId);
        }
      } catch (error) {
        if (!(error instanceof Error && "code" in error && error.code === "ENOENT")) {
          throw error;
        }
      }
      if (record.status !== "running") {
        stopBackgroundRunCancelWatcher(record);
        return;
      }

      // Non-persistent watch avoids pinning the event loop open when a mock
      // background task never settles, while still firing while the server or
      // child process is alive.
      const changes = watch(directory, { signal: controller.signal, persistent: false });
      for await (const change of changes) {
        if (record.status !== "running") {
          break;
        }
        const filename = change.filename === null
          ? null
          : change.filename.toString();
        if (filename !== null && filename !== "cancel.json") {
          continue;
        }
        try {
          await access(cancelPath);
        } catch (error) {
          if (error instanceof Error && "code" in error && error.code === "ENOENT") {
            continue;
          }
          throw error;
        }
        await cancelBackgroundRun(record.operationId);
      }
    } catch (error) {
      if (!(error instanceof Error) || error.name !== "AbortError") {
        // Cancellation watcher failures must not alter the running snapshot.
      }
    } finally {
      if (record.watcherController === controller) {
        record.watcherController = undefined;
      }
    }
  })();
}

async function writeCancelJson(snapshot: BackgroundRunSnapshot): Promise<void> {
  const directory = dirname(snapshot.resultPath);
  await mkdir(directory, { recursive: true });
  const cancelPath = join(directory, "cancel.json");
  const temporaryPath = `${cancelPath}.${randomUUID()}.tmp`;
  const request: Record<string, unknown> = {
    operationId: snapshot.operationId,
    ownerPid: snapshot.ownerPid,
    requestedAt: new Date().toISOString(),
    ...(snapshot.childPid !== undefined ? { childPid: snapshot.childPid } : {}),
  };
  await writeFile(temporaryPath, `${JSON.stringify(request)}\n`, "utf8");
  try {
    await rename(temporaryPath, cancelPath);
  } catch (error) {
    const code = error instanceof Error && "code" in error
      ? String((error as NodeJS.ErrnoException).code)
      : "";
    if (code === "EEXIST" || code === "EISDIR" || code === "EPERM" || code === "EBUSY") {
      await rm(cancelPath, { force: true });
      await rename(temporaryPath, cancelPath);
      return;
    }
    await rm(temporaryPath, { force: true });
    throw error;
  }
}

async function waitForPersistedCancellation(
  snapshot: BackgroundRunSnapshot,
): Promise<BackgroundRunSnapshot | undefined> {
  const controller = new AbortController();
  let timeoutHandle: NodeJS.Timeout | undefined;
  const timeoutPromise = new Promise<"timeout">((resolve) => {
    timeoutHandle = setTimeout(() => resolve("timeout"), 5000);
    timeoutHandle.unref();
  });

  try {
    const changes = watch(dirname(snapshot.resultPath), { signal: controller.signal });

    const initial = await readAvailablePersistedSnapshot(snapshot.operationId);
    if (initial.status === "cancelled" || initial.status === "completed" || initial.status === "failed") {
      clearTimeout(timeoutHandle);
      return initial;
    }

    const watchPromise = (async (): Promise<BackgroundRunSnapshot | undefined> => {
      for await (const change of changes) {
        const filename = change.filename === null
          ? null
          : change.filename.toString();
        if (filename !== null && filename !== "result.json") {
          continue;
        }
        const latest = await readAvailablePersistedSnapshot(snapshot.operationId);
        if (latest.status === "cancelled" || latest.status === "completed" || latest.status === "failed") {
          return latest;
        }
      }
      return undefined;
    })();

    const winner = await Promise.race([
      watchPromise,
      timeoutPromise,
    ]);
    if (winner === "timeout") {
      return undefined;
    }
    return winner;
  } catch (error) {
    if (error instanceof Error && error.name === "AbortError") {
      return undefined;
    }
    throw error;
  } finally {
    if (timeoutHandle !== undefined) {
      clearTimeout(timeoutHandle);
    }
    controller.abort();
  }
}

function isRunningExecutable(running: RunningExecutable | RunningBackgroundTask): running is RunningExecutable {
  return typeof running === "object"
    && running !== null
    && "progress" in running
    && running.progress !== undefined;
}

function createProgressSnapshot(): RunningExecutableProgress {
  return {
    stdout: "",
    stderr: "",
    stdoutBytes: 0,
    stderrBytes: 0,
  };
}

function copyProgressSnapshot(progress: Readonly<RunningExecutableProgress>): RunningExecutableProgress {
  return { ...progress };
}

function createOperationId(): string {
  return `atrium-${Date.now().toString(36)}-${randomUUID()}`;
}

function isSafeOperationId(operationId: string): boolean {
  return /^[A-Za-z0-9][A-Za-z0-9-]*$/u.test(operationId);
}
