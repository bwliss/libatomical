//! Monotonic timer wheel, deadlines, periodic polls, and frame pacing.
//!
//! All timing is driven by `CLOCK_MONOTONIC` via [`crate::idle::monotonic_now_ns`]
//! so timers never jump backwards or stall across wall-clock adjustments.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::idle::monotonic_now_ns;
use crate::pool::{global_pool, WorkerPool};

/// Monotonic timestamp in nanoseconds (`CLOCK_MONOTONIC`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonotonicInstant(u64);

impl MonotonicInstant {
    /// Samples `CLOCK_MONOTONIC`.
    #[inline]
    #[must_use]
    pub fn now() -> Self {
        Self(monotonic_now_ns())
    }

    /// Wraps a raw nanosecond timestamp.
    #[inline]
    #[must_use]
    pub const fn from_ns(ns: u64) -> Self {
        Self(ns)
    }

    /// Raw nanosecond timestamp.
    #[inline]
    #[must_use]
    pub const fn as_ns(self) -> u64 {
        self.0
    }

    /// Duration elapsed since `earlier`, saturating at zero.
    #[inline]
    #[must_use]
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration::from_nanos(self.0.saturating_sub(earlier.0))
    }

    /// Elapsed time since `self` relative to `CLOCK_MONOTONIC` now.
    #[inline]
    #[must_use]
    pub fn elapsed(self) -> Duration {
        Self::now().saturating_duration_since(self)
    }

    /// Advances `self` by `duration`, saturating at `u64::MAX`.
    #[inline]
    #[must_use]
    pub fn add_duration(self, duration: Duration) -> Self {
        let delta = u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(delta))
    }
}

/// Lightweight monotonic deadline for timeouts, arming windows, and delays.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deadline {
    expires_at: MonotonicInstant,
}

impl Deadline {
    /// Creates a deadline expiring `duration` from now.
    #[inline]
    #[must_use]
    pub fn after(duration: Duration) -> Self {
        Self::after_from(MonotonicInstant::now(), duration)
    }

    /// Creates a deadline expiring `duration` after `origin`.
    #[inline]
    #[must_use]
    pub fn after_from(origin: MonotonicInstant, duration: Duration) -> Self {
        Self {
            expires_at: origin.add_duration(duration),
        }
    }

    /// Creates a deadline expiring at `instant`.
    #[inline]
    #[must_use]
    pub const fn at(instant: MonotonicInstant) -> Self {
        Self {
            expires_at: instant,
        }
    }

    /// Returns the monotonic expiration instant.
    #[inline]
    #[must_use]
    pub const fn expires_at(self) -> MonotonicInstant {
        self.expires_at
    }

    /// Whether the deadline has expired at `now`.
    #[inline]
    #[must_use]
    pub const fn expired_at(self, now: MonotonicInstant) -> bool {
        now.0 >= self.expires_at.0
    }

    /// Whether the deadline has expired now.
    #[inline]
    #[must_use]
    pub fn expired(self) -> bool {
        self.expired_at(MonotonicInstant::now())
    }

    /// Remaining time until expiry at `now` (`Duration::ZERO` if expired).
    #[inline]
    #[must_use]
    pub const fn remaining_at(self, now: MonotonicInstant) -> Duration {
        self.expires_at.saturating_duration_since(now)
    }

    /// Remaining time until expiry now.
    #[inline]
    #[must_use]
    pub fn remaining(self) -> Duration {
        self.remaining_at(MonotonicInstant::now())
    }

    /// Resets the deadline to expire `duration` from now.
    #[inline]
    pub fn reset(&mut self, duration: Duration) {
        self.expires_at = MonotonicInstant::now().add_duration(duration);
    }
}

/// Monotonic periodic poll timer (replaces ad-hoc `last_at.elapsed() >= interval`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeriodicTimer {
    interval: Duration,
    next_at: MonotonicInstant,
}

impl PeriodicTimer {
    /// Creates a timer that first fires after `interval`.
    #[inline]
    #[must_use]
    pub fn every(interval: Duration) -> Self {
        let now = MonotonicInstant::now();
        Self {
            interval,
            next_at: now.add_duration(interval),
        }
    }

    /// Creates a timer that is immediately ready on the first [`poll`](Self::poll).
    #[inline]
    #[must_use]
    pub fn every_ready(interval: Duration) -> Self {
        Self {
            interval,
            next_at: MonotonicInstant::now(),
        }
    }

