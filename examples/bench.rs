use std::sync::{Mutex, RwLock};
use std::time::Instant;

use atomical::{
    triple_buffer, SeqLock, SharedStateReader, SharedStateWriter, WorkerPool, WorkerPoolConfig,
};

#[allow(dead_code)]
#[derive(Clone, Copy)]
struct Payload {
    x: f32,
    y: f32,
    seq: u64,
    flags: u64,
    a: u64,
    b: u64,
}

fn main() {
    const ITERS: u64 = 2_000_000;
    let init = Payload {
        x: 1.0,
        y: 2.0,
        seq: 0,
        flags: 0,
        a: 11,
        b: 22,
    };

    let seq = SeqLock::new(init);
    let t0 = Instant::now();
    let mut sink = 0u64;
    for _ in 0..ITERS {
        sink = sink.wrapping_add(seq.read().a);
    }
    let seqlock_ns = t0.elapsed().as_nanos() as f64 / ITERS as f64;

    let rwl = RwLock::new(init);
    let t0 = Instant::now();
    for _ in 0..ITERS {
        sink = sink.wrapping_add(rwl.read().unwrap().a);
    }
    let rwlock_ns = t0.elapsed().as_nanos() as f64 / ITERS as f64;

    let mtx = Mutex::new(init);
    let t0 = Instant::now();
    for _ in 0..ITERS {
        sink = sink.wrapping_add(mtx.lock().unwrap().a);
    }
    let mutex_ns = t0.elapsed().as_nanos() as f64 / ITERS as f64;

    let (mut tx, mut rx) = triple_buffer(init);
    let t0 = Instant::now();
    for i in 0..ITERS {
        tx.publish(Payload { seq: i, ..init });
        if rx.pull() {
            sink = sink.wrapping_add(rx.front().seq);
        }
    }
    let tb_ns = t0.elapsed().as_nanos() as f64 / ITERS as f64;

    let path = std::env::temp_dir().join(format!("atomical-bench-{}.state", std::process::id()));
    let mut writer = SharedStateWriter::create(&path).unwrap();
    writer.set_unlink_on_drop(true);
    let reader = SharedStateReader::open(&path).unwrap();
    let t0 = Instant::now();
    for _ in 0..ITERS {
        sink = sink.wrapping_add(reader.read().active_workspace as u64);
    }
    let shm_ns = t0.elapsed().as_nanos() as f64 / ITERS as f64;

    const JOBS: usize = 500;
    let t0 = Instant::now();
    for _ in 0..JOBS {
        std::thread::spawn(|| std::hint::black_box(1u64))
            .join()
            .unwrap();
    }
    let spawn_us = t0.elapsed().as_micros() as f64 / JOBS as f64;

    let pool = WorkerPool::new(WorkerPoolConfig {
        name: "bench".to_owned(),
        threads: 4,
        max_queue: 1024,
    });
    let done = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let t0 = Instant::now();
    for _ in 0..JOBS {
        let d = std::sync::Arc::clone(&done);
        pool.submit(move || {
            std::hint::black_box(1u64);
            d.fetch_add(1, std::sync::atomic::Ordering::Release);
        });
    }
    while done.load(std::sync::atomic::Ordering::Acquire) < JOBS {
        std::hint::spin_loop();
    }
    let pool_us = t0.elapsed().as_micros() as f64 / JOBS as f64;

    std::hint::black_box(sink);
    println!("SeqLock::read      = {seqlock_ns:.2} ns/op");
    println!("RwLock::read       = {rwlock_ns:.2} ns/op ({:.2}x slower)", rwlock_ns / seqlock_ns);
    println!("Mutex::lock        = {mutex_ns:.2} ns/op ({:.2}x slower)", mutex_ns / seqlock_ns);
    println!("TripleBuffer r+w   = {tb_ns:.2} ns/op");
    println!("SharedState::read  = {shm_ns:.2} ns/op");
    println!("std::thread::spawn = {spawn_us:.2} us/job");
    println!("WorkerPool::submit = {pool_us:.2} us/job ({:.2}x faster)", spawn_us / pool_us);
}
