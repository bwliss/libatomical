//! Cross-process lock-free shared-memory state segment for KitWM -> Bwliss-Shell.
//!
//! Uses a file-backed `mmap` in `$XDG_RUNTIME_DIR/bwliss-atomical.state` (mode
//! `0600`) with a single-writer seqlock header so shell readers observe pointer,
//! keyboard layout, global idle activity, GPU render-node identity, and revision
//! counters with zero syscalls and zero Unix-socket roundtrips.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::atomic::{fence, AtomicU64, Ordering};

/// Magic bytes identifying a `libatomical` shared-state segment.
pub const SHARED_STATE_MAGIC: [u8; 8] = *b"ATOMICAL";
/// ABI version of [`SharedLayout`].
pub const SHARED_STATE_ABI_VERSION: u32 = 1;
/// Maximum UTF-8 byte length stored inline for the keyboard layout name.
pub const MAX_KB_LAYOUT_BYTES: usize = 63;
/// Number of entries in the lock-free OSD/media event ring.
pub const OSD_EVENT_RING_LEN: usize = 8;

/// Event kinds written by KitWM into the shared OSD ring so the shell updates
/// immediately without waiting for `pactl subscribe` or sysfs polling.
pub mod osd_event_kind {
    /// Adjust default sink volume by signed `delta` percent.
    pub const VOLUME_DELTA: u8 = 1;
    /// Toggle default sink mute state.
    pub const VOLUME_MUTE_TOGGLE: u8 = 2;
    /// Toggle default source (mic) mute state.
    pub const MIC_MUTE_TOGGLE: u8 = 3;
    /// Adjust display brightness by signed `delta` percent.
    pub const BRIGHTNESS_DELTA: u8 = 4;
    /// Set display brightness OSD directly to `value` percent.
    pub const BRIGHTNESS_PERCENT: u8 = 5;
    /// Set sink volume OSD directly to `value` percent (`flags & 1` = muted).
    pub const VOLUME_PERCENT: u8 = 6;
    /// Set sink mute explicitly (`flags & 1` = muted).
    pub const VOLUME_SET_MUTE: u8 = 7;
    /// Set source mute explicitly (`flags & 1` = muted).
    pub const MIC_SET_MUTE: u8 = 8;
}

/// One instant compositor-to-shell OSD event inside [`CompositorSnapshot`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsdEvent {
    /// Monotonic event sequence number (`1..`). `0` denotes an empty slot.
    pub seq: u64,
    /// Event kind from [`osd_event_kind`].
    pub kind: u8,
    /// Signed percentage step (for `*_DELTA` events).
    pub delta: i8,
    /// Absolute percentage `0..=100` (for `*_PERCENT` events).
    pub value: u8,
    /// Event flags (bit 0 = muted where applicable).
    pub flags: u8,
    /// Reserved padding for explicit alignment.
    pub _pad: u32,
}

/// Default shared-state path beneath `$XDG_RUNTIME_DIR`.
pub fn default_state_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join("bwliss-atomical.state"))
}

/// Default shared control-signal path beneath `$XDG_RUNTIME_DIR`.
pub fn default_control_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join("bwliss-atomical.ctl"))
}

