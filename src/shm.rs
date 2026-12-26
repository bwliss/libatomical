//! Cross-process lock-free shared-memory state and command channels between
//! KitWM and Bwliss-Shell.
//!
//! Uses two file-backed `mmap` segments in `$XDG_RUNTIME_DIR` (mode `0600`):
//! - `bwliss-atomical.state`: single-writer seqlock snapshot carrying pointer,
//!   keyboard layout, global idle activity, workspace tag masks, inline managed
//!   client table, blur settings, GPU identity, OSD events, and genie completion
//!   events with zero syscalls and zero Unix-socket roundtrips.
//! - `bwliss-atomical.ctl`: lock-free multi-producer command ring plus the
//!   keybinds revision counter so shell interactions (workspace switches, window
//!   focus/close/move/restore, genie target rects, layout switches, config
//!   reloads) reach KitWM directly without Unix-socket hops.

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
pub const SHARED_STATE_ABI_VERSION: u32 = 2;
/// Maximum UTF-8 byte length stored inline for the keyboard layout name.
pub const MAX_KB_LAYOUT_BYTES: usize = 63;
/// Number of entries in the lock-free OSD/media event ring.
pub const OSD_EVENT_RING_LEN: usize = 8;
/// Number of entries in the lock-free genie completion event ring.
pub const GENIE_DONE_RING_LEN: usize = 8;
/// Maximum number of managed clients published inline per snapshot.
pub const MAX_SHM_CLIENTS: usize = 64;
/// Maximum UTF-8 bytes for an active special workspace name.
pub const MAX_SPECIAL_NAME_BYTES: usize = 31;
/// Maximum UTF-8 bytes for the primary monitor name.
pub const MAX_MONITOR_NAME_BYTES: usize = 31;
/// Maximum UTF-8 bytes for a client `app_id` inline in [`ShmClientSummary`].
pub const MAX_CLIENT_APP_ID_BYTES: usize = 64;
/// Maximum UTF-8 bytes for a client title inline in [`ShmClientSummary`].
pub const MAX_CLIENT_TITLE_BYTES: usize = 96;
/// Maximum UTF-8 bytes for a client monitor name inline in [`ShmClientSummary`].
pub const MAX_CLIENT_MONITOR_BYTES: usize = 24;
/// Maximum UTF-8 bytes for a genie completion event `app_id`.
pub const MAX_GENIE_APP_ID_BYTES: usize = 62;
/// Number of slots in the shell -> compositor lock-free command ring (power of 2).
pub const CMD_RING_LEN: usize = 64;
/// Maximum UTF-8 bytes carried inline in a [`ShmCommand`].
pub const MAX_CMD_TEXT_BYTES: usize = 84;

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

/// Bitflags on [`ShmClientSummary::flags`].
pub mod client_flags {
    /// Window currently has compositor keyboard focus.
    pub const FOCUSED: u16 = 1 << 0;
    /// Window is minimized (iconified into the dock).
    pub const MINIMIZED: u16 = 1 << 1;
    /// Window is floating rather than tiled.
    pub const FLOATING: u16 = 1 << 2;
    /// Window is fullscreen.
    pub const FULLSCREEN: u16 = 1 << 3;
    /// Window is maximized.
    pub const MAXIMIZED: u16 = 1 << 4;
    /// Window requested urgent attention.
    pub const URGENT: u16 = 1 << 5;
    /// Window belongs to the scratchpad special workspace (`tags = [0]`).
    pub const SCRATCHPAD: u16 = 1 << 6;
}

/// Command kinds sent from shell processes to KitWM over [`ControlChannel`].
pub mod shm_cmd_kind {
    /// Switch active workspace to 1-based tag `arg0`.
    pub const VIEW_TAG: u16 = 1;
    /// Toggle 1-based tag `arg0` in the active tag set.
    pub const TOGGLE_TAG: u16 = 2;
    /// Focus (and reveal workspace of) managed client `arg0`.
    pub const FOCUS_CLIENT: u16 = 3;
    /// Close managed client `arg0`.
    pub const CLOSE_CLIENT: u16 = 4;
    /// Move managed client `arg0` to 1-based tag `arg1` (0 = scratchpad).
    pub const MOVE_CLIENT_TO_TAG: u16 = 5;
    /// Genie-restore minimized client `arg0`, using `rect` when `rect[2] > 0 && rect[3] > 0`.
    pub const RESTORE_CLIENT: u16 = 6;
    /// Minimize managed client `arg0`.
    pub const MINIMIZE_CLIENT: u16 = 7;
    /// Cycle to the next configured keyboard layout.
    pub const SWITCH_KB_LAYOUT: u16 = 8;
    /// Reload KitWM's Python configuration.
    pub const RELOAD_CONFIG: u16 = 9;
    /// Toggle floating state of client `arg0` (0 = focused).
    pub const TOGGLE_FLOATING: u16 = 10;
    /// Toggle fullscreen state of client `arg0` (0 = focused).
    pub const TOGGLE_FULLSCREEN: u16 = 11;
    /// Toggle maximized state of client `arg0` (0 = focused).
    pub const TOGGLE_MAXIMIZED: u16 = 12;
    /// Upsert one dock-icon genie target (`text` = app_id, `rect` = `[x, y, w, h]`).
    pub const GENIE_TARGET_UPSERT: u16 = 13;
    /// Clear all cached dock genie target rects (e.g. dock hidden).
    pub const GENIE_TARGETS_CLEAR: u16 = 14;
    /// Dispatch an arbitrary KitWM binding string in `text` (`"action arg0 arg1"`).
    pub const DISPATCH_ACTION: u16 = 15;
}