    /// Returns `true` if due at `now`, advancing the next fire instant.
    #[inline]
    pub fn poll_at(&mut self, now: MonotonicInstant) -> bool {
        if now.0 < self.next_at.0 {
            return false;
        }
        self.next_at = now.add_duration(self.interval);
        true
    }

    /// Returns `true` if due right now, advancing the next fire instant.
    #[inline]
    pub fn poll(&mut self) -> bool {
        self.poll_at(MonotonicInstant::now())
    }

    /// Time remaining until the next fire at `now`.
    #[inline]
    #[must_use]
    pub const fn remaining_at(&self, now: MonotonicInstant) -> Duration {
        self.next_at.saturating_duration_since(now)
    }

    /// Time remaining until the next fire right now.
    #[inline]
    #[must_use]
    pub fn remaining(&self) -> Duration {
        self.remaining_at(MonotonicInstant::now())
    }

    /// Resets the next fire to `interval` from now.
    #[inline]
    pub fn reset(&mut self) {
        self.next_at = MonotonicInstant::now().add_duration(self.interval);
    }

    /// Forces the timer to fire on the very next poll.
    #[inline]
    pub fn fire_now(&mut self) {
        self.next_at = MonotonicInstant::from_ns(0);
    }

    /// Updates the cadence and reschedules from now.
    #[inline]
    pub fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
        self.reset();
    }

    /// Configured cadence.
    #[inline]
    #[must_use]
    pub const fn interval(&self) -> Duration {
        self.interval
    }
}

/// Monotonic frame pacer for smooth render/animation loops.
#[derive(Clone, Copy, Debug)]
pub struct FramePacer {
    interval: Duration,
    last_tick: MonotonicInstant,
    next_frame: MonotonicInstant,
}

impl FramePacer {
    /// Creates a pacer targeting `interval` between frames.
    #[must_use]
    pub fn new(interval: Duration) -> Self {
        let now = MonotonicInstant::now();
        Self {
            interval,
            last_tick: now,
            next_frame: now,
        }
    }

    /// Creates a pacer targeting `fps` frames per second.
    #[must_use]
    pub fn fps(fps: u32) -> Self {
        let hz = u64::from(fps.max(1));
        Self::new(Duration::from_nanos(1_000_000_000 / hz))
    }

    /// Recommended wait duration for an event loop before the next tick.
    #[must_use]
    pub fn next_wait(&self, active: bool, idle_wait: Duration) -> Duration {
        if !active {
            return idle_wait;
        }
        let now = MonotonicInstant::now();
        self.next_frame
            .saturating_duration_since(now)
            .max(Duration::from_millis(1))
    }

    /// If a frame is due, advances `last_tick` and `next_frame` and returns
    /// clamped delta seconds (`0.0001..=max_dt`).
    pub fn step_dt(&mut self, max_dt: f32) -> Option<f32> {
        let now = MonotonicInstant::now();
        if now.0 < self.next_frame.0 {
            return None;
        }
        let dt = now
            .saturating_duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.0001, max_dt.max(0.001));
        self.last_tick = now;
        self.next_frame = now.add_duration(self.interval);
        Some(dt)
    }

    /// Marks the next frame immediately due.
    pub fn force_ready(&mut self) {
        self.next_frame = MonotonicInstant::now();
    }

    /// Target frame interval.
    #[must_use]
    pub const fn interval(&self) -> Duration {
        self.interval
    }
}

/// Opaque handle returned when scheduling a timer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TimerId(u64);

impl TimerId {
    /// Raw numeric identifier.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

static NEXT_TIMER_ID: AtomicU64 = AtomicU64::new(1);

fn alloc_timer_id() -> TimerId {
    TimerId(NEXT_TIMER_ID.fetch_add(1, AtomicOrdering::Relaxed))
}

/// Non-blocking monotonic timer queue polled from a single-threaded event loop
/// (e.g. Wayland/calloop main loop) without spawning extra threads.
pub struct EventTimerQueue<T> {
    heap: BinaryHeap<Reverse<QueueEntry>>,
    entries: HashMap<TimerId, QueuePayload<T>>,
    keyed: HashMap<String, TimerId>,
}

struct QueueEntry {
    due_ns: u64,
    id: TimerId,
}

impl PartialEq for QueueEntry {
    fn eq(&self, other: &Self) -> bool {
        self.due_ns == other.due_ns && self.id == other.id
    }
}

impl Eq for QueueEntry {}

impl PartialOrd for QueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.due_ns
            .cmp(&other.due_ns)
            .then_with(|| self.id.0.cmp(&other.id.0))
    }
}

struct QueuePayload<T> {
    payload: T,
    repeat: Option<Duration>,
    key: Option<String>,
}

