export const defaultMaxConcurrentExecutions = 4;

export interface ExecutionQueueMetrics {
  queueLimit: number;
  queueWaitMs: number;
  queueDepthAtEnqueue: number;
  queueActiveAtEnqueue: number;
  queueActiveAtStart: number;
}

export interface ExecutionQueuePermit {
  metrics: ExecutionQueueMetrics;
  release(): void;
}

interface PendingAcquire {
  requestedAt: number;
  activeAtEnqueue: number;
  depthAtEnqueue: number;
  resolve: (permit: ExecutionQueuePermit) => void;
  reject: (error: Error) => void;
  signal?: AbortSignal;
  abortListener?: () => void;
}

export class ExecutionQueue {
  private active = 0;
  private readonly pending: PendingAcquire[] = [];

  public constructor(private readonly limit = defaultMaxConcurrentExecutions) {
    if (!Number.isInteger(limit) || limit < 1) {
      throw new Error("Execution queue limit must be a positive integer.");
    }
  }

  public acquire(signal?: AbortSignal): Promise<ExecutionQueuePermit> {
    const requestedAt = Date.now();
    const activeAtEnqueue = this.active;
    if (signal?.aborted === true) {
      return Promise.reject(createAbortError());
    }
    if (this.active < this.limit) {
      this.active += 1;
      return Promise.resolve(this.createPermit({
        requestedAt,
        activeAtEnqueue,
        depthAtEnqueue: 0,
      }));
    }

    return new Promise((resolve, reject) => {
      const pending: PendingAcquire = {
        requestedAt,
        activeAtEnqueue,
        depthAtEnqueue: this.pending.length + 1,
        resolve,
        reject,
        signal,
        abortListener: undefined,
      };
      if (signal !== undefined) {
        pending.abortListener = () => {
          const index = this.pending.indexOf(pending);
          if (index >= 0) {
            this.pending.splice(index, 1);
          }
          signal.removeEventListener("abort", pending.abortListener as () => void);
          pending.reject(createAbortError());
        };
        signal.addEventListener("abort", pending.abortListener, { once: true });
      }
      this.pending.push(pending);
    });
  }

  public snapshot(): { active: number; pending: number; limit: number } {
    return {
      active: this.active,
      pending: this.pending.length,
      limit: this.limit,
    };
  }

  private createPermit(input: Omit<PendingAcquire, "resolve" | "reject" | "abortListener">): ExecutionQueuePermit {
    let released = false;
    const metrics = {
      queueLimit: this.limit,
      queueWaitMs: Date.now() - input.requestedAt,
      queueDepthAtEnqueue: input.depthAtEnqueue,
      queueActiveAtEnqueue: input.activeAtEnqueue,
      queueActiveAtStart: this.active,
    } satisfies ExecutionQueueMetrics;

    return {
      metrics,
      release: () => {
        if (released) {
          return;
        }
        released = true;
        this.release();
      },
    };
  }

  private release(): void {
    this.active = Math.max(0, this.active - 1);
    this.drain();
  }

  private drain(): void {
    while (this.active < this.limit && this.pending.length > 0) {
      const next = this.pending.shift();
      if (next === undefined) {
        return;
      }
      if (next.abortListener !== undefined) {
        next.signal?.removeEventListener("abort", next.abortListener);
        next.abortListener = undefined;
      }
      this.active += 1;
      next.resolve(this.createPermit(next));
    }
  }
}

export const defaultExecutionQueue = new ExecutionQueue();

function createAbortError(): Error {
  const error = new Error("Operation was cancelled.");
  error.name = "AbortError";
  return error;
}
