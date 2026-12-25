//! Wait-free single-producer / single-consumer triple buffer for render-logic
//! frame snapshot handoff.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

use crate::seqlock::CachePadded;

const IDX_MASK: u8 = 0b0011;
const DIRTY_BIT: u8 = 0b0100;

struct Shared<T> {
    slots: [CachePadded<UnsafeCell<T>>; 3],
    // Packed middle-buffer slot index (bits 0..=1) plus dirty flag (bit 2).
    mid: CachePadded<AtomicU8>,
    generation: CachePadded<AtomicU64>,
}

unsafe impl<T: Send> Send for Shared<T> {}
unsafe impl<T: Send> Sync for Shared<T> {}

/// Writer half of a triple buffer (logic thread).
pub struct TripleProducer<T> {
    shared: Arc<Shared<T>>,
    back: u8,
}

/// Reader half of a triple buffer (render thread).
pub struct TripleConsumer<T> {
    shared: Arc<Shared<T>>,
    front: u8,
    seen_generation: u64,
}

/// Creates a wait-free SPSC triple buffer seeded with three copies of `initial`.
pub fn triple_buffer<T: Clone>(initial: T) -> (TripleProducer<T>, TripleConsumer<T>) {
    let shared = Arc::new(Shared {
        slots: [
            CachePadded(UnsafeCell::new(initial.clone())),
            CachePadded(UnsafeCell::new(initial.clone())),
            CachePadded(UnsafeCell::new(initial)),
        ],
        mid: CachePadded(AtomicU8::new(1)),
        generation: CachePadded(AtomicU64::new(0)),
    });
    (
        TripleProducer {
            shared: Arc::clone(&shared),
            back: 0,
        },
        TripleConsumer {
            shared,
            front: 2,
            seen_generation: 0,
        },
    )
}

impl<T> TripleProducer<T> {
    /// Mutable access to the private back buffer owned exclusively by the producer.
    #[inline]
    pub fn back_mut(&mut self) -> &mut T {
        unsafe { &mut *self.shared.slots[usize::from(self.back)].0.get() }
    }

    /// Writes `value` into the back buffer and publishes it immediately.
    #[inline]
    pub fn publish(&mut self, value: T) -> u64 {
        *self.back_mut() = value;
        self.swap()
    }

    /// Publishes whatever was written into [`Self::back_mut`] without blocking.
    #[inline]
    pub fn swap(&mut self) -> u64 {
        let gen = self.shared.generation.0.fetch_add(1, Ordering::Relaxed) + 1;
        let prev = self
            .shared
            .mid
            .0
            .swap(self.back | DIRTY_BIT, Ordering::AcqRel);
        self.back = prev & IDX_MASK;
        gen
    }
}

impl<T> TripleConsumer<T> {
    /// Returns true if the producer published a newer snapshot since the last pull.
    #[inline]
    pub fn has_update(&self) -> bool {
        (self.shared.mid.0.load(Ordering::Acquire) & DIRTY_BIT) != 0
    }

    /// Pulls the latest snapshot if one was published; returns whether a swap occurred.
    #[inline]
    pub fn pull(&mut self) -> bool {
        let mid = self.shared.mid.0.load(Ordering::Relaxed);
        if mid & DIRTY_BIT == 0 {
            return false;
        }
        let prev = self.shared.mid.0.swap(self.front, Ordering::AcqRel);
        self.front = prev & IDX_MASK;
        self.seen_generation = self.shared.generation.0.load(Ordering::Acquire);
        true
    }

    /// Shared reference to the currently owned front snapshot.
    #[inline]
    pub fn front(&self) -> &T {
        unsafe { &*self.shared.slots[usize::from(self.front)].0.get() }
    }

    /// Generation of the most recently pulled snapshot.
    #[inline]
    pub fn generation(&self) -> u64 {
        self.seen_generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn triple_buffer_preserves_monotonic_snapshots_without_tearing() {
        let (mut tx, mut rx) = triple_buffer((0u64, 0u64));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let w_done = Arc::clone(&done);

        let writer = thread::spawn(move || {
            for i in 1..=100_000u64 {
                tx.publish((i, i ^ 0x55AA_55AA));
            }
            w_done.store(true, Ordering::Release);
        });

        let mut last = 0u64;
        while !done.load(Ordering::Acquire) {
            if rx.pull() {
                let (v, check) = *rx.front();
                assert_eq!(check, v ^ 0x55AA_55AA);
                assert!(v >= last);
                last = v;
            }
        }
        writer.join().unwrap();
        rx.pull();
        assert_eq!(rx.front().0, 100_000);
        assert_eq!(rx.front().1, 100_000 ^ 0x55AA_55AA);
    }
}
