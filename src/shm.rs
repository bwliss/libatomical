//! Cross-process lock-free shared-memory state and command.

use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::ptr::{self, NonNull};
use std::sync::atomic::{fence, AtomicU64, Ordering};

pub const SHARED_STATE_MAGIC: [u8; 8] = *b"ATOMICAL";

pub const SHARED_STATE_ABI_VERSION: u32 = 3;

pub const MAX_KB_LAYOUT_BYTES: usize = 63;

pub const OSD_EVENT_RING_LEN: usize = 8;

pub const GENIE_DONE_RING_LEN: usize = 8;

pub const MAX_SHM_CLIENTS: usize = 64;

pub const MAX_SPECIAL_NAME_BYTES: usize = 31;

pub const MAX_MONITOR_NAME_BYTES: usize = 31;

pub const MAX_CLIENT_APP_ID_BYTES: usize = 64;

pub const MAX_CLIENT_TITLE_BYTES: usize = 96;

pub const MAX_CLIENT_MONITOR_BYTES: usize = 24;

pub const MAX_GENIE_APP_ID_BYTES: usize = 62;

pub const MAX_ANR_TITLE_BYTES: usize = 96;

pub const MAX_ANR_APP_ID_BYTES: usize = 64;

pub const CMD_RING_LEN: usize = 64;

pub const MAX_CMD_TEXT_BYTES: usize = 84;

pub mod osd_event_kind {

    pub const VOLUME_DELTA: u8 = 1;

    pub const VOLUME_MUTE_TOGGLE: u8 = 2;

    pub const MIC_MUTE_TOGGLE: u8 = 3;

    pub const BRIGHTNESS_DELTA: u8 = 4;

    pub const BRIGHTNESS_PERCENT: u8 = 5;

    pub const VOLUME_PERCENT: u8 = 6;

    pub const VOLUME_SET_MUTE: u8 = 7;

    pub const MIC_SET_MUTE: u8 = 8;
}

pub mod client_flags {

    pub const FOCUSED: u16 = 1 << 0;

    pub const MINIMIZED: u16 = 1 << 1;

    pub const FLOATING: u16 = 1 << 2;

    pub const FULLSCREEN: u16 = 1 << 3;

    pub const MAXIMIZED: u16 = 1 << 4;

    pub const URGENT: u16 = 1 << 5;

    pub const SCRATCHPAD: u16 = 1 << 6;

    pub const UNRESPONSIVE: u16 = 1 << 7;
}

pub mod shm_cmd_kind {

    pub const VIEW_TAG: u16 = 1;

    pub const TOGGLE_TAG: u16 = 2;

    pub const FOCUS_CLIENT: u16 = 3;

    pub const CLOSE_CLIENT: u16 = 4;

    pub const MOVE_CLIENT_TO_TAG: u16 = 5;

    pub const RESTORE_CLIENT: u16 = 6;

    pub const MINIMIZE_CLIENT: u16 = 7;

    pub const SWITCH_KB_LAYOUT: u16 = 8;

    pub const RELOAD_CONFIG: u16 = 9;

    pub const TOGGLE_FLOATING: u16 = 10;

    pub const TOGGLE_FULLSCREEN: u16 = 11;

    pub const TOGGLE_MAXIMIZED: u16 = 12;

    pub const GENIE_TARGET_UPSERT: u16 = 13;

    pub const GENIE_TARGETS_CLEAR: u16 = 14;

    pub const DISPATCH_ACTION: u16 = 15;

    pub const KILL_CLIENT: u16 = 16;