impl<T> Default for EventTimerQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> EventTimerQueue<T> {
    /// Creates an empty timer queue.
    #[must_use]
    pub fn new() -> Self {
        Self {
            heap: BinaryHeap::new(),
            entries: HashMap::new(),
            keyed: HashMap::new(),
        }
    }

    /// Schedules a one-shot timer firing `delay` from now.
    pub fn schedule_after(&mut self, delay: Duration, payload: T) -> TimerId {
        self.schedule_inner(MonotonicInstant::now().add_duration(delay), None, None, payload)
    }

    /// Schedules a keyed one-shot timer, replacing any earlier pending timer
    /// with the same `key` (debounce semantics).
    pub fn schedule_keyed(
        &mut self,
        key: impl Into<String>,
        delay: Duration,
        payload: T,
    ) -> TimerId {
        let key = key.into();
        if let Some(prev) = self.keyed.remove(&key) {
            self.entries.remove(&prev);
        }
        let id = self.schedule_inner(
            MonotonicInstant::now().add_duration(delay),
            None,
            Some(key.clone()),
            payload,
        );
        self.keyed.insert(key, id);
        id
    }

    /// Schedules a repeating timer every `interval`.
    pub fn schedule_every(&mut self, interval: Duration, payload: T) -> TimerId
    where
        T: Clone,
    {
        let interval = interval.max(Duration::from_millis(1));
        self.schedule_inner(
            MonotonicInstant::now().add_duration(interval),
            Some(interval),
            None,
            payload,
        )
    }

    fn schedule_inner(
        &mut self,
        due: MonotonicInstant,
        repeat: Option<Duration>,
        key: Option<String>,
        payload: T,
    ) -> TimerId {
        let id = alloc_timer_id();
        self.entries.insert(
            id,
            QueuePayload {
                payload,
                repeat,
                key,
            },
        );
        self.heap.push(Reverse(QueueEntry {
            due_ns: due.as_ns(),
            id,
        }));
        id
    }

    /// Cancels a scheduled timer by handle.
    pub fn cancel(&mut self, id: TimerId) -> bool {
        if let Some(entry) = self.entries.remove(&id) {
            if let Some(key) = entry.key {
                if self.keyed.get(&key) == Some(&id) {
                    self.keyed.remove(&key);
                }
            }
            true
        } else {
            false
        }
    }

    /// Cancels a scheduled timer by key.
    pub fn cancel_key(&mut self, key: &str) -> bool {
        if let Some(id) = self.keyed.remove(key) {
            self.entries.remove(&id).is_some()
        } else {
            false
        }
    }

    /// Number of active pending timers.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no timers are pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Duration until the earliest pending timer fires (`None` if empty).
    #[must_use]
    pub fn next_wait(&mut self) -> Option<Duration> {
        let now = MonotonicInstant::now();
        while let Some(Reverse(top)) = self.heap.peek() {
            if !self.entries.contains_key(&top.id) {
                self.heap.pop();
                continue;
            }
            return Some(MonotonicInstant::from_ns(top.due_ns).saturating_duration_since(now));
        }
        None
    }

    /// Drains all due timers in firing order. Repeating timers are re-armed.
    pub fn drain_ready(&mut self) -> Vec<T>
    where
        T: Clone,
    {
        let now = MonotonicInstant::now();
        let mut fired = Vec::new();
        while let Some(Reverse(top)) = self.heap.peek() {
            if !self.entries.contains_key(&top.id) {
                self.heap.pop();
                continue;
            }
            if top.due_ns > now.as_ns() {
                break;
            }
            let Reverse(top) = self.heap.pop().expect("peeked entry");
            if let Some(entry) = self.entries.remove(&top.id) {
                if let Some(interval) = entry.repeat {
                    let next_due = now.add_duration(interval);
                    fired.push(entry.payload.clone());
                    self.entries.insert(top.id, entry);
                    self.heap.push(Reverse(QueueEntry {
                        due_ns: next_due.as_ns(),
                        id: top.id,
                    }));
                } else {
                    if let Some(key) = &entry.key {
                        if self.keyed.get(key) == Some(&top.id) {
                            self.keyed.remove(key);
                        }
                    }
                    fired.push(entry.payload);
                }
            }
        }
        fired
    }
}

