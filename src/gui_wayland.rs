//! A nested Linux Wayland display for one hosted SHM application.
//!
//! The caller owns dispatch and child supervision. This transport grants no Vivid
//! authority. The backend supports bounded xdg toplevels, subsurfaces and popups,
//! keyboard/pointer input and CPU copies. Clipboard globals are opt-in through
//! [`WaylandHost::with_clipboard`]. DMA-BUF is not advertised.

// Rust guideline compliant 2026-10-07
mod clipboard;
mod cursor;
mod damage;
mod direct;
mod dispatch;
mod dmabuf;
mod foreign_drag;
mod popups;
mod readback;
mod resources;
mod scale;
mod scene;
mod shapes;
mod state;
mod text;
mod toplevels;
mod viewport;
#[doc(inline)]
pub use cursor::{CursorImage, CursorSurface, MAX_CURSOR_DIMENSION, MAX_CURSOR_HOTSPOT};
#[doc(inline)]
pub use damage::FrameDamage;
#[doc(inline)]
pub use dispatch::DispatchControl;
#[doc(inline)]
pub use foreign_drag::{ForeignDrag, MAX_DRAG_BYTES, MAX_DRAG_TYPES};
#[doc(inline)]
pub use readback::ReadbackStats;
#[doc(inline)]
pub use resources::ResourceUsage;
#[doc(inline)]
pub use scale::{MAX_OUTPUT_SCALE, SCALE_DENOMINATOR};
#[doc(inline)]
pub use text::{MAX_IME_BYTES, TextContext, TextEdit, TextInputState, TextTarget};

use smithay::{
    backend::input::{Axis, ButtonState, KeyState},
    input::{
        keyboard::{FilterResult, Layout},
        pointer::{AxisFrame, ButtonEvent, MotionEvent},
    },
    reexports::wayland_server::{
        Display, ListeningSocket, Resource as _, backend::DisconnectReason,
    },
    utils::SERIAL_COUNTER,
};
use std::{
    collections::BTreeSet,
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Largest supported client buffer extent on either axis.
pub const MAX_DIMENSION: u32 = 2048;
/// Maximum mapped size of one native SHM pool, including unused storage.
pub const MAX_SHM_POOL_BYTES: usize = 64 * 1024 * 1024;
/// Maximum mapped SHM storage shared by all clients of one hosted display.
pub const MAX_SHM_BYTES: usize = 128 * 1024 * 1024;
/// Maximum live SHM backing pools, including pools retained by buffers.
// Allows two backing pools for each of the supported 32 surfaces.
pub const MAX_SHM_POOLS: usize = 64;
/// Maximum retained SHM buffer descriptors per hosted display.
pub const MAX_SHM_BUFFERS: usize = 256;
/// Maximum retained protocol-ID slots per native connection, including retired IDs.
pub const MAX_PROTOCOL_OBJECT_SLOTS: usize = 2048;
/// Maximum descriptors in each incoming/outgoing transport queue per connection.
// Allows several ancillary batches while bounding unused descriptors across reads.
pub const MAX_BUFFERED_DESCRIPTORS: usize = 64;
/// Sustained request rate per connection and protected root group.
pub const REQUESTS_PER_SECOND: u32 = 16_384;
/// Maximum immediate request burst per connection and protected root group.
pub const REQUEST_BURST: u32 = 32_768;
/// Sustained declared wire-byte rate per connection and protected root group.
pub const REQUEST_BYTES_PER_SECOND: u32 = 2 * 1024 * 1024;
/// Maximum immediate declared wire-byte burst per connection and root group.
pub const REQUEST_BYTE_BURST: u32 = 4 * 1024 * 1024;
/// Maximum add/subtract operations retained by a native region before assignment.
pub const MAX_REGION_OPERATIONS: usize = 64;
/// Maximum damage rectangles across a surface's pending, cached and current frontend state.
pub const MAX_DAMAGE_RECTANGLES: usize = 256;
/// Maximum callbacks across a surface's pending, cached and current frontend state.
pub const MAX_PENDING_CALLBACKS: usize = 64;
/// Maximum queued snapshots per surface and cached frontend state type.
pub const MAX_CACHED_SURFACE_STATES: usize = 64;
// The server accepts one app and bounded helper connections, not a public seat.
const MAX_CLIENTS: usize = 8;

/// An opaque root and geometry identity issued by one display.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    host: [u8; 16],
    root: u64,
    geometry: u64,
}