/// Plain snapshot copied out of shared memory without holding any lock.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositorSnapshot {
    /// Latest compositor pointer X in logical pixels.
    pub pointer_x: f32,
    /// Latest compositor pointer Y in logical pixels.
    pub pointer_y: f32,
    /// Monotonic revision bumped when the pointer moves.
    pub pointer_rev: u64,
    /// `CLOCK_MONOTONIC` nanoseconds of the latest global user input event.
    pub activity_ns: u64,
    /// Monotonic revision bumped on every global user input event.
    pub activity_rev: u64,
    /// Active Wayland idle inhibitor count.
    pub inhibitor_count: u32,
    /// Non-zero when a fullscreen client covers the active output.
    pub fullscreen: u8,
    /// Non-zero when the compositor reports the session locked.
    pub locked: u8,
    /// Reserved padding for explicit alignment.
    pub _pad0: [u8; 2],
    /// Monotonic revision bumped whenever managed client list/state changes.
    pub client_rev: u64,
    /// Monotonic revision bumped whenever active workspace/tag state changes.
    pub workspace_rev: u64,
    /// Currently active workspace index (1-based when available).
    pub active_workspace: u32,
    /// Number of active outputs.
    pub output_count: u32,
    /// PCI vendor ID of the compositor's active GPU (e.g. `0x10de`).
    pub gpu_vendor: u32,
    /// PCI device ID of the compositor's active GPU.
    pub gpu_device: u32,
    /// Linux DRM render node major number.
    pub render_node_major: u32,
    /// Linux DRM render node minor number.
    pub render_node_minor: u32,
    /// Monotonic revision bumped when the blurred backdrop changes.
    pub backdrop_rev: u64,
    /// Compositor presented frame sequence counter.
    pub frame_seq: u64,
    /// PID of the compositor writer process.
    pub compositor_pid: u32,
    /// Reserved bitflags.
    pub flags: u32,
    /// Byte length of the valid UTF-8 prefix in `kb_layout`.
    pub kb_layout_len: u8,
    /// Inline UTF-8 keyboard layout name.
    pub kb_layout: [u8; MAX_KB_LAYOUT_BYTES],
    /// Currently focused compositor window ID (`0` when none).
    pub focused_window_id: u64,
    /// Byte length of valid UTF-8 prefix in `focused_title`.
    pub focused_title_len: u16,
    /// Byte length of valid UTF-8 prefix in `focused_app_id`.
    pub focused_app_id_len: u16,
    /// Inline UTF-8 focused window title (zero-copy via SeqLock).
    pub focused_title: [u8; 160],
    /// Inline UTF-8 focused window app_id (zero-copy via SeqLock).
    pub focused_app_id: [u8; 96],
    /// Monotonic sequence counter for `osd_events`.
    pub osd_event_seq: u64,
    /// Ring buffer of recent instant OSD events (volume, mute, brightness).
    pub osd_events: [OsdEvent; OSD_EVENT_RING_LEN],
}

impl Default for CompositorSnapshot {
    fn default() -> Self {
        Self {
            pointer_x: 0.0,
            pointer_y: 0.0,
            pointer_rev: 0,
            activity_ns: 0,
            activity_rev: 0,
            inhibitor_count: 0,
            fullscreen: 0,
            locked: 0,
            _pad0: [0; 2],
            client_rev: 0,
            workspace_rev: 0,
            active_workspace: 1,
            output_count: 1,
            gpu_vendor: 0,
            gpu_device: 0,
            render_node_major: 0,
            render_node_minor: 0,
            backdrop_rev: 0,
            frame_seq: 0,
            compositor_pid: 0,
            flags: 0,
            kb_layout_len: 0,
            kb_layout: [0; MAX_KB_LAYOUT_BYTES],
            focused_window_id: 0,
            focused_title_len: 0,
            focused_app_id_len: 0,
            focused_title: [0; 160],
            focused_app_id: [0; 96],
            osd_event_seq: 0,
            osd_events: [OsdEvent::default(); OSD_EVENT_RING_LEN],
        }
    }
}

impl CompositorSnapshot {
    /// Returns the inline keyboard layout name as a UTF-8 slice.
    #[inline]
    pub fn kb_layout_str(&self) -> &str {
        let len = usize::from(self.kb_layout_len).min(MAX_KB_LAYOUT_BYTES);
        std::str::from_utf8(&self.kb_layout[..len]).unwrap_or("")
    }

    /// Sets the inline keyboard layout name (truncated on a UTF-8 boundary).
    pub fn set_kb_layout(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let mut len = bytes.len().min(MAX_KB_LAYOUT_BYTES);
        while len > 0 && (bytes[len - 1] & 0xC0) == 0x80 && len < bytes.len() {
            len -= 1;
        }
        self.kb_layout = [0; MAX_KB_LAYOUT_BYTES];
        self.kb_layout[..len].copy_from_slice(&bytes[..len]);
        self.kb_layout_len = len as u8;
    }

