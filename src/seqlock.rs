//! Cache-line padded single-writer, many-reader seqlock for `Copy` payloads.

use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::ptr;
use std::sync::atomic::{fence, AtomicU64, Ordering};

/// Aligns a value to a 64-byte cache line to avoid false sharing.
#[repr(C, align(64))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CachePadded<T>(pub T);

impl<T> Deref for CachePadded<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for CachePadded<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Lock-free single-writer / many-reader snapshot cell for small `Copy` types.
///
/// Readers never block and never allocate; if a write overlaps a read, the
/// reader spins until it observes a consistent even sequence number.
#[repr(C)]
pub struct SeqLock<T: Copy> {
    seq: CachePadded<AtomicU64>,
    data: CachePadded<UnsafeCell<T>>,
}

unsafe impl<T: Copy + Send> Send for SeqLock<T> {}
unsafe impl<T: Copy + Send> Sync for SeqLock<T> {}

impl<T: Copy> SeqLock<T> {
    /// Creates a new seqlock initialized with `initial`.
    #[inline]
    pub const fn new(initial: T) -> Self {
        Self {
            seq: CachePadded(AtomicU64::new(0)),
            data: CachePadded(UnsafeCell::new(initial)),
        }
    }

    /// Publishes a new snapshot.
    ///
    /// # Safety contract
    /// Callers must serialize concurrent writers externally (single writer).
    #[inline]
    pub fn write(&self, value: T) {
        let s = self.seq.0.load(Ordering::Relaxed);
        self.seq.0.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        unsafe {
            ptr::write_volatile(self.data.0.get(), value);
        }
        self.seq.0.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Updates the snapshot in place from the current value (single writer).
    #[inline]
    pub fn update<F: FnOnce(&mut T)>(&self, f: F) {
        let s = self.seq.0.load(Ordering::Relaxed);
        let mut value = unsafe { ptr::read_volatile(self.data.0.get()) };
        f(&mut value);
        self.seq.0.store(s.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        unsafe {
            ptr::write_volatile(self.data.0.get(), value);
        }
        self.seq.0.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Reads a consistent snapshot without taking a lock.
    #[inline]
    pub fn read(&self) -> T {
        loop {
            let s1 = self.seq.0.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let value = unsafe { ptr::read_volatile(self.data.0.get()) };
            fence(Ordering::Acquire);
            let s2 = self.seq.0.load(Ordering::Relaxed);
            if s1 == s2 {
                return value;
            }
            std::hint::spin_loop();
        }
    }

    /// Reads the snapshot along with its monotonic even version number.
    #[inline]
    pub fn read_versioned(&self) -> (u64, T) {
        loop {
            let s1 = self.seq.0.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let value = unsafe { ptr::read_volatile(self.data.0.get()) };
            fence(Ordering::Acquire);
            let s2 = self.seq.0.load(Ordering::Relaxed);
            if s1 == s2 {
                return (s1 >> 1, value);
            }
            std::hint::spin_loop();
        }
    }

    /// Current publication version without copying `T`.
    #[inline]
    pub fn version(&self) -> u64 {
        self.seq.0.load(Ordering::Acquire) >> 1
    }

    /// Reads a new snapshot only if its version differs from `last_version`.
    #[inline]
    pub fn read_if_newer(&self, last_version: u64) -> Option<(u64, T)> {
        if self.version() == last_version {
            return None;
        }
        let (v, val) = self.read_versioned();
        (v != last_version).then_some((v, val))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Pair {
        a: u64,
        b: u64,
        c: u64,
    }

    #[test]
    fn seqlock_reads_consistent_snapshots_under_contention() {
        let cell = Arc::new(SeqLock::new(Pair { a: 0, b: 0, c: 0 }));
        let writer_cell = Arc::clone(&cell);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer_done = Arc::clone(&done);

        let writer = thread::spawn(move || {
            for i in 1..=200_000u64 {
                writer_cell.write(Pair {
                    a: i,
                    b: i.wrapping_mul(3),
                    c: i.wrapping_mul(7),
                });
            }
            writer_done.store(true, Ordering::Release);
        });

        let mut readers = Vec::new();
        for _ in 0..4 {
            let r_cell = Arc::clone(&cell);
            let r_done = Arc::clone(&done);
            readers.push(thread::spawn(move || {
                let mut seen = 0u64;
                while !r_done.load(Ordering::Acquire) {
                    let p = r_cell.read();
                    assert_eq!(p.b, p.a.wrapping_mul(3));
                    assert_eq!(p.c, p.a.wrapping_mul(7));
                    assert!(p.a >= seen);
                    seen = p.a;
                }
            }));
        }

        writer.join().unwrap();
        for r in readers {
            r.join().unwrap();
        }
        let final_pair = cell.read();
        assert_eq!(final_pair.a, 200_000);
        assert!(cell.version() >= 200_000);
        assert!(cell.read_if_newer(cell.version()).is_none());
    }
}
