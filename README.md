<div align="center">
<h1>libatomical</h1>
<p>lock-free state handoff, coalescing worker pool, and cross-process shared memory for Bwliss and KitWM</p>

![version](https://img.shields.io/badge/version-0.1.0-7c3aed?style=flat-square)
![license](https://img.shields.io/badge/license-MIT-4b5563?style=flat-square)
![rust](https://img.shields.io/badge/rust-1.89+-d97706?style=flat-square)

</div>

## requirements

- Rust 1.89+ (edition 2021)
- Linux (POSIX `mmap`, `CLOCK_MONOTONIC`)

## usage

add `atomical` as a path or git dependency:

```toml
atomical = { path = "../libatomical" }
```

run tests and the microbenchmark:

```bash
cargo test --release
cargo run --release --example bench
```

## features

- `SeqLock<T: Copy>` — cache-line padded single-writer, many-reader lock-free snapshot cell
- `triple_buffer<T>` — wait-free SPSC triple buffer with generation tracking for render/logic handoff
- `WorkerPool` — bounded named thread pool with idle parking (`0%` idle CPU) and keyed coalescing
- `KeyedCoalescer<K, V>` — deduplicates bursty writes (brightness, layout probes) to the latest value
- `SharedStateWriter` / `SharedStateReader` — `0600` mmap seqlock segment at `$XDG_RUNTIME_DIR/bwliss-atomical.state` for zero-syscall compositor → shell state sharing
- `IdleEpoch` / `IdleDeadline` — monotonic activity epoch and exact next-deadline math for event-driven idle timers

## how-it-works

cross-process state lives in a single cache-line aligned `#[repr(C)]` page written atomically by `kitwm` (single writer) and read lock-free by `bwliss-shell`. readers check an even sequence number with `Acquire`/`Release` fences and retry only if a write overlapped.

## caveats

- `SharedStateWriter` assumes one writer process per state file
- `SeqLock` and `SharedState` spin briefly if a reader collides with an in-flight write

## credits

<div align="center">made with ♡ by [buwryme](https://github.com/buwryme)</div>

for inquiries, contact hello@buwryy.net
