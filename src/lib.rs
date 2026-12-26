//! Lock-free state handoff, coalescing worker pools, monotonic timers,
//! aquaFX-style logging, deadline-driven idle tracking, and cross-process
//! shared-memory state for Bwliss and KitWM.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

pub mod ffi;
pub mod idle;
pub mod logging;
pub mod pool;
pub mod seqlock;
pub mod shm;
pub mod timer;
pub mod triple_buffer;

pub use idle::{monotonic_now_ns, IdleDeadline, IdleEpoch};
pub use logging::{Level as LogLevel, LogSink, MemorySink, NullSink, SessionLog, StderrSink, SESSION_LOG};
pub use pool::{global_pool, io_pool, spawn_named, KeyedCoalescer, WorkerPool, WorkerPoolConfig};
pub use seqlock::{CachePadded, SeqLock};
pub use shm::{
    client_flags, control_path_for, default_control_path, default_state_path, osd_event_kind,
    shm_cmd_kind, state_path_for, CompositorSnapshot, ControlChannel, GenieDoneEvent, KeybindsSignal, OsdEvent,
    SharedStateReader, SharedStateWriter, ShmBlurSettings, ShmClientSummary, ShmCommand,
    CMD_RING_LEN, CTL_ABI_VERSION, GENIE_DONE_RING_LEN, MAX_SHM_CLIENTS, OSD_EVENT_RING_LEN,
    SHARED_STATE_ABI_VERSION,
};
pub use timer::{
    global_scheduler, Deadline, EventTimerQueue, FramePacer, MonotonicInstant, PeriodicTimer,
    TimerId, TimerScheduler,
};
pub use triple_buffer::{triple_buffer, TripleConsumer, TripleProducer};

/// Crate version encoded as `major << 16 | minor << 8 | patch`.
pub const VERSION: u32 = (0 << 16) | (1 << 8) | 0;

/// Human-readable crate version.
pub const VERSION_STR: &str = env!("CARGO_PKG_VERSION");