enum Callback {
    Once(Box<dyn FnOnce() + Send + 'static>),
    Repeat {
        interval: Duration,
        func: Arc<dyn Fn() + Send + Sync + 'static>,
    },
}

struct ScheduledTask {
    due_ns: u64,
    id: TimerId,
    key: Option<String>,
    callback: Callback,
}

impl PartialEq for ScheduledTask {
    fn eq(&self, other: &Self) -> bool {
        self.due_ns == other.due_ns && self.id == other.id
    }
}

impl Eq for ScheduledTask {}

impl PartialOrd for ScheduledTask {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScheduledTask {
    fn cmp(&self, other: &Self) -> Ordering {
        self.due_ns
            .cmp(&other.due_ns)
            .then_with(|| self.id.0.cmp(&other.id.0))
    }
}

#[derive(Default)]
struct SchedulerState {
    heap: BinaryHeap<Reverse<ScheduledTask>>,
    cancelled: HashSet<TimerId>,
    keyed: HashMap<String, TimerId>,
}

struct SchedulerInner {
    state: Mutex<SchedulerState>,
    cv: Condvar,
    shutdown: AtomicBool,
    pool: Option<&'static WorkerPool>,
}

/// Single-thread monotonic timer wheel that sleeps with 0% CPU until the
/// earliest deadline and dispatches callbacks onto a [`WorkerPool`].
pub struct TimerScheduler {
    inner: Arc<SchedulerInner>,
    thread: Option<JoinHandle<()>>,
}

impl TimerScheduler {
    /// Creates a timer scheduler backed by the process-wide [`global_pool`].
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self::create(name.into(), Some(global_pool()))
    }

    /// Creates a timer scheduler executing callbacks inline on the timer thread.
    #[must_use]
    pub fn inline(name: impl Into<String>) -> Self {
        Self::create(name.into(), None)
    }

    fn create(name: String, pool: Option<&'static WorkerPool>) -> Self {
        let inner = Arc::new(SchedulerInner {
            state: Mutex::new(SchedulerState::default()),
            cv: Condvar::new(),
            shutdown: AtomicBool::new(false),
            pool,
        });
        let shared = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || scheduler_loop(shared))
            .expect("spawn atomical timer thread");
        Self {
            inner,
            thread: Some(handle),
        }
    }

    /// Schedules a one-shot callback `delay` from now.
    pub fn schedule_after<F>(&self, delay: Duration, f: F) -> TimerId
    where
        F: FnOnce() + Send + 'static,
    {
        self.push_task(
            MonotonicInstant::now().add_duration(delay),
            None,
            Callback::Once(Box::new(f)),
        )
    }

    /// Schedules a repeating callback every `interval`.
    pub fn schedule_every<F>(&self, interval: Duration, f: F) -> TimerId
    where
        F: Fn() + Send + Sync + 'static,
    {
        let interval = interval.max(Duration::from_millis(1));
        self.push_task(
            MonotonicInstant::now().add_duration(interval),
            None,
            Callback::Repeat {
                interval,
                func: Arc::new(f),
            },
        )
    }

    /// Schedules a keyed one-shot callback, cancelling any earlier pending
    /// callback under the same `key`.
    pub fn debounce<F>(&self, key: impl Into<String>, delay: Duration, f: F) -> TimerId
    where
        F: FnOnce() + Send + 'static,
    {
        let key = key.into();
        self.push_task(
            MonotonicInstant::now().add_duration(delay),
            Some(key),
            Callback::Once(Box::new(f)),
        )
    }

    fn push_task(&self, due: MonotonicInstant, key: Option<String>, callback: Callback) -> TimerId {
        let id = alloc_timer_id();
        if self.inner.shutdown.load(AtomicOrdering::Acquire) {
            return id;
        }
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(k) = &key {
            if let Some(old) = guard.keyed.insert(k.clone(), id) {
                guard.cancelled.insert(old);
            }
        }
        guard.heap.push(Reverse(ScheduledTask {
            due_ns: due.as_ns(),
            id,
            key,
            callback,
        }));
        self.inner.cv.notify_one();
        id
    }

    /// Cancels a timer by handle.
    pub fn cancel(&self, id: TimerId) -> bool {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.cancelled.insert(id)
    }

    /// Cancels a keyed timer.
    pub fn cancel_key(&self, key: &str) -> bool {
        let mut guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(id) = guard.keyed.remove(key) {
            guard.cancelled.insert(id);
            true
        } else {
            false
        }
    }

    /// Number of queued (non-cancelled) timers.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        let guard = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.heap.len().saturating_sub(guard.cancelled.len())
    }
}

