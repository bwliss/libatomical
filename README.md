<h1 align="center">libatomical</h1>
<p align="center">Shared state and scheduling for Bwliss and KitWM.</p>

<p align="center">
  <a href="https://github.com/bwliss/libatomical/blob/main/Cargo.toml">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/badge/version-v0.1.0.svg?variant=secondary&size=sm&mode=dark&logo=git">
      <img alt="Version" src="https://shieldcn.dev/badge/version-v0.1.0.svg?variant=secondary&size=sm&mode=light&logo=git">
    </picture>
  </a>
  <a href="https://github.com/bwliss/libatomical/actions/workflows/ci.yml">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/badge/CI-GitHub%20Actions.svg?variant=secondary&size=sm&mode=dark&logo=githubactions">
      <img alt="CI" src="https://shieldcn.dev/badge/CI-GitHub%20Actions.svg?variant=secondary&size=sm&mode=light&logo=githubactions">
    </picture>
  </a>
  <a href="LICENSE">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="https://shieldcn.dev/badge/license-MIT.svg?variant=secondary&size=sm&mode=dark&logo=lu:scale">
      <img alt="License" src="https://shieldcn.dev/badge/license-MIT.svg?variant=secondary&size=sm&mode=light&logo=lu:scale">
    </picture>
  </a>
</p>

Use `SeqLock` for snapshots, `triple_buffer` for one producer and one consumer, and `WorkerPool` for background jobs. The shared-memory API scopes compositor state and commands to the Wayland display.

Build on Linux with `cargo test --all-features`. C callers can use [atomical.h](include/atomical.h).

for inquiries, contact hello@buwryy.net

<p align="center">made with ♡ by <a href="https://github.com/buwryme">buwryme</a></p>