/// Owned packed RGBA pixels awaiting the host's presentation acknowledgement.
#[derive(Clone)]
pub struct Frame {
    damage: FrameDamage,
    base: Option<(Target, u64)>,
    /// Cursor snapshot to paint with this delivery, scoped to `target`.
    pub cursor: CursorImage,
    /// Monotonic delivery identity, local to this display.
    pub id: u64,
    /// Original input target; never retag input for a replacement root.
    pub target: Target,
    /// Physical width in pixels.
    pub width: u32,
    /// Physical height in pixels.
    pub height: u32,
    /// Surface-local aspect and dimensions for painting and pointer coordinates.
    pub logical_size: [u32; 2],
    /// Packed premultiplied RGBA pixels.
    ///
    /// When [`Frame::direct`] is set these are zeros and must not be shown.
    pub rgba: Arc<[u8]>,
    /// The root's client DMA-BUF, when direct presentation is enabled and the
    /// root is the only surface, mapped one-to-one. Damage is then full.
    ///
    /// Render it by copying it on the GPU, then drop every reference once that
    /// copy has retired. The host releases the client's buffer only after a newer
    /// commit replaced it and no delivery references it any longer.
    pub direct: Option<Arc<vivid_gpu_share::dmabuf::client::OwnedClientBuffer>>,
}
impl Frame {
    /// Returns physical RGBA damage relative to an exact previous delivery.
    ///
    /// Pass the target and ID of the pixels actually retained by the renderer.
    /// A different display, root, geometry or skipped delivery requires a full upload.
    pub fn damage_since(&self, target: Target, id: u64) -> FrameDamage {
        if target == self.target && id == self.id {
            FrameDamage::Unchanged
        } else if target == self.target && self.base == Some((target, id)) {
            self.damage
        } else {
            FrameDamage::Full
        }
    }
}
impl fmt::Debug for Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("id", &self.id)
            .field("target", &self.target)
            .field("size", &[self.width, self.height])
            .field("logical_size", &self.logical_size)
            .finish_non_exhaustive()
    }
}

/// Physical input in the current surface's local coordinates.
#[derive(Clone, Copy, Debug)]
pub enum Input {
    /// Linux evdev key code, without the XKB offset of eight.
    Key { code: u32, pressed: bool },
    /// Absolute surface-local pointer location.
    Motion { x: f64, y: f64 },
    /// Leaves the painted canvas without changing keyboard focus.
    Leave,
    /// Linux BTN_LEFT through BTN_EXTRA.
    Button { code: u32, pressed: bool },
    /// Pixel-like horizontal and vertical scroll distances.
    Axis { horizontal: f64, vertical: f64 },
    /// Dismisses native popups after a click in the pane's letterbox space.
    DismissPopups,
}

/// A private nested display with explicit dispatch and presentation.
pub struct WaylandHost {
    display: Display<state::State>,
    listener: ListeningSocket,
    directory: tempfile::TempDir,
    socket: PathBuf,
    state: state::State,
    clients: Vec<dispatch::Connection>,
    root_budget: Arc<wayland_backend::server::RequestBudget>,
    helper_budget: Arc<wayland_backend::server::RequestBudget>,
    watchdog: dispatch::Watchdog,
    next_client: usize,
    keys: BTreeSet<u32>,
    buttons: BTreeSet<u32>,
    active: bool,
    key_repeat: (i32, i32),
    keymap: Option<Arc<str>>,
    presented: Option<Target>,
    pending: Option<(
        u64,
        Target,
        Vec<smithay::reexports::wayland_server::protocol::wl_callback::WlCallback>,
    )>,
    last_delivery: Option<(Target, u64)>,
    origin: Instant,
    drag_read: Option<foreign_drag::Read>,
}

impl fmt::Debug for WaylandHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaylandHost")
            .field("active", &self.active)
            .field("clients", &self.clients.len())
            .finish_non_exhaustive()
    }
}