    pub const ANR_WAIT_CLIENT: u16 = 17;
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

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsdEvent {

    pub seq: u64,

    pub kind: u8,

    pub delta: i8,

    pub value: u8,

    pub flags: u8,

    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GenieDoneEvent {

    pub seq: u64,

    pub client_id: u64,

    pub restore: u8,

    pub app_id_len: u8,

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

    #[inline]
    pub fn app_id_str(&self) -> &str {
        let len = usize::from(self.app_id_len).min(MAX_GENIE_APP_ID_BYTES);
        std::str::from_utf8(&self.app_id[..len]).unwrap_or("")
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnrEvent {
    pub seq: u64,
    pub client_id: u64,
    pub pid: u32,
    pub elapsed_secs: u16,
    pub active: u8,
    pub title_len: u8,
    pub app_id_len: u8,
    pub _pad: [u8; 7],
    pub title: [u8; MAX_ANR_TITLE_BYTES],
    pub app_id: [u8; MAX_ANR_APP_ID_BYTES],
}

impl Default for AnrEvent {
    fn default() -> Self {
        Self {
            seq: 0,
            client_id: 0,
            pid: 0,
            elapsed_secs: 0,
            active: 0,
            title_len: 0,
            app_id_len: 0,
            _pad: [0; 7],
            title: [0; MAX_ANR_TITLE_BYTES],
            app_id: [0; MAX_ANR_APP_ID_BYTES],
        }
    }
}

impl AnrEvent {
    pub fn set_strings(&mut self, title: &str, app_id: &str) {
        self.title_len = copy_utf8_prefix(&mut self.title, title) as u8;
        self.app_id_len = copy_utf8_prefix(&mut self.app_id, app_id) as u8;
    }

    #[inline]
    pub fn title_str(&self) -> &str {
        let len = usize::from(self.title_len).min(MAX_ANR_TITLE_BYTES);
        std::str::from_utf8(&self.title[..len]).unwrap_or("")
    }

    #[inline]
    pub fn app_id_str(&self) -> &str {
        let len = usize::from(self.app_id_len).min(MAX_ANR_APP_ID_BYTES);
        std::str::from_utf8(&self.app_id[..len]).unwrap_or("")
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShmBlurSettings {

    pub enabled: u8,

    pub xray: u8,

    pub layers: u8,

    pub layer_xray: u8,

    pub popups: u8,

    pub noise_mono: u8,

    pub passes: u8,

    pub downsample: u8,

    pub radius: f32,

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

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShmClientSummary {

    pub id: u64,

    pub pid: u32,

    pub tags_mask: u32,

    pub x: i32,

    pub y: i32,

    pub width: u32,

    pub height: u32,

    pub z_order: u32,

    pub flags: u16,

    pub app_id_len: u8,

    pub title_len: u8,

    pub monitor_len: u8,

    pub _pad: [u8; 3],

    pub app_id: [u8; MAX_CLIENT_APP_ID_BYTES],

    pub title: [u8; MAX_CLIENT_TITLE_BYTES],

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

    pub fn set_strings(&mut self, app_id: &str, title: &str, monitor: &str) {
        self.app_id_len = copy_utf8_prefix(&mut self.app_id, app_id) as u8;
        self.title_len = copy_utf8_prefix(&mut self.title, title) as u8;
        self.monitor_len = copy_utf8_prefix(&mut self.monitor, monitor) as u8;
    }

    #[inline]
    pub fn app_id_str(&self) -> &str {
        let len = usize::from(self.app_id_len).min(MAX_CLIENT_APP_ID_BYTES);
        std::str::from_utf8(&self.app_id[..len]).unwrap_or("")
    }

    #[inline]
    pub fn title_str(&self) -> &str {
        let len = usize::from(self.title_len).min(MAX_CLIENT_TITLE_BYTES);
        std::str::from_utf8(&self.title[..len]).unwrap_or("")
    }

    #[inline]
    pub fn monitor_str(&self) -> &str {
        let len = usize::from(self.monitor_len).min(MAX_CLIENT_MONITOR_BYTES);
        std::str::from_utf8(&self.monitor[..len]).unwrap_or("")
    }

    #[inline]
    pub fn is_focused(&self) -> bool {
        self.flags & client_flags::FOCUSED != 0
    }

    #[inline]
    pub fn is_minimized(&self) -> bool {
        self.flags & client_flags::MINIMIZED != 0
    }

    #[inline]
    pub fn is_floating(&self) -> bool {
        self.flags & client_flags::FLOATING != 0
    }

    #[inline]
    pub fn is_fullscreen(&self) -> bool {
        self.flags & client_flags::FULLSCREEN != 0
    }

    #[inline]
    pub fn is_maximized(&self) -> bool {
        self.flags & client_flags::MAXIMIZED != 0
    }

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

pub fn default_state_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join("bwliss-atomical.state"))
}

pub fn state_path_for(display: &str) -> Option<PathBuf> {
    let tag = sanitize_display_tag(display)?;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join(format!("bwliss-atomical-{tag}.state")))
}

pub fn default_control_path() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join("bwliss-atomical.ctl"))
}

pub fn control_path_for(display: &str) -> Option<PathBuf> {
    let tag = sanitize_display_tag(display)?;
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    let path = PathBuf::from(dir);
    if !path.is_absolute() {
        return None;
    }
    Some(path.join(format!("bwliss-atomical-{tag}.ctl")))
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompositorSnapshot {

    pub pointer_x: f32,

    pub pointer_y: f32,

    pub pointer_rev: u64,

    pub activity_ns: u64,

    pub activity_rev: u64,

    pub inhibitor_count: u32,

    pub fullscreen: u8,

    pub locked: u8,

    pub _pad0: [u8; 2],

    pub client_rev: u64,

    pub workspace_rev: u64,

    pub active_workspace: u32,

    pub output_count: u32,

    pub active_tags_mask: u32,

    pub occupied_tags_mask: u32,

    pub urgent_tags_mask: u32,

    pub tag_count: u32,

    pub active_special_len: u8,

    pub active_special: [u8; MAX_SPECIAL_NAME_BYTES],

    pub monitor_name_len: u8,

    pub monitor_name: [u8; MAX_MONITOR_NAME_BYTES],

    pub gpu_vendor: u32,

    pub gpu_device: u32,

    pub render_node_major: u32,

    pub render_node_minor: u32,

    pub backdrop_rev: u64,

    pub frame_seq: u64,

    pub compositor_pid: u32,

    pub flags: u32,

    pub kb_layout_len: u8,

    pub kb_layout: [u8; MAX_KB_LAYOUT_BYTES],

    pub focused_window_id: u64,

    pub focused_title_len: u16,

    pub focused_app_id_len: u16,

    pub focused_title: [u8; 160],

    pub focused_app_id: [u8; 96],

    pub blur: ShmBlurSettings,

    pub osd_event_seq: u64,

    pub osd_events: [OsdEvent; OSD_EVENT_RING_LEN],

    pub genie_done_seq: u64,

    pub genie_done: [GenieDoneEvent; GENIE_DONE_RING_LEN],

    pub anr: AnrEvent,

    pub client_count: u16,

    pub _pad_clients: [u8; 6],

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
            anr: AnrEvent::default(),
            client_count: 0,
            _pad_clients: [0; 6],
            clients: [ShmClientSummary::default(); MAX_SHM_CLIENTS],
        }
    }
}

impl CompositorSnapshot {

    #[inline]
    pub fn kb_layout_str(&self) -> &str {
        let len = usize::from(self.kb_layout_len).min(MAX_KB_LAYOUT_BYTES);
        std::str::from_utf8(&self.kb_layout[..len]).unwrap_or("")
    }

    pub fn set_kb_layout(&mut self, name: &str) {
        self.kb_layout_len = copy_utf8_prefix(&mut self.kb_layout, name) as u8;
    }

    #[inline]
    pub fn active_special_str(&self) -> &str {
        let len = usize::from(self.active_special_len).min(MAX_SPECIAL_NAME_BYTES);
        std::str::from_utf8(&self.active_special[..len]).unwrap_or("")
    }

    #[inline]
    pub fn monitor_name_str(&self) -> &str {
        let len = usize::from(self.monitor_name_len).min(MAX_MONITOR_NAME_BYTES);
        std::str::from_utf8(&self.monitor_name[..len]).unwrap_or("")
    }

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

    #[inline]
    pub fn clients_slice(&self) -> &[ShmClientSummary] {
        let count = usize::from(self.client_count).min(MAX_SHM_CLIENTS);
        &self.clients[..count]
    }

    #[inline]
    pub fn focused_title_str(&self) -> &str {
        let len = usize::from(self.focused_title_len).min(160);
        std::str::from_utf8(&self.focused_title[..len]).unwrap_or("")
    }

    #[inline]
    pub fn focused_app_id_str(&self) -> &str {
        let len = usize::from(self.focused_app_id_len).min(96);
        std::str::from_utf8(&self.focused_app_id[..len]).unwrap_or("")
    }

    pub fn set_focused_window(&mut self, id: u64, title: &str, app_id: &str) {
        self.focused_window_id = id;
        self.focused_title_len = copy_utf8_prefix(&mut self.focused_title, title) as u16;
        self.focused_app_id_len = copy_utf8_prefix(&mut self.focused_app_id, app_id) as u16;
    }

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

    pub fn is_compositor_alive(&self) -> bool {
        if self.compositor_pid == 0 {
            return false;
        }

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

pub struct SharedStateWriter {
    ptr: NonNull<SharedLayout>,
    path: PathBuf,
    _file: File,
    local: CompositorSnapshot,
    unlink_on_drop: bool,
}

unsafe impl Send for SharedStateWriter {}

pub struct SharedStateReader {
    ptr: NonNull<SharedLayout>,
    _file: File,
}

unsafe impl Send for SharedStateReader {}
unsafe impl Sync for SharedStateReader {}

impl SharedStateWriter {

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

    pub fn create_default() -> std::io::Result<Self> {
        let path = default_state_path().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "XDG_RUNTIME_DIR unset")
        })?;
        Self::create(path)
    }

    pub fn create_for_display(display: &str) -> std::io::Result<Self> {
        let path = state_path_for(display).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "XDG_RUNTIME_DIR unset or display invalid",
            )
        })?;
        Self::create(path)
    }

    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.unlink_on_drop = unlink;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[inline]
    pub fn current(&self) -> &CompositorSnapshot {
        &self.local
    }

    #[inline]
    pub fn update<F: FnOnce(&mut CompositorSnapshot)>(&mut self, f: F) {
        f(&mut self.local);
        self.publish();
    }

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

    #[inline]
    pub fn note_activity(&mut self, now_ns: u64) {
        self.local.activity_ns = now_ns;
        self.local.activity_rev = self.local.activity_rev.wrapping_add(1);
        self.publish();
    }

    pub fn set_kb_layout(&mut self, name: &str) {
        if self.local.kb_layout_str() == name {
            return;
        }
        self.local.set_kb_layout(name);
        self.publish();
    }

    pub fn set_gpu(&mut self, vendor: u32, device: u32, major: u32, minor: u32) {
        self.local.gpu_vendor = vendor;
        self.local.gpu_device = device;
        self.local.render_node_major = major;
        self.local.render_node_minor = minor;
        self.publish();
    }

    #[inline]
    pub fn bump_clients(&mut self) {
        self.local.client_rev = self.local.client_rev.wrapping_add(1);
        self.publish();
    }

    #[inline]
    pub fn set_workspace(&mut self, active_workspace: u32, output_count: u32) {
        self.local.active_workspace = active_workspace;
        self.local.output_count = output_count;
        self.local.workspace_rev = self.local.workspace_rev.wrapping_add(1);
        self.publish();
    }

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

    pub fn open_default() -> Option<Self> {
        let path = default_state_path()?;
        Self::open(path).ok()
    }

    pub fn open_for_display(display: &str) -> Option<Self> {
        let path = state_path_for(display)?;
        Self::open(path).ok()
    }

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

    #[inline]
    pub fn version(&self) -> u64 {
        unsafe { self.ptr.as_ref().seq.load(Ordering::Acquire) >> 1 }
    }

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