    /// Returns the inline focused window title as a UTF-8 slice.
    #[inline]
    pub fn focused_title_str(&self) -> &str {
        let len = usize::from(self.focused_title_len).min(160);
        std::str::from_utf8(&self.focused_title[..len]).unwrap_or("")
    }

    /// Returns the inline focused window app_id as a UTF-8 slice.
    #[inline]
    pub fn focused_app_id_str(&self) -> &str {
        let len = usize::from(self.focused_app_id_len).min(96);
        std::str::from_utf8(&self.focused_app_id[..len]).unwrap_or("")
    }

    /// Sets the inline focused window metadata (truncated on UTF-8 boundaries).
    pub fn set_focused_window(&mut self, id: u64, title: &str, app_id: &str) {
        self.focused_window_id = id;
        let tb = title.as_bytes();
        let mut tlen = tb.len().min(160);
        while tlen > 0 && (tb[tlen - 1] & 0xC0) == 0x80 && tlen < tb.len() {
            tlen -= 1;
        }
        self.focused_title = [0; 160];
        self.focused_title[..tlen].copy_from_slice(&tb[..tlen]);
        self.focused_title_len = tlen as u16;

        let ab = app_id.as_bytes();
        let mut alen = ab.len().min(96);
        while alen > 0 && (ab[alen - 1] & 0xC0) == 0x80 && alen < ab.len() {
            alen -= 1;
        }
        self.focused_app_id = [0; 96];
        self.focused_app_id[..alen].copy_from_slice(&ab[..alen]);
        self.focused_app_id_len = alen as u16;
    }

    /// Returns all OSD events with `seq > last_seq` in ascending order.
    pub fn osd_events_since(&self, last_seq: u64) -> Vec<OsdEvent> {
        if self.osd_event_seq <= last_seq {
            return Vec::new();
        }
        let mut out: Vec<OsdEvent> = self
            .osd_events
            .iter()
            .copied()
            .filter(|ev| ev.seq > last_seq && ev.kind != 0)
            .collect();
        out.sort_unstable_by_key(|ev| ev.seq);
        out
    }

    /// Returns true if `compositor_pid` is still alive on this host.
    pub fn is_compositor_alive(&self) -> bool {
        if self.compositor_pid == 0 {
            return false;
        }
        // Signal 0 checks existence without delivering a signal.
        unsafe { libc::kill(self.compositor_pid as libc::pid_t, 0) == 0 }
    }
}

#[repr(C, align(64))]
struct SharedLayout {
    magic: [u8; 8],
    abi_version: u32,
    payload_size: u32,
    seq: AtomicU64,
    _pad: [u8; 40],
    snapshot: CompositorSnapshot,
}

const MAPPING_LEN: usize = std::mem::size_of::<SharedLayout>();

/// Single-writer handle mapped onto the shared-memory state segment.
pub struct SharedStateWriter {
    ptr: NonNull<SharedLayout>,
    path: PathBuf,
    _file: File,
    local: CompositorSnapshot,
    unlink_on_drop: bool,
}

unsafe impl Send for SharedStateWriter {}

/// Lock-free reader handle mapped read-only onto the shared-memory segment.
pub struct SharedStateReader {
    ptr: NonNull<SharedLayout>,
    _file: File,
}

unsafe impl Send for SharedStateReader {}
unsafe impl Sync for SharedStateReader {}

impl SharedStateWriter {
    /// Creates or replaces a shared-state segment at `path` (mode `0600`).
    pub fn create(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.set_len(MAPPING_LEN as u64)?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let ptr = map_rw(&file)?;
        let mut local = CompositorSnapshot::default();
        local.compositor_pid = std::process::id();
        local.activity_ns = crate::idle::monotonic_now_ns();
        unsafe {
            let layout = ptr.as_ptr();
            ptr::write_bytes(layout, 0, 1);
            (*layout).magic = SHARED_STATE_MAGIC;
            (*layout).abi_version = SHARED_STATE_ABI_VERSION;
            (*layout).payload_size = std::mem::size_of::<CompositorSnapshot>() as u32;
            (*layout).seq = AtomicU64::new(0);
            ptr::write_volatile(&mut (*layout).snapshot, local);
        }
        fence(Ordering::Release);
        fs::rename(&tmp, &path)?;
        Ok(Self {
            ptr,
            path,
            _file: file,
            local,
            unlink_on_drop: false,
        })
    }