fn copy_utf8_prefix<const N: usize>(dst: &mut [u8; N], src: &str) -> usize {
    let bytes = src.as_bytes();
    let mut len = bytes.len().min(N);
    while len > 0 && len < bytes.len() && (bytes[len] & 0xC0) == 0x80 {
        len -= 1;
    }
    *dst = [0; N];
    dst[..len].copy_from_slice(&bytes[..len]);
    len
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

/// One genie animation completion event published over shared memory.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenieDoneEvent {
    /// Monotonic event sequence number (`1..`). `0` denotes an empty slot.
    pub seq: u64,
    /// KitWM stable window/client id.
    pub client_id: u64,
    /// Non-zero when the completed flight was a restore (`0` = minimize).
    pub restore: u8,
    /// Byte length of the valid UTF-8 prefix in `app_id`.
    pub app_id_len: u8,
    /// Inline UTF-8 application id.
    pub app_id: [u8; MAX_GENIE_APP_ID_BYTES],
}

impl Default for GenieDoneEvent {
    fn default() -> Self {
        Self {
            seq: 0,
            client_id: 0,
            restore: 0,
            app_id_len: 0,
            app_id: [0; MAX_GENIE_APP_ID_BYTES],
        }
    }
}

impl GenieDoneEvent {
    /// Returns the inline application id as a UTF-8 slice.
    #[inline]
    pub fn app_id_str(&self) -> &str {
        let len = usize::from(self.app_id_len).min(MAX_GENIE_APP_ID_BYTES);
        std::str::from_utf8(&self.app_id[..len]).unwrap_or("")
    }
}

/// Live compositor backdrop blur settings mirrored inline for reveal/glass sync.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShmBlurSettings {
    /// Non-zero when blur is enabled.
    pub enabled: u8,
    /// Non-zero when window xray blur is enabled.
    pub xray: u8,
    /// Non-zero when layer blur is enabled.
    pub layers: u8,
    /// Non-zero when layer xray blur is enabled.
    pub layer_xray: u8,
    /// Non-zero when popup blur is enabled.
    pub popups: u8,
    /// Non-zero when noise grain is monochrome.
    pub noise_mono: u8,
    /// Dual-Kawase pass count.
    pub passes: u8,
    /// Downsample factor.
    pub downsample: u8,
    /// Blur radius in pixels.
    pub radius: f32,
    /// Noise grain strength.
    pub noise: f32,
}

impl Default for ShmBlurSettings {
    fn default() -> Self {
        Self {
            enabled: 1,
            xray: 0,
            layers: 1,
            layer_xray: 0,
            popups: 1,
            noise_mono: 1,
            passes: 4,
            downsample: 2,
            radius: 8.0,
            noise: 0.02,
        }
    }
}

/// One managed compositor window serialized inline in [`CompositorSnapshot`].
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShmClientSummary {
    /// KitWM stable window/client id.
    pub id: u64,
    /// Client PID when known (`0` otherwise).
    pub pid: u32,
    /// Tag bitmask (bit `i - 1` = tag `i`, `0` when scratchpad/special).
    pub tags_mask: u32,
    /// Window X in logical coordinates.
    pub x: i32,
    /// Window Y in logical coordinates.
    pub y: i32,
    /// Window width in logical pixels.
    pub width: u32,
    /// Window height in logical pixels.
    pub height: u32,
    /// Stacking order index (`0` = bottommost).
    pub z_order: u32,
    /// State bitflags from [`client_flags`].
    pub flags: u16,
    /// Byte length of the valid UTF-8 prefix in `app_id`.
    pub app_id_len: u8,
    /// Byte length of the valid UTF-8 prefix in `title`.
    pub title_len: u8,
    /// Byte length of the valid UTF-8 prefix in `monitor`.
    pub monitor_len: u8,
    /// Reserved alignment padding.
    pub _pad: [u8; 3],
    /// Inline UTF-8 `app_id`.
    pub app_id: [u8; MAX_CLIENT_APP_ID_BYTES],
    /// Inline UTF-8 window title.
    pub title: [u8; MAX_CLIENT_TITLE_BYTES],
    /// Inline UTF-8 output monitor name.
    pub monitor: [u8; MAX_CLIENT_MONITOR_BYTES],
}

