use super::calls::PreparedCall;
use crate::host_dispatch::Queued;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;
use visiontest::trace::Session;

pub(super) const MAX_QUEUED_CALLS: usize = 8;

#[derive(Default)]
struct QueueState {
    jobs: VecDeque<Queued<Job>>,
    pending: HashMap<String, Arc<AtomicBool>>,
    closed: bool,
}

#[derive(Default)]
pub(super) struct CallQueue {
    pub(super) trace: Option<Arc<Session>>,
    state: Mutex<QueueState>,
    changed: Condvar,
}

impl CallQueue {
    pub(super) fn new(trace: Option<Arc<Session>>) -> Self {
        Self {
            trace,
            ..Self::default()
        }
    }

    // A batching hint only. Admission rechecks capacity under the queue lock.
    pub(super) fn is_full(&self) -> bool {
        self.state.lock().unwrap().jobs.len() >= MAX_QUEUED_CALLS
    }

    pub(super) fn enqueue(&self, id: Value, call: PreparedCall) -> Result<(), &'static str> {
        let key = id.to_string();
        let mut state = self.state.lock().unwrap();
        let rejection = if state.closed {
            Some("MCP tool worker stopped")
        } else if state.pending.contains_key(&key) {
            Some("An MCP request with this id is already pending")
        } else if state.jobs.len() >= MAX_QUEUED_CALLS {
            Some("MCP tool queue is full")
        } else {
            None
        };
        if let Some(message) = rejection {
            drop(state);
            if let Some(span) = call.trace {
                span.finish(1);
            }
            return Err(message);
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        state.pending.insert(key, Arc::clone(&cancelled));
        let job = Job {
            id,
            call,
            cancelled,
        };
        let trace = job.call.trace.clone();
        state.jobs.push_back(Queued::new(job, trace));
        self.changed.notify_all();
        Ok(())
    }

    pub(super) fn cancel(&self, id: &Value) {
        let mut state = self.state.lock().unwrap();
        let key = id.to_string();
        if let Some(flag) = state.pending.get(&key) {
            flag.store(true, Ordering::Release);
            if let Some(index) = state.jobs.iter().position(|job| job.item.id == *id) {
                state.jobs.remove(index);
                state.pending.remove(&key);
                self.changed.notify_all();
            }
        }
    }

    pub(super) fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.changed.notify_all();
    }

    pub(super) fn abort(&self, interrupted: &AtomicBool) {
        let mut state = self.state.lock().unwrap();
        interrupted.store(true, Ordering::Release);
        state.closed = true;
        for flag in state.pending.values() {
            flag.store(true, Ordering::Release);
        }
        state.jobs.clear();
        self.changed.notify_all();
    }

    pub(super) fn next(&self) -> Option<Job> {
        let state = self.state.lock().unwrap();
        let mut state = self
            .changed
            .wait_while(state, |s| s.jobs.is_empty() && !s.closed)
            .unwrap();
        let job = state.jobs.pop_front();
        self.changed.notify_all();
        job.map(Queued::dequeue)
    }

    // Only one of the worker and the expiry thread can claim a queued call.
    // A short action deadline can precede an earlier read's deadline.
    pub(super) fn next_expired(&self, interrupted: &AtomicBool) -> Option<Job> {
        let mut state = self.state.lock().unwrap();
        while !interrupted.load(Ordering::Acquire) {
            if let Some((index, job)) = state
                .jobs
                .iter()
                .enumerate()
                .min_by_key(|(_, job)| job.item.call.queue_deadline)
            {
                let left = job
                    .item
                    .call
                    .queue_deadline
                    .saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return state.jobs.remove(index).map(Queued::dequeue);
                }
                state = self.changed.wait_timeout(state, left).unwrap().0;
            } else if state.closed {
                break;
            } else {
                state = self.changed.wait(state).unwrap();
            }
        }
        None
    }

    pub(super) fn finish(&self, id: &Value) -> bool {
        self.state
            .lock()
            .unwrap()
            .pending
            .remove(&id.to_string())
            .is_some_and(|flag| !flag.load(Ordering::Acquire))
    }
}

pub(super) struct Job {
    pub(super) id: Value,
    pub(super) call: PreparedCall,
    pub(super) cancelled: Arc<AtomicBool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_mcp::{Dispatch, calls::prepare_call};
    use serde_json::json;

    #[test]
    fn queue_reclaims_expired_and_cancelled_slots_without_disturbing_earlier_reads() {
        let queue = CallQueue::default();
        for index in 0..MAX_QUEUED_CALLS {
            let Dispatch::ToolCall(id, mut call) =
                prepare_call(json!(index), &json!({"name":"ios_get_ui_hierarchy"}))
            else {
                unreachable!()
            };
            if index == 1 {
                call.queue_deadline = Instant::now();
            }
            queue.enqueue(id, call).unwrap();
        }
        let interrupted = AtomicBool::new(false);
        let expired = queue.next_expired(&interrupted).unwrap();
        assert_eq!(expired.id, 1);
        assert!(queue.finish(&expired.id));
        queue.cancel(&json!(2));
        for id in [1, 2] {
            let Dispatch::ToolCall(id, call) =
                prepare_call(json!(id), &json!({"name":"ios_press_home"}))
            else {
                unreachable!()
            };
            queue.enqueue(id, call).unwrap();
        }
        let active = queue.next().unwrap();
        assert_eq!(active.id, 0);
        queue.abort(&interrupted);
        assert!(active.cancelled.load(Ordering::Acquire));
        assert!(queue.next().is_none());
        assert!(queue.next_expired(&interrupted).is_none());
    }
}