pub fn state_file_exists(path: &Path) -> bool {
    let Ok(cpath) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    unsafe { libc::stat(cpath.as_ptr(), stat.as_mut_ptr()) == 0 }
}

const CTL_MAGIC: [u8; 8] = *b"ATOMCTL2";

pub const CTL_ABI_VERSION: u32 = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShmCommand {

    pub kind: u16,

    pub flags: u16,

    pub _pad0: u32,

    pub arg0: u64,

    pub arg1: u64,

    pub rect: [i32; 4],

    pub text_len: u8,

    pub _pad1: [u8; 3],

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

    pub fn with_text(mut self, text: &str) -> Self {
        self.text_len = copy_utf8_prefix(&mut self.text, text) as u8;
        self
    }

    #[inline]
    pub fn text_str(&self) -> &str {
        let len = usize::from(self.text_len).min(MAX_CMD_TEXT_BYTES);
        std::str::from_utf8(&self.text[..len]).unwrap_or("")
    }

    pub fn view_tag(tag_id: u32) -> Self {
        Self {
            kind: shm_cmd_kind::VIEW_TAG,
            arg0: u64::from(tag_id),
            ..Self::default()
        }
    }

    pub fn toggle_tag(tag_id: u32) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_TAG,
            arg0: u64::from(tag_id),
            ..Self::default()
        }
    }

    pub fn focus_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::FOCUS_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn close_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::CLOSE_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn kill_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::KILL_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn anr_wait_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::ANR_WAIT_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn move_client_to_tag(client_id: u64, tag_id: u32) -> Self {
        Self {
            kind: shm_cmd_kind::MOVE_CLIENT_TO_TAG,
            arg0: client_id,
            arg1: u64::from(tag_id),
            ..Self::default()
        }
    }

    pub fn restore_client(client_id: u64, rect: Option<[i32; 4]>) -> Self {
        Self {
            kind: shm_cmd_kind::RESTORE_CLIENT,
            arg0: client_id,
            rect: rect.unwrap_or([0; 4]),
            ..Self::default()
        }
    }

    pub fn minimize_client(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::MINIMIZE_CLIENT,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn switch_kb_layout() -> Self {
        Self {
            kind: shm_cmd_kind::SWITCH_KB_LAYOUT,
            ..Self::default()
        }
    }

    pub fn reload_config() -> Self {
        Self {
            kind: shm_cmd_kind::RELOAD_CONFIG,
            ..Self::default()
        }
    }

    pub fn toggle_floating(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_FLOATING,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn toggle_fullscreen(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_FULLSCREEN,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn toggle_maximized(client_id: u64) -> Self {
        Self {
            kind: shm_cmd_kind::TOGGLE_MAXIMIZED,
            arg0: client_id,
            ..Self::default()
        }
    }

    pub fn genie_target_upsert(app_id: &str, rect: [i32; 4]) -> Self {
        Self {
            kind: shm_cmd_kind::GENIE_TARGET_UPSERT,
            rect,
            ..Self::default()
        }
        .with_text(app_id)
    }

    pub fn genie_targets_clear() -> Self {
        Self {
            kind: shm_cmd_kind::GENIE_TARGETS_CLEAR,
            ..Self::default()
        }
    }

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

pub struct ControlChannel {
    ptr: NonNull<ControlLayout>,
    path: PathBuf,
    _file: File,
    unlink_on_drop: bool,
}

unsafe impl Send for ControlChannel {}
unsafe impl Sync for ControlChannel {}

impl ControlChannel {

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

    pub fn create_fresh_default() -> Option<Self> {
        let path = default_control_path()?;
        Self::create_fresh(path).ok()
    }

    pub fn create_fresh_for_display(display: &str) -> Option<Self> {
        let path = control_path_for(display)?;
        Self::create_fresh(path).ok()
    }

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

    pub fn open_existing(path: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::try_open_rw(path.as_ref())
    }

    pub fn open_or_create_default() -> Option<Self> {
        let path = default_control_path()?;
        Self::open_or_create(path).ok()
    }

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

    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.unlink_on_drop = unlink;
    }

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

    #[inline]
    pub fn has_pending(&self) -> bool {
        unsafe {
            let layout = self.ptr.as_ref();
            let pos = layout.read_pos.load(Ordering::Relaxed);
            let slot = &layout.slots[(pos & CMD_RING_MASK) as usize];
            slot.seq.load(Ordering::Acquire) == pos.wrapping_add(1)
        }
    }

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

pub struct KeybindsSignal {
    inner: ControlChannel,
}

impl KeybindsSignal {

    pub fn open_or_create(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        Ok(Self {
            inner: ControlChannel::open_or_create(path)?,
        })
    }

    pub fn open_or_create_default() -> Option<Self> {
        ControlChannel::open_or_create_default().map(|inner| Self { inner })
    }

    pub fn set_unlink_on_drop(&mut self, unlink: bool) {
        self.inner.set_unlink_on_drop(unlink);
    }

    #[inline]
    pub fn bump(&self) -> u64 {
        self.inner.bump_keybinds()
    }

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
