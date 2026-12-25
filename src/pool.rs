//! Bounded named worker pool with idle parking and keyed task coalescing.

use std::collections::{HashSet, VecDeque};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

/// Configuration for [`WorkerPool`].
#[derive(Clone, Debug)]
pub struct WorkerPoolConfig {
    /// Prefix used for OS thread names (shown in `ps` / `perf`).
    pub name: String,
    /// Number of worker threads.
    pub threads: usize,
    /// Soft queue capacity before coalesced submissions are prioritized.
    pub max_queue: usize,
}

impl Default for WorkerPoolConfig {
    fn default() -> Self {
        Self {
            name: "atomical".to_owned(),
            threads: 4,
            max_queue: 256,
        }
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

struct PoolInner {
    state: Mutex<QueueState>,
    cv: Condvar,
    shutdown: AtomicBool,
    in_flight: AtomicUsize,
}

#[derive(Default)]
struct QueueState {
    urgent: VecDeque<Job>,
    normal: VecDeque<Job>,
    active_keys: HashSet<String>,
}

/// Bounded thread pool that parks cleanly when idle (0% CPU) and joins on drop.
pub struct WorkerPool {
    inner: Arc<PoolInner>,
    workers: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    /// Spawns a pool using `config`.
    pub fn new(config: WorkerPoolConfig) -> Self {
        let count = config.threads.max(1);
        let inner = Arc::new(PoolInner {
            state: Mutex::new(QueueState::default()),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            in_flight: AtomicUsize::new(0),
        });
        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let shared = Arc::clone(&inner);
            let name = format!("{}-{idx}", config.name);
            let handle = thread::Builder::new()
                .name(name)
                .spawn(move || worker_loop(shared))
                .expect("spawn atomical worker thread");
            workers.push(handle);
        }
        Self { inner, workers }
    }

    /// Submits a normal-priority job.
    pub fn submit<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        if self.inner.shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.normal.push_back(Box::new(f));
        self.inner.cv.notify_one();
    }

    /// Submits an urgent-priority job (popped before queued normal work).
    pub fn submit_urgent<F>(&self, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        if self.inner.shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.urgent.push_back(Box::new(f));
        self.inner.cv.notify_one();
    }

    /// Submits a job keyed by `key`, dropping duplicate submissions while an
    /// earlier job with the same key is still queued or running.
    ///
    /// Returns `true` when the job was accepted.
    pub fn submit_coalesced<F>(&self, key: impl Into<String>, urgent: bool, f: F) -> bool
    where
        F: FnOnce() + Send + 'static,
    {
        if self.inner.shutdown.load(Ordering::Acquire) {
            return false;
        }
        let key = key.into();
        let mut guard = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.active_keys.insert(key.clone()) {
            return false;
        }
        let inner = Arc::clone(&self.inner);
        let wrapped: Job = Box::new(move || {
            f();
            let mut g = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            g.active_keys.remove(&key);
        });
        if urgent {
            guard.urgent.push_back(wrapped);
        } else {
            guard.normal.push_back(wrapped);
        }
        self.inner.cv.notify_one();
        true
    }

    /// Number of currently executing jobs.
    pub fn in_flight(&self) -> usize {
        self.inner.in_flight.load(Ordering::Acquire)
    }

    /// Number of queued jobs awaiting a worker.
    pub fn queued(&self) -> usize {
        let g = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        g.urgent.len() + g.normal.len()
    }

    /// Number of live worker threads.
    pub fn thread_count(&self) -> usize {
        self.workers.len()
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.inner.shutdown.store(true, Ordering::Release);
        self.inner.cv.notify_all();
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn worker_loop(inner: Arc<PoolInner>) {
    loop {
        let job = {
            let mut guard = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = guard.urgent.pop_front().or_else(|| guard.normal.pop_front()) {
                    break Some(job);
                }
                if inner.shutdown.load(Ordering::Acquire) {
                    break None;
                }
                guard = inner.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(job) = job else {
            return;
        };
        inner.in_flight.fetch_add(1, Ordering::AcqRel);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        inner.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Deduplicates bursty keyed work (e.g. brightness writes, layout probes) so
/// only the latest value per key runs on a shared [`WorkerPool`].
pub struct KeyedCoalescer<K: Eq + Hash + Clone + Send + 'static, V: Send + 'static> {
    pending: Arc<Mutex<std::collections::HashMap<K, Option<V>>>>,
}

impl<K: Eq + Hash + Clone + Send + 'static, V: Send + 'static> Default for KeyedCoalescer<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: Eq + Hash + Clone + Send + 'static, V: Send + 'static> KeyedCoalescer<K, V> {
    /// Creates an empty coalescer.
    pub fn new() -> Self {
        Self {
            pending: Arc::new(Mutex::new(std::collections::HashMap::new())),
        }
    }

    /// Stores `value` for `key` and schedules `run(key, value)` on `pool`.
    /// If a runner is already active for `key`, it drains the newest value
    /// before exiting rather than spawning a second task.
    pub fn push<F>(&self, pool: &WorkerPool, key: K, value: V, run: F)
    where
        F: Fn(K, V) + Send + Sync + 'static,
    {
        {
            let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = map.get_mut(&key) {
                *slot = Some(value);
                return;
            }
            // Present with `None` means a worker owns the active run for this key.
            map.insert(key.clone(), None);
        }
        let pending = Arc::clone(&self.pending);
        let runner = Arc::new(run);
        let mut current = Some(value);
        pool.submit_urgent(move || {
            while let Some(val) = current.take() {
                runner(key.clone(), val);
                let mut map = pending.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(next) = map.get_mut(&key).and_then(Option::take) {
                    current = Some(next);
                } else {
                    map.remove(&key);
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    #[test]
    fn worker_pool_executes_urgent_and_coalesces_duplicates() {
        let pool = WorkerPool::new(WorkerPoolConfig {
            name: "test-pool".to_owned(),
            threads: 2,
            max_queue: 32,
        });
        let hits = Arc::new(AtomicU32::new(0));
        let mut accepted = 0u32;
        for _ in 0..20 {
            let h = Arc::clone(&hits);
            if pool.submit_coalesced("kb", false, move || {
                thread::sleep(Duration::from_millis(15));
                h.fetch_add(1, Ordering::Relaxed);
            }) {
                accepted += 1;
            }
        }
        assert_eq!(accepted, 1);
        drop(pool);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn keyed_coalescer_drains_latest_value() {
        let pool = WorkerPool::new(WorkerPoolConfig {
            name: "coal".to_owned(),
            threads: 2,
            max_queue: 16,
        });
        let coalescer = KeyedCoalescer::new();
        let last = Arc::new(AtomicU32::new(0));
        for v in 1..=50u32 {
            let l = Arc::clone(&last);
            coalescer.push(&pool, "brightness", v, move |_, val| {
                l.store(val, Ordering::Release);
            });
        }
        drop(pool);
        assert_eq!(last.load(Ordering::Acquire), 50);
    }
}