impl WaylandHost {
    /// Returns completed importer work without resetting diagnostic counters.
    pub fn readback_stats(&self) -> ReadbackStats {
        self.state.readback_stats
    }
    /// Returns a cancellation handle scoped to this display lifetime.
    pub fn dispatch_control(&self) -> DispatchControl {
        self.watchdog.control()
    }
    fn cancelled(&self) -> bool {
        self.watchdog.is_cancelled()
    }
    /// Returns the current presented editor's bounded native IME metadata.
    pub fn text_input(&self) -> Option<TextInputState> {
        let target = self.state.target()?;
        (self.active && !self.cancelled() && self.presented == Some(target)).then_some(())?;
        self.state
            .text_input
            .snapshot(target, &self.state.scene, self.state.logical_size)
    }
    /// Delivers one atomic text edit to its original focused editor.
    ///
    /// Returns false when focus, editor or presented mapping authority is stale.
    ///
    /// # Errors
    /// Returns an error for excess text, invalid UTF-8 ranges or unsupported replacement.
    pub fn text_edit(&mut self, target: TextTarget, edit: TextEdit) -> io::Result<bool> {
        if !self.active
            || self.cancelled()
            || self.presented != Some(target.root)
            || self.state.target() != Some(target.root)
        {
            return Ok(false);
        }
        self.state.text_input.edit(target, edit)
    }
    /// Creates a display with scoped UTF-8 clipboard and optional primary selection.
    ///
    /// The platform owner must activate, service and revoke the supplied channel.
    /// Native transfers never block dispatch and require current presentation/focus.
    ///
    /// # Errors
    /// Returns an error for invalid size or unavailable native display resources.
    pub fn with_clipboard(
        width: u32,
        height: u32,
        client: crate::gui_host::clipboard::Client,
    ) -> io::Result<Self> {
        let mut host = Self::new(width, height)?;
        host.state.install_clipboard(&host.display.handle(), client);
        Ok(host)
    }
    /// Creates an owner-only display without changing process environment.
    ///
    /// # Errors
    /// Returns an error for invalid size, unavailable XKB/Pixman, socket/thread
    /// setup, or a system server backend without isolated client dispatch.
    pub fn new(width: u32, height: u32) -> io::Result<Self> {
        extent(width, height)?;
        // The system backend dispatches every client even through the single-
        // client API. Refuse it before a watchdog could target the wrong owner.
        if std::any::TypeId::of::<wayland_backend::server::Backend<state::State>>()
            != std::any::TypeId::of::<wayland_backend::rs::server::Backend<state::State>>()
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "nested Wayland requires the Rust server backend",
            ));
        }
        let directory = tempfile::Builder::new()
            .prefix("vivid-wayland-")
            .tempdir()?;
        let socket = directory.path().join("wayland-0");
        let listener = ListeningSocket::bind_absolute(socket.clone()).map_err(io::Error::other)?;
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let display = Display::new().map_err(io::Error::other)?;
        let state = state::State::new(&display.handle(), width, height)?;
        let origin = state.origin;
        Ok(Self {
            display,
            listener,
            directory,
            socket,
            state,
            clients: vec![],
            root_budget: Arc::new(wayland_backend::server::RequestBudget::new(
                state::request_limits(false),
            )),
            helper_budget: Arc::new(wayland_backend::server::RequestBudget::new(
                state::request_limits(true),
            )),
            watchdog: dispatch::Watchdog::new()?,
            next_client: 0,
            keys: BTreeSet::new(),
            buttons: BTreeSet::new(),
            active: false,
            key_repeat: state::KEY_REPEAT,
            keymap: None,
            presented: None,
            pending: None,
            last_delivery: None,
            origin,
            drag_read: None,
        })
    }

    /// Advertises `zwp_linux_dmabuf_v1` backed by a dedicated Vulkan import device.
    ///
    /// Selects the adapter whose DRM render node (`dev_t`) is `render_node`, or the
    /// first adapter exposing one. Only single-plane RGBA8 formats and modifiers
    /// that device can import for transfer are advertised. Call before launching
    /// the client. Returns the render node advertised as the main device.
    ///
    /// # Errors
    /// Returns `Unsupported` when no adapter can import client DMA-BUFs. The
    /// display then keeps serving SHM clients only.
    pub fn enable_dmabuf(&mut self, render_node: Option<u64>) -> io::Result<u64> {
        if let Some(dmabufs) = &self.state.dmabufs {
            return Ok(dmabufs.render_node());
        }
        let dmabufs = dmabuf::Dmabufs::open(&self.display.handle(), render_node)?;
        let node = dmabufs.render_node();
        self.state.dmabufs = Some(dmabufs);
        Ok(node)
    }

    /// Presents a lone DMA-BUF root through [`Frame::direct`] instead of host pixels.
    ///
    /// Requires [`Self::enable_dmabuf`]. Disabling reads any held buffer back
    /// into the ordinary poster first and retires an unacknowledged delivery,
    /// answering its frame callbacks. Returns whether direct presentation is on.
    ///
    /// # Errors
    /// Returns the readback failure when disabling cannot read the held buffer.
    pub fn set_direct_presentation(&mut self, enabled: bool) -> io::Result<bool> {
        let enabled = enabled && self.state.dmabufs.is_some();
        if !enabled && self.state.direct.enabled {
            self.state.materialize_direct()?;
            // An embedder that could not render a direct delivery never
            // acknowledges it. Retire it so the read-back poster follows at once.
            if let Some((_, _, callbacks)) = self.pending.take() {
                let time = self.origin.elapsed().as_millis() as u32;
                for callback in callbacks {
                    callback.done(time);
                }
            }
        }
        self.state.direct.enabled = enabled;
        self.state.dirty = true;
        Ok(enabled)
    }

    /// Simulates loss of the DMA-BUF import device for recovery tests.
    ///
    /// The next DMA-BUF commit reopens the device and re-imports its buffer.
    #[cfg(feature = "gpu-share-testing")]
    pub fn simulate_dmabuf_device_loss(&mut self) -> bool {
        match &mut self.state.dmabufs {
            Some(dmabufs) => {
                dmabufs.simulate_device_loss();
                true
            }
            None => false,
        }
    }

    /// Returns the absolute socket path for the child's `WAYLAND_DISPLAY`.
    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    /// Returns the private directory for the child's `XDG_RUNTIME_DIR`.
    pub fn runtime_directory(&self) -> &Path {
        self.directory.path()
    }

    /// Returns a current input snapshot only after presentation and activation.
    pub fn input_target(&self) -> Option<(Target, [u32; 2])> {
        let target = self.state.target()?;
        (self.active && !self.cancelled() && self.presented == Some(target))
            .then_some((target, self.state.logical_size))
    }

    /// Reports whether the current root owns client pixels, independently of focus.
    pub fn is_mapped(&self) -> bool {
        self.state.mapped
    }

    /// Reports a protocol failure by a client that owned the current root.
    ///
    /// The failure remains recorded after root destruction or replacement.
    /// Helper-only failures do not set it. Supervisors can distinguish protocol
    /// rejection from a clean child exit and retire this host lifetime.
    pub fn root_failed(&self) -> bool {
        self.state.root_failed()
    }

    /// Dispatches available clients and returns at most one owned frame.
    ///
    /// Until that frame is acknowledged, newer client pixels replace one retained
    /// snapshot. Hidden views must keep dispatching but withhold acknowledgements.
    ///
    /// # Errors
    /// Returns an error for display I/O, rendering failure, exhausted identities,
    /// root dispatch timeout, or permanent cancellation (`Interrupted`).
    pub fn dispatch(&mut self) -> io::Result<Option<Frame>> {
        self.dispatch_frame(true)
    }

    /// Dispatches native protocol events while deferring presentation.
    ///
    /// Use during optional model startup. The latest window tree remains
    /// available for a subsequent `dispatch`, including its frame callbacks.
    ///
    /// # Errors
    /// Reports the same native display and cancellation failures as `dispatch`.
    pub fn dispatch_without_frame(&mut self) -> io::Result<()> {
        self.dispatch_frame(false).map(|_| ())
    }

    fn dispatch_frame(&mut self, deliver: bool) -> io::Result<Option<Frame>> {
        if self.cancelled() {
            self.revoke();
            self.presented = None;
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "native dispatch cancelled",
            ));
        }
        // A host-generated protocol error can retire an idle connection. Run
        // backend destructors before removing its last tracked dispatch handle.
        for connection in &self.clients {
            if connection
                .client
                .get_data::<state::ClientState>()
                .is_some_and(|data| data.closed.load(std::sync::atomic::Ordering::Acquire))
            {
                let _ = self
                    .display
                    .backend()
                    .dispatch_single_client(&mut self.state, connection.client.id());
            }
        }
        self.clients.retain(|connection| {
            connection
                .client
                .get_data::<state::ClientState>()
                .is_some_and(|data| !data.closed.load(std::sync::atomic::Ordering::Acquire))
        });
        for _ in 0..MAX_CLIENTS {
            let Some(stream) = self.listener.accept()? else {
                break;
            };
            if self.clients.len() >= MAX_CLIENTS {
                continue;
            }
            let socket = Arc::new(stream.try_clone()?);
            let client = self
                .display
                .handle()
                .insert_client(
                    stream,
                    Arc::new(state::ClientState::with_budgets(
                        self.root_budget.clone(),
                        self.helper_budget.clone(),
                    )),
                )
                .map_err(io::Error::other)?;
            self.clients.push(dispatch::Connection { client, socket });
        }
        let count = self.clients.len();
        let first = self.next_client;
        let root = self
            .state
            .root
            .as_ref()
            .and_then(|root| root.wl_surface().client());
        let priority = root.as_ref().and_then(|root| {
            self.clients
                .iter()
                .position(|connection| connection.client.id() == root.id())
        });
        let order = priority.into_iter().chain(
            (0..count)
                .map(|offset| (first + offset) % count)
                .filter(|index| Some(*index) != priority),
        );
        let started = Instant::now();
        for index in order {
            let connection = &self.clients[index];
            if !connection.ready()? {
                continue;
            }
            let root = self
                .state
                .root
                .as_ref()
                .and_then(|root| root.wl_surface().client())
                .is_some_and(|client| client.id() == connection.client.id());
            let guard = self.watchdog.arm(connection.socket.clone())?;
            // Per-client errors already disconnect/clean that client's resources.
            // Do not turn an unrelated helper's EOF into failure of the root.
            let _ = self
                .display
                .backend()
                .dispatch_single_client(&mut self.state, connection.client.id());
            let expired = guard.finish();
            if self.cancelled() {
                self.state.refresh();
                self.revoke();
                self.presented = None;
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "native dispatch cancelled",
                ));
            }
            if expired && root {
                self.state.refresh();
                self.revoke();
                self.presented = None;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "native root exceeded its dispatch budget",
                ));
            }
            self.next_client = (index + 1) % count;
            // Preserve a turn for input/supervision rather than draining every
            // ready helper after one of them has consumed a complete quantum.
            if started.elapsed() >= dispatch::MAX_DISPATCH_TIME {
                break;
            }
        }
        if self.cancelled() {
            self.revoke();
            self.presented = None;
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "native dispatch cancelled",
            ));
        }
        self.state.clear_blockers(
            &self.display.handle(),
            self.clients.iter().map(|c| &c.client),
        );
        self.state.direct.poll();
        self.state.foreign.poll();
        self.state.refresh();
        self.state.check_window_gesture();
        self.display.flush_clients().map_err(io::Error::other)?;
        if self
            .presented
            .is_some_and(|target| Some(target) != self.state.target())
        {
            self.revoke();
            self.presented = None;
        }
        if let Some(error) = self.state.error.take() {
            return Err(io::Error::other(error));
        }
        self.state.poll_clipboard();
        // An unmap or replacement root retires its callbacks. A resize keeps
        // the same mapped root and must preserve its outstanding frame clock.
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| !self.state.mapped || self.state.root_serial != pending.1.root)
        {
            self.pending = None;
        }
        if !deliver || self.pending.is_some() {
            return Ok(None);
        }
        let Some(mut frame) = self.state.frame.take() else {
            return Ok(None);
        };
        frame.base = self.last_delivery;
        frame.id = self
            .last_delivery
            .map_or(0, |(_, id)| id)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Wayland frame identity exhausted"))?;
        self.last_delivery = Some((frame.target, frame.id));
        let pointer = self.state.seat.get_pointer().expect("pointer");
        let cursor_visible = self.active
            && self.presented == Some(frame.target)
            && (pointer.current_focus().is_some() || self.state.cursor.dragging_icon());
        frame.cursor = if cursor_visible {
            self.state.cursor.snapshot(&self.state.scene)
        } else {
            CursorImage::Default
        };
        let cursor_surface = matches!(frame.cursor, CursorImage::Surface(_));
        self.pending = Some((
            frame.id,
            frame.target,
            self.state.take_callbacks(cursor_surface),
        ));
        Ok(Some(frame))
    }

    /// Acknowledges pixels after the embedding host actually rendered them.
    ///
    /// Returns false for old deliveries, geometry changes, and foreign roots.
    /// A matching delivery still releases its frame callbacks after resize;
    /// that acknowledgement never enables input for the retired geometry.
    pub fn presented(&mut self, id: u64, target: Target) -> bool {
        if !self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.0 == id && pending.1 == target)
        {
            return false;
        }
        let (_, _, callbacks) = self.pending.take().expect("checked pending frame");
        let time = self.origin.elapsed().as_millis() as u32;
        for callback in callbacks {
            callback.done(time);
        }
        if self.state.target() != Some(target) || self.cancelled() {
            return false;
        }
        self.presented = Some(target);
        self.sync_focus();
        true
    }

    /// Revokes held input before changing activation.
    pub fn set_active(&mut self, active: bool) {
        let active = active && !self.cancelled();
        if self.active != active {
            if !active {
                self.state.cancel_window_gesture();
                self.state.dismiss_popups();
            }
            // An inactive display holds no other input, and dropping desktop files on a
            // window activates it. Gaining input must not withdraw that drag.
            if !(active && self.state.foreign.held()) {
                self.revoke();
            }
            self.active = active;
            self.sync_focus();
        }
    }

    /// Tells clients how to repeat a held key.
    ///
    /// Clients generate repeats themselves: the first after `delay`, then one every
    /// `interval`. Zero for either disables repeat. Displays start at 600 ms and 40 ms.
    pub fn set_key_repeat(&mut self, delay: Duration, interval: Duration) {
        let disabled = delay.is_zero() || interval.is_zero();
        let rate = if disabled {
            0
        } else {
            (1_f64 / interval.as_secs_f64()).round().clamp(1., 1000.) as i32
        };
        let delay = i32::try_from(delay.as_millis()).unwrap_or(i32::MAX);
        if self.key_repeat != (rate, delay) {
            self.key_repeat = (rate, delay);
            let keyboard = self.state.seat.get_keyboard().expect("keyboard");
            keyboard.change_repeat_info(rate, delay);
        }
    }

    /// Uses the desktop's keymap, in XKB text form, or the default one for `None`.
    ///
    /// Key codes then mean what they do on the desktop. Clients receive a changed
    /// keymap before the next key.
    ///
    /// # Errors
    /// Returns an error for text that isn't a valid keymap. The old keymap stays in use,
    /// and the same text isn't tried again.
    pub fn set_keymap(&mut self, keymap: Option<&Arc<str>>) -> io::Result<()> {
        if self.keymap.as_ref() == keymap {
            return Ok(());
        }
        self.keymap = keymap.cloned();
        let keyboard = self.state.seat.get_keyboard().expect("keyboard");
        match keymap {
            Some(text) => keyboard.set_keymap_from_string(&mut self.state, text.to_string()),
            None => keyboard.set_xkb_config(&mut self.state, Default::default()),
        }
        .map_err(|_| invalid("unusable XKB keymap"))
    }

    /// Adopts the desktop keyboard's modifiers, locks and layout for the next key.
    ///
    /// Losing activation clears held and latched modifiers but keeps the locks.
    pub fn set_xkb_state(&mut self, state: gpui::XkbState) {
        let keyboard = self.state.seat.get_keyboard().expect("keyboard");
        keyboard.with_xkb_state(&mut self.state, |mut xkb| {
            let layout = Layout(state.layout);
            xkb.set_state(state.depressed, state.latched, state.locked, layout);
        });
    }

    /// Requests a new tiled size and invalidates old presentation/input.
    ///
    /// # Errors
    /// Returns an error for invalid size or exhausted geometry identities.
    pub fn resize(&mut self, width: u32, height: u32) -> io::Result<()> {
        self.resize_with_scale(width, height, self.state.scales.units)
    }

    /// Changes tiled geometry and output scale as one validated transition.
    ///
    /// `scale_120` uses 120 units per scale one, from one through four. Logical
    /// dimensions must leave room for rounded-up integer client buffers within
    /// [`MAX_DIMENSION`]. A scale change requires fresh configure/presentation
    /// before input, even when logical dimensions stay unchanged.
    ///
    /// # Errors
    /// Returns an error for invalid geometry/scale or exhausted geometry identities.
    /// Invalid requests leave the existing presentation and input intact.
    pub fn resize_with_scale(&mut self, width: u32, height: u32, scale_120: u32) -> io::Result<()> {
        scale::physical(width, height, scale_120)?;
        if self.state.size == [width, height] && self.state.scales.units == scale_120 {
            return Ok(());
        }
        self.state.cancel_window_gesture();
        self.state.dismiss_popups();
        self.revoke();
        self.presented = None;
        self.state.resize(width, height, scale_120)
    }

    /// Delivers a transition only to its original presented and active root.
    ///
    /// # Errors
    /// Returns an error for malformed key codes, geometry, or scroll magnitude.
    pub fn input(&mut self, target: Target, event: Input) -> io::Result<bool> {
        // A drag carried in from another display moves and drops without focus.
        let carried = self.state.foreign.active()
            && matches!(
                event,
                Input::Motion { .. }
                    | Input::Button {
                        code: 0x110,
                        pressed: false
                    }
            );
        if (!self.active && !carried) || self.cancelled() {
            return Ok(false);
        }
        let current = self.presented == Some(target) && self.state.target() == Some(target);
        if let Some(admitted) = self.state.window_gesture_input(target, current, event)? {
            if admitted
                && let Input::Button {
                    code,
                    pressed: false,
                } = event
                && self.buttons.remove(&code)
            {
                self.button(code, false, self.origin.elapsed().as_millis() as u32);
            }
            if admitted && matches!(event, Input::Leave | Input::DismissPopups) {
                let time = self.origin.elapsed().as_millis() as u32;
                for code in std::mem::take(&mut self.buttons) {
                    self.button(code, false, time);
                }
            }
            return Ok(admitted);
        }
        if !current {
            return Ok(false);
        }
        let time = self.origin.elapsed().as_millis() as u32;
        match event {
            Input::DismissPopups => {
                if self.state.dismiss_popups() {
                    self.state.refresh();
                    self.revoke();
                    self.presented = None;
                }
            }
            Input::Leave => {
                let pointer = self.state.seat.get_pointer().expect("pointer");
                pointer.motion(
                    &mut self.state,
                    None,
                    &MotionEvent {
                        location: (0., 0.).into(),
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );
                pointer.frame(&mut self.state);
            }
            Input::Key { code, pressed } => {
                if code > 255 {
                    return Err(invalid("unsupported evdev key"));
                }
                if if pressed {
                    !self.keys.insert(code)
                } else {
                    !self.keys.remove(&code)
                } {
                    return Ok(false);
                }
                self.key(code, pressed, time);
            }
            Input::Motion { x, y } => {
                let size = self.state.logical_size;
                if !x.is_finite()
                    || !y.is_finite()
                    || x < 0.
                    || y < 0.
                    || x >= f64::from(size[0])
                    || y >= f64::from(size[1])
                {
                    return Err(invalid("pointer outside Wayland surface"));
                }
                let pointer = self.state.seat.get_pointer().expect("pointer");
                let focus = self
                    .state
                    .hit(x, y)
                    .map(|(surface, origin)| (surface, origin.into()));
                pointer.motion(
                    &mut self.state,
                    focus,
                    &MotionEvent {
                        location: (x, y).into(),
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );
                pointer.frame(&mut self.state);
            }
            Input::Button { code, pressed } => {
                if !(0x110..=0x114).contains(&code) {
                    return Err(invalid("unsupported pointer button"));
                }
                if pressed
                    && self
                        .state
                        .seat
                        .get_pointer()
                        .expect("pointer")
                        .current_focus()
                        .is_none()
                    && self.state.popups.has_grabs()
                {
                    self.state.dismiss_popups();
                    self.state.refresh();
                    self.revoke();
                    self.presented = None;
                    return Ok(false);
                }
                if if pressed {
                    !self.buttons.insert(code)
                } else {
                    !self.buttons.remove(&code)
                } {
                    return Ok(false);
                }
                if pressed
                    && let Some(focus) = self
                        .state
                        .seat
                        .get_pointer()
                        .expect("pointer")
                        .current_focus()
                    && let Some(window) = self.state.clicked_window(&focus)
                {
                    for key in std::mem::take(&mut self.keys) {
                        self.key(key, false, time);
                    }
                    self.state.popups.clear_proofs();
                    self.state.windows.activate(window);
                    self.sync_focus();
                }
                self.button(code, pressed, time);
            }
            Input::Axis {
                horizontal,
                vertical,
            } => {
                if !horizontal.is_finite()
                    || !vertical.is_finite()
                    || horizontal.abs() > 10_000.
                    || vertical.abs() > 10_000.
                {
                    return Err(invalid("invalid Wayland scroll"));
                }
                let pointer = self.state.seat.get_pointer().expect("pointer");
                pointer.axis(
                    &mut self.state,
                    AxisFrame::new(time)
                        .value(Axis::Horizontal, horizontal)
                        .value(Axis::Vertical, vertical),
                );
                pointer.frame(&mut self.state);
            }
        }
        Ok(true)
    }

    fn key(&mut self, code: u32, pressed: bool, time: u32) {
        let keyboard = self.state.seat.get_keyboard().expect("keyboard");
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(clipboard) = &mut self.state.clipboard {
            clipboard.note_serial(serial);
        }
        if pressed {
            self.state
                .popups
                .note_press(serial, self.state.root_serial, keyboard.current_focus());
        }
        keyboard.input::<(), _>(
            &mut self.state,
            (code + 8).into(),
            if pressed {
                KeyState::Pressed
            } else {
                KeyState::Released
            },
            serial,
            time,
            |_, _, _| FilterResult::Forward,
        );
    }
    fn button(&mut self, code: u32, pressed: bool, time: u32) {
        let pointer = self.state.seat.get_pointer().expect("pointer");
        let serial = SERIAL_COUNTER.next_serial();
        if let Some(clipboard) = &mut self.state.clipboard {
            clipboard.note_serial(serial);
        }
        if pressed {
            self.state
                .popups
                .note_press(serial, self.state.root_serial, pointer.current_focus());
        }
        if pressed && self.buttons.len() == 1 {
            self.state.windows.press = self.presented.map(|target| (serial, target, time));
        } else if self.buttons.is_empty() {
            self.state.windows.press = None;
        }
        pointer.button(
            &mut self.state,
            &ButtonEvent {
                button: code,
                state: if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                },
                serial,
                time,
            },
        );
        pointer.frame(&mut self.state);
    }
    fn revoke(&mut self) {
        // Losing input withdraws a carried drag instead of dropping it. After a drop
        // the client may still read, within the receivers' own deadline.
        if self.state.foreign.held() {
            self.cancel_foreign_drag();
        }
        self.state.windows.press = None;
        let time = self.origin.elapsed().as_millis() as u32;
        let pointer = self.state.seat.get_pointer().expect("pointer");
        if !self.buttons.is_empty() {
            // Wayland has no cancelled-button event. Move a captured gesture
            // outside the root before balancing it, so default release-based
            // widgets do not activate merely because the pane lost focus.
            pointer.motion(
                &mut self.state,
                None,
                &MotionEvent {
                    location: (-1., -1.).into(),
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
        }
        for code in std::mem::take(&mut self.buttons) {
            self.button(code, false, time);
        }
        for code in std::mem::take(&mut self.keys) {
            self.key(code, false, time);
        }
        let keyboard = self.state.seat.get_keyboard().expect("keyboard");
        let locks = keyboard.modifier_state().serialized;
        self.set_xkb_state(gpui::XkbState {
            locked: locks.locked,
            layout: locks.layout_effective,
            ..Default::default()
        });
        keyboard.set_focus(&mut self.state, None, SERIAL_COUNTER.next_serial());
        let pointer = self.state.seat.get_pointer().expect("pointer");
        pointer.unset_grab(&mut self.state, SERIAL_COUNTER.next_serial(), time);
        pointer.motion(
            &mut self.state,
            None,
            &MotionEvent {
                location: (0., 0.).into(),
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(&mut self.state);
    }
    fn sync_focus(&mut self) {
        let focus = (self.active
            && !self.cancelled()
            && self.presented.is_some()
            && self.presented == self.state.target())
        .then(|| self.state.keyboard_focus())
        .flatten();
        let keyboard = self.state.seat.get_keyboard().expect("keyboard");
        let entered = focus.is_some() && keyboard.current_focus() != focus;
        let serial = SERIAL_COUNTER.next_serial();
        self.state.sync_window_states(focus.is_some());
        keyboard.set_focus(&mut self.state, focus, serial);
        if entered && let Some(clipboard) = &mut self.state.clipboard {
            clipboard.note_serial(serial);
        }
    }
}

impl Drop for WaylandHost {
    fn drop(&mut self) {
        self.revoke();
        for connection in &self.clients {
            let _ = connection.socket.shutdown(std::net::Shutdown::Both);
            self.display
                .handle()
                .backend_handle()
                .kill_client(connection.client.id(), DisconnectReason::ConnectionClosed);
        }
        let _ = self.display.flush_clients();
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn extent(width: u32, height: u32) -> io::Result<()> {
    if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
        return Err(invalid("Wayland extent exceeds bounds"));
    }
    Ok(())
}