    /// Creates a segment at the default `$XDG_RUNTIME_DIR/bwliss-atomical.state`.
    pub fn create_default() -> std::io::Result<Self> {
        let path = default_state_path().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "XDG_RUNTIME_DIR unset")
        })?;
        Self::create(path)
    }

    /// Removes the backing file when this writer drops (useful in tests).
    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.unlink_on_drop = unlink;
    }

    /// Path of the mapped state file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the writer's cached copy of the published snapshot.
    #[inline]
    pub fn current(&self) -> &CompositorSnapshot {
        &self.local
    }

    /// Mutates the cached snapshot and publishes it atomically via seqlock.
    #[inline]
    pub fn update<F: FnOnce(&mut CompositorSnapshot)>(&mut self, f: F) {
        f(&mut self.local);
        self.publish();
    }

    /// Convenience helper for recording a pointer move.
    #[inline]
    pub fn set_pointer(&mut self, x: f32, y: f32) {
        if self.local.pointer_x == x && self.local.pointer_y == y {
            return;
        }
        self.local.pointer_x = x;
        self.local.pointer_y = y;
        self.local.pointer_rev = self.local.pointer_rev.wrapping_add(1);
        self.publish();
    }

    /// Convenience helper for recording global user input activity.
    #[inline]
    pub fn note_activity(&mut self, now_ns: u64) {
        self.local.activity_ns = now_ns;
        self.local.activity_rev = self.local.activity_rev.wrapping_add(1);
        self.publish();
    }

    /// Convenience helper for setting the inline keyboard layout name.
    pub fn set_kb_layout(&mut self, name: &str) {
        if self.local.kb_layout_str() == name {
            return;
        }
        self.local.set_kb_layout(name);
        self.publish();
    }

    /// Convenience helper for publishing the active GPU and DRM render node.
    pub fn set_gpu(&mut self, vendor: u32, device: u32, major: u32, minor: u32) {
        self.local.gpu_vendor = vendor;
        self.local.gpu_device = device;
        self.local.render_node_major = major;
        self.local.render_node_minor = minor;
        self.publish();
    }

    /// Bumps the managed-client revision counter.
    #[inline]
    pub fn bump_clients(&mut self) {
        self.local.client_rev = self.local.client_rev.wrapping_add(1);
        self.publish();
    }

    /// Bumps the workspace revision counter and updates the active workspace.
    #[inline]
    pub fn set_workspace(&mut self, active_workspace: u32, output_count: u32) {
        self.local.active_workspace = active_workspace;
        self.local.output_count = output_count;
        self.local.workspace_rev = self.local.workspace_rev.wrapping_add(1);
        self.publish();
    }

    /// Publishes the currently focused window metadata over shared memory.
    #[inline]
    pub fn set_focused_window(&mut self, id: u64, title: &str, app_id: &str) {
        if self.local.focused_window_id == id
            && self.local.focused_title_str() == title
            && self.local.focused_app_id_str() == app_id
        {
            return;
        }
        self.local.set_focused_window(id, title, app_id);
        self.local.client_rev = self.local.client_rev.wrapping_add(1);
        self.publish();
    }

    /// Appends one instant OSD event into the ring and publishes via seqlock.
    #[inline]
    pub fn push_osd_event(&mut self, kind: u8, delta: i8, value: u8, flags: u8) -> u64 {
        let next = self.local.osd_event_seq.wrapping_add(1).max(1);
        let slot = (next as usize) % OSD_EVENT_RING_LEN;
        self.local.osd_event_seq = next;
        self.local.osd_events[slot] = OsdEvent {
            seq: next,
            kind,
            delta,
            value,
            flags,
            _pad: 0,
        };
        self.publish();
        next
    }

    /// Bumps the frame sequence counter (and optional backdrop revision).
    #[inline]
    pub fn note_frame(&mut self, backdrop_changed: bool) {
        self.local.frame_seq = self.local.frame_seq.wrapping_add(1);
        if backdrop_changed {
            self.local.backdrop_rev = self.local.backdrop_rev.wrapping_add(1);
        }
        self.publish();
    }

    #[inline]
    fn publish(&mut self) {
        unsafe {
            let layout = self.ptr.as_ptr();
            let s = (*layout).seq.load(Ordering::Relaxed);
            (*layout).seq.store(s.wrapping_add(1), Ordering::Relaxed);
            fence(Ordering::Release);
            ptr::write_volatile(&mut (*layout).snapshot, self.local);
            (*layout).seq.store(s.wrapping_add(2), Ordering::Release);
        }
    }
}