impl Default for ShmClientSummary {
    fn default() -> Self {
        Self {
            id: 0,
            pid: 0,
            tags_mask: 0,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            z_order: 0,
            flags: 0,
            app_id_len: 0,
            title_len: 0,
            monitor_len: 0,
            _pad: [0; 3],
            app_id: [0; MAX_CLIENT_APP_ID_BYTES],
            title: [0; MAX_CLIENT_TITLE_BYTES],
            monitor: [0; MAX_CLIENT_MONITOR_BYTES],
        }
    }
}

impl ShmClientSummary {
    /// Populates `app_id`, `title`, and `monitor` truncated on UTF-8 boundaries.
    pub fn set_strings(&mut self, app_id: &str, title: &str, monitor: &str) {
        self.app_id_len = copy_utf8_prefix(&mut self.app_id, app_id) as u8;
        self.title_len = copy_utf8_prefix(&mut self.title, title) as u8;
        self.monitor_len = copy_utf8_prefix(&mut self.monitor, monitor) as u8;
    }

    /// Returns `app_id` as a UTF-8 slice.
    #[inline]
    pub fn app_id_str(&self) -> &str {
        let len = usize::from(self.app_id_len).min(MAX_CLIENT_APP_ID_BYTES);
        std::str::from_utf8(&self.app_id[..len]).unwrap_or("")
    }

    /// Returns `title` as a UTF-8 slice.
    #[inline]
    pub fn title_str(&self) -> &str {
        let len = usize::from(self.title_len).min(MAX_CLIENT_TITLE_BYTES);
        std::str::from_utf8(&self.title[..len]).unwrap_or("")
    }

    /// Returns `monitor` as a UTF-8 slice.
    #[inline]
    pub fn monitor_str(&self) -> &str {
        let len = usize::from(self.monitor_len).min(MAX_CLIENT_MONITOR_BYTES);
        std::str::from_utf8(&self.monitor[..len]).unwrap_or("")
    }

    /// Whether the client has focus.
    #[inline]
    pub fn is_focused(&self) -> bool {
        self.flags & client_flags::FOCUSED != 0
    }

    /// Whether the client is minimized.
    #[inline]
    pub fn is_minimized(&self) -> bool {
        self.flags & client_flags::MINIMIZED != 0
    }

    /// Whether the client is floating.
    #[inline]
    pub fn is_floating(&self) -> bool {
        self.flags & client_flags::FLOATING != 0
    }

    /// Whether the client is fullscreen.
    #[inline]
    pub fn is_fullscreen(&self) -> bool {
        self.flags & client_flags::FULLSCREEN != 0
    }

    /// Whether the client is maximized.
    #[inline]
    pub fn is_maximized(&self) -> bool {
        self.flags & client_flags::MAXIMIZED != 0
    }

    /// Whether the client is parked in the scratchpad special workspace.
    #[inline]
    pub fn is_scratchpad(&self) -> bool {
        self.flags & client_flags::SCRATCHPAD != 0
    }
}