impl Drop for TimerScheduler {
    fn drop(&mut self) {
        self.inner.shutdown.store(true, AtomicOrdering::Release);
        self.inner.cv.notify_all();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn scheduler_loop(inner: Arc<SchedulerInner>) {
    loop {
        let ready: Vec<Callback> = {
            let mut guard = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if inner.shutdown.load(AtomicOrdering::Acquire) {
                    return;
                }
                while let Some(top_id) = guard.heap.peek().map(|Reverse(t)| t.id) {
                    if guard.cancelled.remove(&top_id) {
                        guard.heap.pop();
                    } else {
                        break;
                    }
                }
                let Some(Reverse(top)) = guard.heap.peek() else {
                    guard = inner
                        .cv
                        .wait(guard)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    continue;
                };
                let now = MonotonicInstant::now();
                if top.due_ns > now.as_ns() {
                    let wait = Duration::from_nanos(top.due_ns - now.as_ns());
                    let (next_guard, _) = inner
                        .cv
                        .wait_timeout(guard, wait)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard = next_guard;
                    continue;
                }
                let mut due_callbacks = Vec::new();
                while let Some((top_id, top_due)) =
                    guard.heap.peek().map(|Reverse(t)| (t.id, t.due_ns))
                {
                    if guard.cancelled.remove(&top_id) {
                        guard.heap.pop();
                        continue;
                    }
                    if top_due > now.as_ns() {
                        break;
                    }
                    let Reverse(task) = guard.heap.pop().expect("peeked task");
                    if let Some(key) = &task.key {
                        if guard.keyed.get(key) == Some(&task.id) {
                            guard.keyed.remove(key);
                        }
                    }
                    match task.callback {
                        Callback::Once(f) => due_callbacks.push(Callback::Once(f)),
                        Callback::Repeat { interval, func } => {
                            let next_due = now.add_duration(interval);
                            due_callbacks.push(Callback::Repeat {
                                interval,
                                func: Arc::clone(&func),
                            });
                            guard.heap.push(Reverse(ScheduledTask {
                                due_ns: next_due.as_ns(),
                                id: task.id,
                                key: task.key,
                                callback: Callback::Repeat { interval, func },
                            }));
                        }
                    }
                }
                break due_callbacks;
            }
        };

        for cb in ready {
            match (cb, inner.pool) {
                (Callback::Once(f), Some(pool)) => pool.submit(f),
                (Callback::Once(f), None) => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
                }
                (Callback::Repeat { func, .. }, Some(pool)) => pool.submit(move || func()),
                (Callback::Repeat { func, .. }, None) => {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| func()));
                }
            }
        }
    }
}

/// Process-wide lazy monotonic timer scheduler backed by [`global_pool`].
#[must_use]
pub fn global_scheduler() -> &'static TimerScheduler {
    static SCHEDULER: OnceLock<TimerScheduler> = OnceLock::new();
    SCHEDULER.get_or_init(|| TimerScheduler::new("atomical-timer"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn deadline_and_periodic_timer_advance_monotonically() {
        let t0 = MonotonicInstant::from_ns(1_000_000);
        let d = Deadline::after_from(t0, Duration::from_millis(50));
        assert!(!d.expired_at(t0));
        assert_eq!(d.remaining_at(t0), Duration::from_millis(50));
        let t1 = t0.add_duration(Duration::from_millis(50));
        assert!(d.expired_at(t1));
        assert_eq!(d.remaining_at(t1), Duration::ZERO);

        let mut p = PeriodicTimer::every_ready(Duration::from_millis(20));
        assert!(p.poll());
        assert!(!p.poll());
    }

    #[test]
    fn event_timer_queue_fires_and_debounces() {
        let mut q = EventTimerQueue::new();
        q.schedule_keyed("save", Duration::from_millis(10), "first");
        q.schedule_keyed("save", Duration::from_millis(10), "second");
        assert_eq!(q.len(), 1);
        thread::sleep(Duration::from_millis(20));
        let fired = q.drain_ready();
        assert_eq!(fired, vec!["second"]);
        assert!(q.is_empty());
    }

    #[test]
    fn scheduler_fires_oneshot_and_debounces() {
        let sched = TimerScheduler::inline("test-timer");
        let hits = Arc::new(AtomicU32::new(0));
        let h1 = Arc::clone(&hits);
        sched.debounce("k", Duration::from_millis(15), move || {
            h1.fetch_add(10, AtomicOrdering::Relaxed);
        });
        let h2 = Arc::clone(&hits);
        sched.debounce("k", Duration::from_millis(15), move || {
            h2.fetch_add(1, AtomicOrdering::Relaxed);
        });
        thread::sleep(Duration::from_millis(50));
        assert_eq!(hits.load(AtomicOrdering::Relaxed), 1);
    }
}