impl Drop for SharedStateWriter {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), MAPPING_LEN);
        }
        if self.unlink_on_drop {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl SharedStateReader {
    /// Opens an existing shared-state segment at `path` read-only.
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let file = File::open(path.as_ref())?;
        let meta = file.metadata()?;
        if (meta.len() as usize) < MAPPING_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "atomical shared state file too small",
            ));
        }
        let ptr = map_ro(&file)?;
        let header_ok = unsafe {
            let l = ptr.as_ref();
            l.magic == SHARED_STATE_MAGIC
                && l.abi_version == SHARED_STATE_ABI_VERSION
                && l.payload_size == std::mem::size_of::<CompositorSnapshot>() as u32
        };
        if !header_ok {
            unsafe {
                libc::munmap(ptr.as_ptr().cast(), MAPPING_LEN);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "atomical shared state header mismatch",
            ));
        }
        Ok(Self { ptr, _file: file })
    }

    /// Opens the default `$XDG_RUNTIME_DIR/bwliss-atomical.state` segment.
    pub fn open_default() -> Option<Self> {
        let path = default_state_path()?;
        Self::open(path).ok()
    }

    /// Reads a consistent [`CompositorSnapshot`] with zero syscalls and zero locks.
    #[inline]
    pub fn read(&self) -> CompositorSnapshot {
        unsafe {
            let layout = self.ptr.as_ref();
            loop {
                let s1 = layout.seq.load(Ordering::Acquire);
                if s1 & 1 != 0 {
                    std::hint::spin_loop();
                    continue;
                }
                let snap = ptr::read_volatile(&layout.snapshot);
                fence(Ordering::Acquire);
                let s2 = layout.seq.load(Ordering::Relaxed);
                if s1 == s2 {
                    return snap;
                }
                std::hint::spin_loop();
            }
        }
    }

    /// Reads the current sequence version without copying the payload.
    #[inline]
    pub fn version(&self) -> u64 {
        unsafe { self.ptr.as_ref().seq.load(Ordering::Acquire) >> 1 }
    }

    /// Returns a snapshot only if the writer published since `last_version`.
    #[inline]
    pub fn read_if_newer(&self, last_version: u64) -> Option<(u64, CompositorSnapshot)> {
        if self.version() == last_version {
            return None;
        }
        unsafe {
            let layout = self.ptr.as_ref();
            loop {
                let s1 = layout.seq.load(Ordering::Acquire);
                if s1 & 1 != 0 {
                    std::hint::spin_loop();
                    continue;
                }
                let v = s1 >> 1;
                if v == last_version {
                    return None;
                }
                let snap = ptr::read_volatile(&layout.snapshot);
                fence(Ordering::Acquire);
                let s2 = layout.seq.load(Ordering::Relaxed);
                if s1 == s2 {
                    return Some((v, snap));
                }
                std::hint::spin_loop();
            }
        }
    }
}

impl Drop for SharedStateReader {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), MAPPING_LEN);
        }
    }
}

