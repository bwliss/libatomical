//! Lock-free state handoff, coalescing worker pool, deadline-driven idle
//! tracking, and cross-process shared-memory state for Bwliss and KitWM.

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

pub mod ffi;
pub mod idle;
pub mod pool;
pub mod seqlock;
pub mod shm;
pub mod triple_buffer;

pub use idle::{monotonic_now_ns, IdleDeadline, IdleEpoch};
pub use pool::{KeyedCoalescer, WorkerPool, WorkerPoolConfig};
pub use seqlock::{CachePadded, SeqLock};
pub use shm::{
    default_control_path, default_state_path, osd_event_kind, CompositorSnapshot, KeybindsSignal,
    OsdEvent, SharedStateReader, SharedStateWriter, OSD_EVENT_RING_LEN, SHARED_STATE_ABI_VERSION,
};
pub use triple_buffer::{triple_buffer, TripleConsumer, TripleProducer};

/// Crate version encoded as `major << 16 | minor << 8 | patch`.
pub const VERSION: u32 = (0 << 16) | (1 << 8) | 0;

/// Human-readable crate version.
pub const VERSION_STR: &str = env!("CARGO_PKG_VERSION");
