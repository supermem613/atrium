use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_CONCURRENT_EXECUTIONS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ExecutionQueueMetrics {
  pub queue_limit: usize,
  pub queue_wait_ms: u64,
  pub queue_depth_at_enqueue: usize,
  pub queue_active_at_enqueue: usize,
  pub queue_active_at_start: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecutionQueueSnapshot {
  pub active: usize,
  pub pending: usize,
  pub limit: usize,
}

struct QueueState {
  active: usize,
  next_ticket: u64,
  pending: VecDeque<u64>,
}

pub struct ExecutionQueue {
  limit: usize,
  state: Mutex<QueueState>,
  condvar: Condvar,
}

pub struct ExecutionQueuePermit {
  queue: Arc<ExecutionQueue>,
  metrics: ExecutionQueueMetrics,
  released: AtomicBool,
}

impl ExecutionQueuePermit {
  pub fn metrics(&self) -> &ExecutionQueueMetrics {
    &self.metrics
  }

  pub fn release(&self) {
    if !self.released.swap(true, Ordering::AcqRel) {
      self.queue.release_one();
    }
  }
}

impl Drop for ExecutionQueuePermit {
  fn drop(&mut self) {
    self.release();
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueCancelled;

impl ExecutionQueue {
  pub fn new(limit: usize) -> Arc<Self> {
    assert!(limit >= 1, "Execution queue limit must be at least 1.");
    Arc::new(Self {
      limit,
      state: Mutex::new(QueueState {
        active: 0,
        next_ticket: 0,
        pending: VecDeque::new(),
      }),
      condvar: Condvar::new(),
    })
  }

  pub fn acquire(
    self: &Arc<Self>,
    cancel_flag: Option<&Arc<AtomicBool>>,
  ) -> Result<ExecutionQueuePermit, QueueCancelled> {
    let requested_at = Instant::now();
    if cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
      return Err(QueueCancelled);
    }

    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
    let active_at_enqueue = guard.active;

    if guard.active < self.limit && guard.pending.is_empty() {
      guard.active += 1;
      let metrics = ExecutionQueueMetrics {
        queue_limit: self.limit,
        queue_wait_ms: 0,
        queue_depth_at_enqueue: 0,
        queue_active_at_enqueue: active_at_enqueue,
        queue_active_at_start: guard.active,
      };
      return Ok(ExecutionQueuePermit {
        queue: Arc::clone(self),
        metrics,
        released: AtomicBool::new(false),
      });
    }

    let ticket = guard.next_ticket;
    guard.next_ticket = guard.next_ticket.wrapping_add(1);
    let depth_at_enqueue = guard.pending.len() + 1;
    guard.pending.push_back(ticket);

    loop {
      if cancel_flag.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        guard.pending.retain(|&t| t != ticket);
        self.condvar.notify_all();
        return Err(QueueCancelled);
      }

      if guard.active < self.limit && guard.pending.front().copied() == Some(ticket) {
        guard.pending.pop_front();
        guard.active += 1;
        let metrics = ExecutionQueueMetrics {
          queue_limit: self.limit,
          queue_wait_ms: requested_at.elapsed().as_millis() as u64,
          queue_depth_at_enqueue: depth_at_enqueue,
          queue_active_at_enqueue: active_at_enqueue,
          queue_active_at_start: guard.active,
        };
        return Ok(ExecutionQueuePermit {
          queue: Arc::clone(self),
          metrics,
          released: AtomicBool::new(false),
        });
      }

      // Bounded poll interval when cancellable so cancellation wakes promptly without holding locks.
      if cancel_flag.is_some() {
        let (next_guard, _) = self
          .condvar
          .wait_timeout(guard, Duration::from_millis(15))
          .unwrap_or_else(|e| e.into_inner());
        guard = next_guard;
      } else {
        guard = self
          .condvar
          .wait(guard)
          .unwrap_or_else(|e| e.into_inner());
      }
    }
  }

  pub fn notify_cancel(&self) {
    self.condvar.notify_all();
  }

  pub fn snapshot(&self) -> ExecutionQueueSnapshot {
    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
    ExecutionQueueSnapshot {
      active: guard.active,
      pending: guard.pending.len(),
      limit: self.limit,
    }
  }

  fn release_one(&self) {
    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
    guard.active = guard.active.saturating_sub(1);
    self.condvar.notify_all();
  }
}

pub fn default_execution_queue() -> &'static Arc<ExecutionQueue> {
  static DEFAULT_QUEUE: OnceLock<Arc<ExecutionQueue>> = OnceLock::new();
  DEFAULT_QUEUE.get_or_init(|| ExecutionQueue::new(DEFAULT_MAX_CONCURRENT_EXECUTIONS))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::thread;

  #[test]
  fn enforces_concurrency_limit_and_fifo_order() {
    let queue = ExecutionQueue::new(1);
    let p1 = queue.acquire(None).expect("first permit");
    assert_eq!(queue.snapshot().active, 1);

    let q2 = Arc::clone(&queue);
    let handle = thread::spawn(move || {
      let p2 = q2.acquire(None).expect("second permit");
      assert_eq!(p2.metrics().queue_depth_at_enqueue, 1);
      assert_eq!(p2.metrics().queue_active_at_enqueue, 1);
      assert_eq!(p2.metrics().queue_active_at_start, 1);
      p2.release();
    });

    thread::sleep(Duration::from_millis(20));
    assert_eq!(queue.snapshot().pending, 1);
    p1.release();
    handle.join().expect("join");
    assert_eq!(queue.snapshot().active, 0);
    assert_eq!(queue.snapshot().pending, 0);
  }

  #[test]
  fn cancels_waiting_acquire() {
    let queue = ExecutionQueue::new(1);
    let _p1 = queue.acquire(None).expect("first permit");
    let flag = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&flag);
    let q_clone = Arc::clone(&queue);

    let handle = thread::spawn(move || q_clone.acquire(Some(&flag_clone)));
    thread::sleep(Duration::from_millis(20));
    flag.store(true, Ordering::Release);
    queue.notify_cancel();

    let res = handle.join().expect("join");
    assert!(matches!(res, Err(QueueCancelled)));
    assert_eq!(queue.snapshot().pending, 0);
  }
}