fn map_rw(file: &File) -> std::io::Result<NonNull<SharedLayout>> {
    let raw = unsafe {
        libc::mmap(
            ptr::null_mut(),
            MAPPING_LEN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    NonNull::new(raw.cast())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "null mmap"))
}

fn map_ro(file: &File) -> std::io::Result<NonNull<SharedLayout>> {
    let raw = unsafe {
        libc::mmap(
            ptr::null_mut(),
            MAPPING_LEN,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    NonNull::new(raw.cast())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "null mmap"))
}

/// Checks whether a file exists at `path` using a fast stat syscall.
pub fn state_file_exists(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    unsafe { libc::stat(cpath.as_ptr(), stat.as_mut_ptr()) == 0 }
}

const CTL_MAGIC: [u8; 8] = *b"ATOMCTL1";
const CTL_ABI_VERSION: u32 = 1;

#[repr(C, align(64))]
struct ControlLayout {
    magic: [u8; 8],
    abi_version: u32,
    _reserved: u32,
    keybinds_rev: AtomicU64,
    _pad: [u8; 40],
}

const CTL_LEN: usize = std::mem::size_of::<ControlLayout>();

/// Cross-process lock-free revision signal for shell -> compositor reloads
/// (currently keybind table edits saved to `~/.config/bwliss/keybinds.json`).
pub struct KeybindsSignal {
    ptr: NonNull<ControlLayout>,
    path: PathBuf,
    _file: File,
    unlink_on_drop: bool,
}

unsafe impl Send for KeybindsSignal {}
unsafe impl Sync for KeybindsSignal {}

impl KeybindsSignal {
    /// Opens an existing control segment or atomically creates a fresh one.
    pub fn open_or_create(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(sig) = Self::try_open_rw(&path) {
            return Ok(sig);
        }
        let tmp = path.with_extension(format!("ctl-tmp-{}", std::process::id()));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        file.set_len(CTL_LEN as u64)?;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
        let ptr = map_ctl_rw(&file)?;
        unsafe {
            let layout = ptr.as_ptr();
            ptr::write_bytes(layout, 0, 1);
            (*layout).magic = CTL_MAGIC;
            (*layout).abi_version = CTL_ABI_VERSION;
            (*layout).keybinds_rev = AtomicU64::new(0);
        }
        fence(Ordering::Release);
        match fs::hard_link(&tmp, &path) {
            Ok(()) => {
                let _ = fs::remove_file(&tmp);
                Ok(Self {
                    ptr,
                    path,
                    _file: file,
                    unlink_on_drop: false,
                })
            }
            Err(_) => {
                // Another process created the segment first; reopen theirs, or
                // replace it if it was corrupt/undersized.
                if let Ok(existing) = Self::try_open_rw(&path) {
                    unsafe { libc::munmap(ptr.as_ptr().cast(), CTL_LEN) };
                    let _ = fs::remove_file(&tmp);
                    return Ok(existing);
                }
                fs::rename(&tmp, &path)?;
                Ok(Self {
                    ptr,
                    path,
                    _file: file,
                    unlink_on_drop: false,
                })
            }
        }
    }

    /// Opens or creates the default `$XDG_RUNTIME_DIR/bwliss-atomical.ctl`.
    pub fn open_or_create_default() -> Option<Self> {
        let path = default_control_path()?;
        Self::open_or_create(path).ok()
    }