fn sanitize_display_tag(display: &str) -> Option<String> {
    let tag: String = display
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    (!tag.is_empty()).then_some(tag)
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

/// Per-display shared-state path beneath `$XDG_RUNTIME_DIR` so nested
/// compositors never overwrite the host session's segment.
pub fn state_path_for(display: &str) -> Option<PathBuf> {
    let tag = sanitize_display_tag(display)?;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join(format!("bwliss-atomical-{tag}.state")))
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

/// Per-display shared control-signal path beneath `$XDG_RUNTIME_DIR`.
pub fn control_path_for(display: &str) -> Option<PathBuf> {
    let tag = sanitize_display_tag(display)?;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join(format!("bwliss-atomical-{tag}.ctl")))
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
    /// Bitmask of active workspace tags on the primary/focused output (bit `i-1` = tag `i`).
    pub active_tags_mask: u32,
    /// Bitmask of tags that have at least one assigned client.
    pub occupied_tags_mask: u32,
    /// Bitmask of urgent tags.
    pub urgent_tags_mask: u32,
    /// Total number of tags configured on the primary output.
    pub tag_count: u32,
    /// Byte length of the valid UTF-8 prefix in `active_special`.
    pub active_special_len: u8,
    /// Inline active special workspace name (empty when none).
    pub active_special: [u8; MAX_SPECIAL_NAME_BYTES],
    /// Byte length of the valid UTF-8 prefix in `monitor_name`.
    pub monitor_name_len: u8,
    /// Inline primary/focused monitor name (e.g. `eDP-1`).
    pub monitor_name: [u8; MAX_MONITOR_NAME_BYTES],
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
    /// Live compositor blur settings.
    pub blur: ShmBlurSettings,
    /// Monotonic sequence counter for `osd_events`.
    pub osd_event_seq: u64,
    /// Ring buffer of recent instant OSD events (volume, mute, brightness).
    pub osd_events: [OsdEvent; OSD_EVENT_RING_LEN],
    /// Monotonic sequence counter for `genie_done`.
    pub genie_done_seq: u64,
    /// Ring buffer of recent genie flight completion events.
    pub genie_done: [GenieDoneEvent; GENIE_DONE_RING_LEN],
    /// Number of valid entries in `clients` (`0..=MAX_SHM_CLIENTS`).
    pub client_count: u16,
    /// Explicit alignment padding before `clients`.
    pub _pad_clients: [u8; 6],
    /// Inline managed-client snapshot published atomically with workspaces.
    pub clients: [ShmClientSummary; MAX_SHM_CLIENTS],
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
            active_tags_mask: 1,
            occupied_tags_mask: 0,
            urgent_tags_mask: 0,
            tag_count: 9,
            active_special_len: 0,
            active_special: [0; MAX_SPECIAL_NAME_BYTES],
            monitor_name_len: 0,
            monitor_name: [0; MAX_MONITOR_NAME_BYTES],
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
            blur: ShmBlurSettings::default(),
            osd_event_seq: 0,
            osd_events: [OsdEvent::default(); OSD_EVENT_RING_LEN],
            genie_done_seq: 0,
            genie_done: [GenieDoneEvent::default(); GENIE_DONE_RING_LEN],
            client_count: 0,
            _pad_clients: [0; 6],
            clients: [ShmClientSummary::default(); MAX_SHM_CLIENTS],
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
        self.kb_layout_len = copy_utf8_prefix(&mut self.kb_layout, name) as u8;
    }

    /// Returns the inline active special workspace name as a UTF-8 slice.
    #[inline]
    pub fn active_special_str(&self) -> &str {
        let len = usize::from(self.active_special_len).min(MAX_SPECIAL_NAME_BYTES);
        std::str::from_utf8(&self.active_special[..len]).unwrap_or("")
    }

    /// Returns the inline primary monitor name as a UTF-8 slice.
    #[inline]
    pub fn monitor_name_str(&self) -> &str {
        let len = usize::from(self.monitor_name_len).min(MAX_MONITOR_NAME_BYTES);
        std::str::from_utf8(&self.monitor_name[..len]).unwrap_or("")
    }

    /// Updates all workspace bitmasks and monitor/special metadata together.
    pub fn set_workspace_state(
        &mut self,
        active_tags_mask: u32,
        occupied_tags_mask: u32,
        urgent_tags_mask: u32,
        tag_count: u32,
        monitor_name: &str,
        active_special: &str,
    ) {
        self.active_tags_mask = active_tags_mask;
        self.occupied_tags_mask = occupied_tags_mask;
        self.urgent_tags_mask = urgent_tags_mask;
        self.tag_count = tag_count;
        self.active_workspace = if active_tags_mask == 0 {
            1
        } else {
            active_tags_mask.trailing_zeros().saturating_add(1)
        };
        self.monitor_name_len = copy_utf8_prefix(&mut self.monitor_name, monitor_name) as u8;
        self.active_special_len = copy_utf8_prefix(&mut self.active_special, active_special) as u8;
    }

    /// Replaces the inline managed-client table with `clients` (clamped to [`MAX_SHM_CLIENTS`]).
    pub fn set_clients(&mut self, clients: &[ShmClientSummary]) {
        let count = clients.len().min(MAX_SHM_CLIENTS);
        let prev = usize::from(self.client_count).min(MAX_SHM_CLIENTS);
        self.clients[..count].copy_from_slice(&clients[..count]);
        if prev > count {
            for slot in &mut self.clients[count..prev] {
                *slot = ShmClientSummary::default();
            }
        }
        self.client_count = count as u16;
    }

    /// Returns the valid slice of inline managed clients.
    #[inline]
    pub fn clients_slice(&self) -> &[ShmClientSummary] {
        let count = usize::from(self.client_count).min(MAX_SHM_CLIENTS);
        &self.clients[..count]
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
        self.focused_title_len = copy_utf8_prefix(&mut self.focused_title, title) as u16;
        self.focused_app_id_len = copy_utf8_prefix(&mut self.focused_app_id, app_id) as u16;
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

    /// Returns all genie completion events with `seq > last_seq` in ascending order.
    pub fn genie_done_since(&self, last_seq: u64) -> Vec<GenieDoneEvent> {
        if self.genie_done_seq <= last_seq {
            return Vec::new();
        }
        let mut out: Vec<GenieDoneEvent> = self
            .genie_done
            .iter()
            .copied()
            .filter(|ev| ev.seq > last_seq && ev.client_id != 0)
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

    /// Creates a per-display state segment beneath `$XDG_RUNTIME_DIR`.
    pub fn create_for_display(display: &str) -> std::io::Result<Self> {
        let path = state_path_for(display).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "XDG_RUNTIME_DIR unset or display invalid",
            )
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

    /// Appends one genie completion event into the ring and publishes via seqlock.
    #[inline]
    pub fn push_genie_done(&mut self, client_id: u64, restore: bool, app_id: &str) -> u64 {
        let next = self.local.genie_done_seq.wrapping_add(1).max(1);
        let slot = (next as usize) % GENIE_DONE_RING_LEN;
        self.local.genie_done_seq = next;
        let mut ev = GenieDoneEvent {
            seq: next,
            client_id,
            restore: u8::from(restore),
            app_id_len: 0,
            app_id: [0; MAX_GENIE_APP_ID_BYTES],
        };
        ev.app_id_len = copy_utf8_prefix(&mut ev.app_id, app_id) as u8;
        self.local.genie_done[slot] = ev;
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

    /// Opens the per-display state segment beneath `$XDG_RUNTIME_DIR`.
    pub fn open_for_display(display: &str) -> Option<Self> {
        let path = state_path_for(display)?;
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

const CTL_MAGIC: [u8; 8] = *b"ATOMCTL2";
/// ABI version of [`ControlChannel`].
pub const CTL_ABI_VERSION: u32 = 2;

/// One shell -> compositor command placed in the lock-free [`ControlChannel`] ring.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShmCommand {
    /// Command kind from [`shm_cmd_kind`].
    pub kind: u16,
    /// Optional command flags.
    pub flags: u16,
    /// Explicit alignment padding.
    pub _pad0: u32,
    /// Primary 64-bit argument (e.g. client id or 1-based tag index).
    pub arg0: u64,
    /// Secondary 64-bit argument (e.g. target tag index).
    pub arg1: u64,
    /// Optional logical rectangle `[x, y, width, height]`.
    pub rect: [i32; 4],
    /// Byte length of the valid UTF-8 prefix in `text`.
    pub text_len: u8,
    /// Explicit alignment padding.
    pub _pad1: [u8; 3],
    /// Inline UTF-8 payload (e.g. `app_id` or binding dispatch string).
    pub text: [u8; MAX_CMD_TEXT_BYTES],
}

impl Default for ShmCommand {
    fn default() -> Self {
        Self {
            kind: 0,
            flags: 0,
            _pad0: 0,
            arg0: 0,
            arg1: 0,
            rect: [0; 4],
            text_len: 0,
            _pad1: [0; 3],
            text: [0; MAX_CMD_TEXT_BYTES],
        }
    }
}

impl ShmCommand {
    /// Builds a command carrying an optional inline UTF-8 string.
    pub fn with_text(mut self, text: &str) -> Self {
        self.text_len = copy_utf8_prefix(&mut self.text, text) as u8;
        self
    }

    /// Returns the inline UTF-8 payload slice.
    #[inline]
    pub fn text_str(&self) -> &str {
        let len = usize::from(self.text_len).min(MAX_CMD_TEXT_BYTES);
        std::str::from_utf8(&self.text[..len]).unwrap_or("")
    }

    /// Switch active workspace to 1-based `tag_id`.
    pub fn view_tag(tag_id: u32) -> Self {
        Self {
            kind: shm_cmd_kind::VIEW_TAG,
            arg0: u64::from(tag_id),
            ..Self::default()
        }
    }

    /// Toggle 1-based `tag_id` in the active tag set.
    pub fn toggle_tag(tag_id: u32) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_TAG,
            arg0: u64::from(tag_id),
            ..Self::default()
        }
    }

    /// Focus managed client `client_id`.
    pub fn focus_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::FOCUS_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    /// Close managed client `client_id`.
    pub fn close_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::CLOSE_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    /// Move managed client `client_id` to 1-based `tag_id` (`0` = scratchpad).
    pub fn move_client_to_tag(client_id: u64, tag_id: u32) -> Self {
        Self {
            kind: shm_cmd_kind::MOVE_CLIENT_TO_TAG,
            arg0: client_id,
            arg1: u64::from(tag_id),
            ..Self::default()
        }
    }

    /// Genie-restore minimized client `client_id` with an optional icon rect.
    pub fn restore_client(client_id: u64, rect: Option<[i32; 4]>) -> Self {
        Self {
            kind: shm_cmd_kind::RESTORE_CLIENT,
            arg0: client_id,
            rect: rect.unwrap_or([0; 4]),
            ..Self::default()
        }
    }

    /// Minimize managed client `client_id`.
    pub fn minimize_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::MINIMIZE_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    /// Cycle keyboard layout.
    pub fn switch_kb_layout() -> Self {
        Self {
            kind: shm_cmd_kind::SWITCH_KB_LAYOUT,
            ..Self::default()
        }
    }

    /// Reload KitWM's Python configuration.
    pub fn reload_config() -> Self {
        Self {
            kind: shm_cmd_kind::RELOAD_CONFIG,
            ..Self::default()
        }
    }

    /// Toggle floating state of `client_id` (`0` = currently focused).
    pub fn toggle_floating(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_FLOATING,
            arg0: client_id,
            ..Self::default()
        }
    }

    /// Toggle fullscreen state of `client_id` (`0` = currently focused).
    pub fn toggle_fullscreen(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_FULLSCREEN,
            arg0: client_id,
            ..Self::default()
        }
    }

    /// Toggle maximized state of `client_id` (`0` = currently focused).
    pub fn toggle_maximized(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_MAXIMIZED,
            arg0: client_id,
            ..Self::default()
        }
    }

    /// Upsert one dock-icon genie target rect for `app_id`.
    pub fn genie_target_upsert(app_id: &str, rect: [i32; 4]) -> Self {
        Self {
            kind: shm_cmd_kind::GENIE_TARGET_UPSERT,
            rect,
            ..Self::default()
        }
        .with_text(app_id)
    }

    /// Clear all dock genie target rects.
    pub fn genie_targets_clear() -> Self {
        Self {
            kind: shm_cmd_kind::GENIE_TARGETS_CLEAR,
            ..Self::default()
        }
    }

    /// Dispatch an arbitrary binding action string (e.g. `"quit"`).
    pub fn dispatch_action(action: &str) -> Self {
        Self {
            kind: shm_cmd_kind::DISPATCH_ACTION,
            ..Self::default()
        }
        .with_text(action)
    }
}

#[repr(C, align(64))]
struct CommandSlot {
    seq: AtomicU64,
    _pad: [u8; 56],
    cmd: ShmCommand,
}

#[repr(C, align(64))]
struct ControlLayout {
    magic: [u8; 8],
    abi_version: u32,
    ring_len: u32,
    keybinds_rev: AtomicU64,
    _pad_hdr: [u8; 40],
    write_pos: AtomicU64,
    _pad_w: [u8; 56],
    read_pos: AtomicU64,
    _pad_r: [u8; 56],
    slots: [CommandSlot; CMD_RING_LEN],
}

const CTL_LEN: usize = std::mem::size_of::<ControlLayout>();
const CMD_RING_MASK: u64 = (CMD_RING_LEN as u64) - 1;

/// Lock-free cross-process shared-memory command channel (`bwliss-atomical.ctl`).
///
/// Multiple shell processes/threads can push [`ShmCommand`]s concurrently without
/// locks or syscalls, while KitWM drains them in FIFO order on every loop turn.
/// Also houses the `keybinds_rev` counter used by [`KeybindsSignal`].
pub struct ControlChannel {
    ptr: NonNull<ControlLayout>,
    path: PathBuf,
    _file: File,
    unlink_on_drop: bool,
}

unsafe impl Send for ControlChannel {}
unsafe impl Sync for ControlChannel {}