    fn try_open_rw(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        if (file.metadata()?.len() as usize) < CTL_LEN {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "atomical control segment too small",
            ));
        }
        let ptr = map_ctl_rw(&file)?;
        let ok = unsafe {
            let l = ptr.as_ref();
            l.magic == CTL_MAGIC && l.abi_version == CTL_ABI_VERSION
        };
        if !ok {
            unsafe { libc::munmap(ptr.as_ptr().cast(), CTL_LEN) };
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "atomical control header mismatch",
            ));
        }
        Ok(Self {
            ptr,
            path: path.to_path_buf(),
            _file: file,
            unlink_on_drop: false,
        })
    }

    /// Removes the backing file when dropped (useful in tests).
    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.unlink_on_drop = unlink;
    }

    /// Increments the keybinds revision counter and returns the new version.
    #[inline]
    pub fn bump(&self) -> u64 {
        unsafe {
            self.ptr
                .as_ref()
                .keybinds_rev
                .fetch_add(1, Ordering::Release)
                .wrapping_add(1)
        }
    }

    /// Reads the current keybinds revision counter with zero syscalls.
    #[inline]
    pub fn version(&self) -> u64 {
        unsafe { self.ptr.as_ref().keybinds_rev.load(Ordering::Acquire) }
    }
}

impl Drop for KeybindsSignal {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), CTL_LEN);
        }
        if self.unlink_on_drop {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn map_ctl_rw(file: &File) -> std::io::Result<NonNull<ControlLayout>> {
    let raw = unsafe {
        libc::mmap(
            ptr::null_mut(),
            CTL_LEN,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    NonNull::new(raw.cast())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "null ctl mmap"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osd_event_ring_and_keybinds_signal_roundtrip() {
        let dir = std::env::temp_dir();
        let state_path = dir.join(format!("atomical-osd-test-{}.state", std::process::id()));
        let ctl_path = dir.join(format!("atomical-ctl-test-{}.ctl", std::process::id()));

        let mut writer = SharedStateWriter::create(&state_path).unwrap();
        writer.set_unlink_on_drop(true);
        let reader = SharedStateReader::open(&state_path).unwrap();

        for i in 0..10u8 {
            writer.push_osd_event(osd_event_kind::BRIGHTNESS_DELTA, 5, i, 0);
        }
        let snap = reader.read();
        let events = snap.osd_events_since(6);
        assert_eq!(events.len(), 4);
        assert_eq!(events[0].seq, 7);
        assert_eq!(events[3].seq, 10);
        assert_eq!(events[3].kind, osd_event_kind::BRIGHTNESS_DELTA);
        assert_eq!(events[3].delta, 5);

        let mut sig_a = KeybindsSignal::open_or_create(&ctl_path).unwrap();
        sig_a.set_unlink_on_drop(true);
        let sig_b = KeybindsSignal::open_or_create(&ctl_path).unwrap();
        assert_eq!(sig_b.version(), 0);
        let v1 = sig_a.bump();
        assert_eq!(v1, 1);
        assert_eq!(sig_b.version(), 1);
    }

    #[test]
    fn shared_state_roundtrips_across_writer_and_reader() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("atomical-test-{}.state", std::process::id()));
        let mut writer = SharedStateWriter::create(&path).unwrap();
        writer.set_unlink_on_drop(true);
        writer.set_pointer(123.5, 456.25);
        writer.set_kb_layout("English (US)");
        writer.set_gpu(0x10de, 0x1f95, 226, 129);
        writer.note_activity(42_000_000);
        writer.bump_clients();
        writer.set_workspace(3, 1);

        let reader = SharedStateReader::open(&path).unwrap();
        let snap = reader.read();
        assert_eq!(snap.pointer_x, 123.5);
        assert_eq!(snap.pointer_y, 456.25);
        assert_eq!(snap.kb_layout_str(), "English (US)");
        assert_eq!(snap.gpu_vendor, 0x10de);
        assert_eq!(snap.gpu_device, 0x1f95);
        assert_eq!(snap.render_node_major, 226);
        assert_eq!(snap.render_node_minor, 129);
        assert_eq!(snap.activity_ns, 42_000_000);
        assert_eq!(snap.client_rev, 1);
        assert_eq!(snap.active_workspace, 3);
        assert!(snap.is_compositor_alive());

        let v = reader.version();
        assert!(reader.read_if_newer(v).is_none());
        writer.set_pointer(999.0, 1.0);
        let (v2, snap2) = reader.read_if_newer(v).unwrap();
        assert!(v2 > v);
        assert_eq!(snap2.pointer_x, 999.0);
    }
}