impl ControlChannel {
    /// Atomically creates a fresh control segment at `path` (compositor startup).
    pub fn create_fresh(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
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
        Self::init_layout(ptr);
        fence(Ordering::Release);
        fs::rename(&tmp, &path)?;
        Ok(Self {
            ptr,
            path,
            _file: file,
            unlink_on_drop: false,
        })
    }

    /// Creates a fresh control segment at `$XDG_RUNTIME_DIR/bwliss-atomical.ctl`.
    pub fn create_fresh_default() -> Option<Self> {
        let path = default_control_path()?;
        Self::create_fresh(path).ok()
    }

    /// Creates a fresh per-display control segment beneath `$XDG_RUNTIME_DIR`.
    pub fn create_fresh_for_display(display: &str) -> Option<Self> {
        let path = control_path_for(display)?;
        Self::create_fresh(path).ok()
    }

    /// Opens an existing control segment or atomically creates a fresh one.
    pub fn open_or_create(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(ch) = Self::try_open_rw(&path) {
            return Ok(ch);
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
        Self::init_layout(ptr);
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

    /// Opens an existing control segment read/write without creating one.
    pub fn open_existing(path: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::try_open_rw(path.as_ref())
    }

    /// Opens or creates the default `$XDG_RUNTIME_DIR/bwliss-atomical.ctl`.
    pub fn open_or_create_default() -> Option<Self> {
        let path = default_control_path()?;
        Self::open_or_create(path).ok()
    }

    /// Opens or creates the per-display control segment beneath `$XDG_RUNTIME_DIR`.
    pub fn open_or_create_for_display(display: &str) -> Option<Self> {
        let path = control_path_for(display)?;
        Self::open_or_create(path).ok()
    }

    fn init_layout(ptr: NonNull<ControlLayout>) {
        unsafe {
            let layout = ptr.as_ptr();
            ptr::write_bytes(layout, 0, 1);
            (*layout).magic = CTL_MAGIC;
            (*layout).abi_version = CTL_ABI_VERSION;
            (*layout).ring_len = CMD_RING_LEN as u32;
            (*layout).keybinds_rev = AtomicU64::new(0);
            (*layout).write_pos = AtomicU64::new(0);
            (*layout).read_pos = AtomicU64::new(0);
            for i in 0..CMD_RING_LEN {
                (*layout).slots[i].seq = AtomicU64::new(i as u64);
            }
        }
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
            l.magic == CTL_MAGIC
                && l.abi_version == CTL_ABI_VERSION
                && l.ring_len == CMD_RING_LEN as u32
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

    /// Enqueues one [`ShmCommand`] lock-free (safe across threads and processes).
    /// Returns `false` if the ring is full.
    pub fn push(&self, cmd: ShmCommand) -> bool {
        unsafe {
            let layout = self.ptr.as_ptr();
            let mut pos = (*layout).write_pos.load(Ordering::Relaxed);
            loop {
                let slot = &mut (*layout).slots[(pos & CMD_RING_MASK) as usize];
                let seq = slot.seq.load(Ordering::Acquire);
                let diff = (seq as i64).wrapping_sub(pos as i64);
                if diff == 0 {
                    match (*layout).write_pos.compare_exchange_weak(
                        pos,
                        pos.wrapping_add(1),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            ptr::write_volatile(&mut slot.cmd, cmd);
                            slot.seq.store(pos.wrapping_add(1), Ordering::Release);
                            return true;
                        }
                        Err(actual) => pos = actual,
                    }
                } else if diff < 0 {
                    return false;
                } else {
                    std::hint::spin_loop();
                    pos = (*layout).write_pos.load(Ordering::Relaxed);
                }
            }
        }
    }

    /// Returns `true` if at least one command is ready to drain (single load).
    #[inline]
    pub fn has_pending(&self) -> bool {
        unsafe {
            let layout = self.ptr.as_ref();
            let pos = layout.read_pos.load(Ordering::Relaxed);
            let slot = &layout.slots[(pos & CMD_RING_MASK) as usize];
            slot.seq.load(Ordering::Acquire) == pos.wrapping_add(1)
        }
    }

    /// Drains all ready commands in FIFO order (single-consumer: compositor loop).
    pub fn drain(&self, out: &mut Vec<ShmCommand>) -> usize {
        let mut drained = 0;
        unsafe {
            let layout = self.ptr.as_ptr();
            loop {
                let pos = (*layout).read_pos.load(Ordering::Relaxed);
                let slot = &(*layout).slots[(pos & CMD_RING_MASK) as usize];
                let seq = slot.seq.load(Ordering::Acquire);
                let diff = (seq as i64).wrapping_sub(pos.wrapping_add(1) as i64);
                if diff != 0 {
                    break;
                }
                let cmd = ptr::read_volatile(&slot.cmd);
                (*layout).read_pos.store(pos.wrapping_add(1), Ordering::Relaxed);
                slot.seq
                    .store(pos.wrapping_add(CMD_RING_LEN as u64), Ordering::Release);
                out.push(cmd);
                drained += 1;
            }
        }
        drained
    }

    /// Increments the keybinds revision counter and returns the new version.
    #[inline]
    pub fn bump_keybinds(&self) -> u64 {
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
    pub fn keybinds_version(&self) -> u64 {
        unsafe { self.ptr.as_ref().keybinds_rev.load(Ordering::Acquire) }
    }
}

impl Drop for ControlChannel {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), CTL_LEN);
        }
        if self.unlink_on_drop {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Cross-process lock-free revision signal for shell -> compositor keybind reloads.
/// Backed by the shared [`ControlChannel`] segment (`bwliss-atomical.ctl`).
pub struct KeybindsSignal {
    inner: ControlChannel,
}

impl KeybindsSignal {
    /// Opens an existing control segment or atomically creates a fresh one.
    pub fn open_or_create(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        Ok(Self {
            inner: ControlChannel::open_or_create(path)?,
        })
    }

    /// Opens or creates the default `$XDG_RUNTIME_DIR/bwliss-atomical.ctl`.
    pub fn open_or_create_default() -> Option<Self> {
        ControlChannel::open_or_create_default().map(|inner| Self { inner })
    }

    /// Removes the backing file when dropped (useful in tests).
    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.inner.set_unlink_on_drop(unlink);
    }

    /// Increments the keybinds revision counter and returns the new version.
    #[inline]
    pub fn bump(&self) -> u64 {
        self.inner.bump_keybinds()
    }

    /// Reads the current keybinds revision counter with zero syscalls.
    #[inline]
    pub fn version(&self) -> u64 {
        self.inner.keybinds_version()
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
    fn shared_state_roundtrips_workspaces_clients_and_genie() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("atomical-test-{}.state", std::process::id()));
        let mut writer = SharedStateWriter::create(&path).unwrap();
        writer.set_unlink_on_drop(true);
        writer.set_pointer(123.5, 456.25);
        writer.set_kb_layout("English (US)");
        writer.set_gpu(0x10de, 0x1f95, 226, 129);
        writer.note_activity(42_000_000);

        let mut client = ShmClientSummary {
            id: 42,
            pid: 1337,
            tags_mask: 1 << 2,
            x: 100,
            y: 50,
            width: 1200,
            height: 800,
            z_order: 3,
            flags: client_flags::FOCUSED | client_flags::FLOATING,
            ..Default::default()
        };
        client.set_strings("firefox", "Mozilla Firefox", "eDP-1");

        writer.update(|s| {
            s.set_workspace_state(1 << 2, (1 << 0) | (1 << 2), 0, 10, "eDP-1", "");
            s.set_clients(&[client]);
            s.set_focused_window(42, "Mozilla Firefox", "firefox");
            s.workspace_rev = s.workspace_rev.wrapping_add(1);
            s.client_rev = s.client_rev.wrapping_add(1);
        });
        writer.push_genie_done(42, true, "firefox");

        let reader = SharedStateReader::open(&path).unwrap();
        let snap = reader.read();
        assert_eq!(snap.pointer_x, 123.5);
        assert_eq!(snap.pointer_y, 456.25);
        assert_eq!(snap.kb_layout_str(), "English (US)");
        assert_eq!(snap.active_workspace, 3);
        assert_eq!(snap.active_tags_mask, 1 << 2);
        assert_eq!(snap.occupied_tags_mask, (1 << 0) | (1 << 2));
        assert_eq!(snap.tag_count, 10);
        assert_eq!(snap.monitor_name_str(), "eDP-1");
        assert_eq!(snap.clients_slice().len(), 1);
        let c = &snap.clients_slice()[0];
        assert_eq!(c.id, 42);
        assert_eq!(c.app_id_str(), "firefox");
        assert_eq!(c.title_str(), "Mozilla Firefox");
        assert!(c.is_focused() && c.is_floating() && !c.is_minimized());
        let done = snap.genie_done_since(0);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].client_id, 42);
        assert_eq!(done[0].restore, 1);
        assert_eq!(done[0].app_id_str(), "firefox");
        assert!(snap.is_compositor_alive());

        let v = reader.version();
        assert!(reader.read_if_newer(v).is_none());
        writer.set_pointer(999.0, 1.0);
        let (v2, snap2) = reader.read_if_newer(v).unwrap();
        assert!(v2 > v);
        assert_eq!(snap2.pointer_x, 999.0);
    }

    #[test]
    fn control_channel_mpsc_roundtrip_and_wrap() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("atomical-ring-test-{}.ctl", std::process::id()));
        let mut ch = ControlChannel::create_fresh(&path).unwrap();
        ch.set_unlink_on_drop(true);
        let prod = std::sync::Arc::new(ControlChannel::open_existing(&path).unwrap());

        assert!(!ch.has_pending());
        assert!(prod.push(ShmCommand::view_tag(4)));
        assert!(prod.push(ShmCommand::restore_client(99, Some([10, 20, 48, 48]))));
        assert!(prod.push(ShmCommand::genie_target_upsert("kitty", [5, 6, 40, 40])));
        assert!(ch.has_pending());

        let mut out = Vec::new();
        assert_eq!(ch.drain(&mut out), 3);
        assert_eq!(out[0].kind, shm_cmd_kind::VIEW_TAG);
        assert_eq!(out[0].arg0, 4);
        assert_eq!(out[1].kind, shm_cmd_kind::RESTORE_CLIENT);
        assert_eq!(out[1].arg0, 99);
        assert_eq!(out[1].rect, [10, 20, 48, 48]);
        assert_eq!(out[2].kind, shm_cmd_kind::GENIE_TARGET_UPSERT);
        assert_eq!(out[2].text_str(), "kitty");
        assert!(!ch.has_pending());

        // Stress wrap-around with 4 concurrent producer threads.
        let mut threads = Vec::new();
        for tid in 0..4u64 {
            let p = std::sync::Arc::clone(&prod);
            threads.push(std::thread::spawn(move || {
                for i in 0..40u64 {
                    while !p.push(ShmCommand::focus_client(tid * 1000 + i)) {
                        std::thread::yield_now();
                    }
                }
            }));
        }
        let mut total = Vec::new();
        while total.len() < 160 {
            ch.drain(&mut total);
            std::thread::yield_now();
        }
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(total.len(), 160);
    }
}
