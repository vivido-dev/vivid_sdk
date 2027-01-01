//! Native drags that continue from one display into another.
//!
//! The embedder carries a client drag across displays. The source display reads
//! one offered type with clipboard-like bounds. The target display presents a
//! host drag offering the same types and writes those bytes to the descriptors
//! its client supplies. Transfers are copies: the source sees its drag cancelled,
//! so no source deletes data because of a drop on another display.

// Rust guideline compliant 2026-10-07
use super::*;
use smithay::{
    input::{
        Seat,
        pointer::{GrabStartData, MotionEvent},
    },
    reexports::wayland_server::{
        Resource as _,
        protocol::{wl_data_device_manager::DndAction, wl_data_source::WlDataSource},
    },
    utils::SERIAL_COUNTER,
    wayland::selection::data_device::{
        ServerDndGrabHandler, SourceMetadata, start_dnd, with_source_metadata,
    },
};
use std::{
    fs::File,
    io::{Read as _, Write as _},
    os::{fd::OwnedFd, unix::net::UnixStream},
    time::Duration,
};

/// Largest payload carried between displays.
pub const MAX_DRAG_BYTES: usize = 1024 * 1024;
/// Most MIME types a carried drag offers.
pub const MAX_DRAG_TYPES: usize = 16;
const MAX_TYPE_BYTES: usize = 256;
const MAX_RECEIVERS: usize = 4;
const FILE_MIME: &str = "text/uri-list";
/// Keys for files held by the desktop portal of the source's session bus.
const PORTAL_MIMES: [&str; 2] = [
    "application/vnd.portal.filetransfer",
    "application/vnd.portal.files",
];
const IO_BUDGET: usize = 16 * 1024;
const TIMEOUT: Duration = Duration::from_secs(1);
/// Linux BTN_LEFT, the button that carries a drag between displays.
const BUTTON: u32 = 0x110;

/// Receiving state of a drag carried into this display.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ForeignDrag {
    /// The type the client accepted at the pointer, if any.
    ///
    /// Clients may still request any other offered type. GTK names the first one.
    pub accepted: Option<String>,
    /// The type a receiver is waiting for, while no supplied bytes are being written.
    pub wanted: Option<String>,
    /// Whether the client accepted the drop.
    pub dropped: bool,
    /// Whether the client finished or the drag was cancelled.
    pub ended: bool,
}

/// Bounded read of one type from this display's client drag source.
pub(super) struct Read {
    reader: UnixStream,
    bytes: Vec<u8>,
    deadline: Instant,
}

impl Read {
    fn poll(&mut self) -> Option<io::Result<Vec<u8>>> {
        let mut chunk = [0; IO_BUDGET];
        match self.reader.read(&mut chunk) {
            Ok(0) => Some(Ok(std::mem::take(&mut self.bytes))),
            Ok(count) if self.bytes.len() + count > MAX_DRAG_BYTES => {
                Some(Err(invalid("dragged data exceeds hosted bounds")))
            }
            Ok(count) => {
                self.bytes.extend_from_slice(&chunk[..count]);
                None
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                (Instant::now() >= self.deadline).then(|| Err(io::ErrorKind::TimedOut.into()))
            }
            Err(error) => Some(Err(error)),
        }
    }
}

struct Writer {
    mime: String,
    file: File,
    offset: usize,
    deadline: Instant,
}

/// A drag carried into this display.
#[derive(Default)]
pub(super) struct Foreign {
    active: bool,
    state: ForeignDrag,
    mime_types: Vec<String>,
    payload: Option<(String, Arc<[u8]>)>,
    writers: Vec<Writer>,
}

impl Foreign {
    /// The next type to read from the source. Payloads are served one at a time.
    fn wanted(&self) -> Option<String> {
        let served = self.payload.as_ref().map(|(mime, _)| mime);
        if self
            .writers
            .iter()
            .any(|writer| Some(&writer.mime) == served)
        {
            return None;
        }
        self.writers.first().map(|writer| writer.mime.clone())
    }

    pub(super) fn active(&self) -> bool {
        self.active
    }

    /// Whether the drag still follows the pointer.
    pub(super) fn held(&self) -> bool {
        self.active && !self.state.dropped && !self.state.ended
    }

    /// Writes supplied bytes to receivers, closing each when done or expired.
    pub(super) fn poll(&mut self) {
        let now = Instant::now();
        let payload = &self.payload;
        self.writers.retain_mut(|writer| {
            if now >= writer.deadline {
                return false;
            }
            let Some((_, bytes)) = payload.as_ref().filter(|(mime, _)| *mime == writer.mime) else {
                return true;
            };
            let end = bytes.len().min(writer.offset + IO_BUDGET);
            match writer.file.write(&bytes[writer.offset..end]) {
                Ok(count) => {
                    writer.offset += count;
                    writer.offset < bytes.len()
                }
                Err(error) => error.kind() == io::ErrorKind::WouldBlock,
            }
        });
        if self.state.ended && self.writers.is_empty() {
            self.active = false;
        }
    }
}

/// Copies a bounded, validated MIME list.
fn bounded_types(types: &[String]) -> io::Result<Vec<String>> {
    if types.is_empty()
        || types.len() > MAX_DRAG_TYPES
        || types
            .iter()
            .any(|mime| mime.is_empty() || mime.len() > MAX_TYPE_BYTES)
    {
        return Err(invalid("unsupported dragged type list"));
    }
    Ok(types.to_vec())
}

impl ServerDndGrabHandler for state::State {
    fn accept(&mut self, mime_type: Option<String>, _: Seat<Self>) {
        self.foreign.state.accepted = mime_type;
    }
    fn dropped(&mut self, _: Seat<Self>) {
        // A drop without an accepted type is reported as cancelled next.
        self.foreign.state.dropped = self.foreign.state.accepted.is_some();
    }
    fn cancelled(&mut self, _: Seat<Self>) {
        self.foreign.state.dropped = false;
        self.foreign.state.ended = true;
    }
    fn send(&mut self, mime_type: String, fd: OwnedFd, _: Seat<Self>) {
        let foreign = &mut self.foreign;
        if !foreign.active
            || foreign.state.ended
            || foreign.writers.len() >= MAX_RECEIVERS
            || !foreign.mime_types.contains(&mime_type)
        {
            return;
        }
        if let Ok(file) = clipboard::nonblocking_writer(fd) {
            foreign.writers.push(Writer {
                mime: mime_type,
                file,
                offset: 0,
                deadline: Instant::now() + TIMEOUT,
            });
        }
    }
    fn finished(&mut self, _: Seat<Self>) {
        self.foreign.state.ended = true;
    }
}

impl WaylandHost {
    /// Returns the offered types of this display's active client drag.
    ///
    /// A file list hides the portal's transfer keys, which GTK would prefer. They are
    /// useless to a client on another session bus.
    pub fn drag_mime_types(&self) -> Option<Vec<String>> {
        if !self.state.dragging {
            return None;
        }
        let source = self.state.drag_source.as_ref()?;
        let mut types =
            with_source_metadata(source, |metadata| metadata.mime_types.clone()).ok()?;
        if types.iter().any(|mime| mime == FILE_MIME) {
            types.retain(|mime| !PORTAL_MIMES.contains(&mime.as_str()));
        }
        bounded_types(&types).ok()
    }

    /// Starts reading `mime` from this display's active client drag source.
    ///
    /// Poll [`Self::poll_drag_read`] after each dispatch. Read before releasing
    /// the drag, because the source may discard its data once the drag ends.
    ///
    /// # Errors
    /// Returns `InvalidInput` without an active drag offering `mime`, or the
    /// socket failure.
    pub fn read_drag(&mut self, mime: &str) -> io::Result<()> {
        let types = self
            .drag_mime_types()
            .ok_or_else(|| invalid("no active native drag"))?;
        if !types.iter().any(|offered| offered == mime) {
            return Err(invalid("type not offered by the native drag"));
        }
        let source: &WlDataSource = self.state.drag_source.as_ref().expect("checked drag");
        let (reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        source.send(mime.to_owned(), std::os::fd::AsFd::as_fd(&writer));
        self.drag_read = Some(Read {
            reader,
            bytes: Vec::new(),
            deadline: Instant::now() + TIMEOUT,
        });
        Ok(())
    }

    /// Returns the result of [`Self::read_drag`] once the source closed its writer.
    pub fn poll_drag_read(&mut self) -> Option<io::Result<Arc<[u8]>>> {
        let result = self.drag_read.as_mut()?.poll()?;
        self.drag_read = None;
        Some(result.map(Into::into))
    }

    /// Presents a drag from another display at `x`, `y` on the presented root.
    ///
    /// The left button counts as held. Later [`Input::Motion`] moves the drag
    /// and releasing the button drops it, even while this display is inactive.
    /// Returns false if the target is stale, a gesture is in progress, or the
    /// display has no data-device support.
    ///
    /// # Errors
    /// Returns `InvalidInput` for an empty or oversized type list or a point
    /// outside the surface.
    pub fn begin_foreign_drag(
        &mut self,
        target: Target,
        x: f64,
        y: f64,
        mime_types: &[String],
    ) -> io::Result<bool> {
        let mime_types = bounded_types(mime_types)?;
        let size = self.state.logical_size;
        if !(0. ..f64::from(size[0])).contains(&x) || !(0. ..f64::from(size[1])).contains(&y) {
            return Err(invalid("pointer outside Wayland surface"));
        }
        if self.cancelled()
            || self.state.clipboard.is_none()
            || self.state.foreign.active
            || self.state.dragging
            || !self.buttons.is_empty()
            || self.presented != Some(target)
            || self.state.target() != Some(target)
        {
            return Ok(false);
        }
        let time = self.origin.elapsed().as_millis() as u32;
        let focus = self
            .state
            .hit(x, y)
            .map(|(surface, origin)| (surface, origin.into()));
        self.state.foreign = Foreign {
            active: true,
            mime_types: mime_types.clone(),
            ..Default::default()
        };
        self.buttons.insert(BUTTON);
        let seat = self.state.seat.clone();
        start_dnd(
            &self.display.handle(),
            &seat,
            &mut self.state,
            SERIAL_COUNTER.next_serial(),
            Some(GrabStartData {
                focus: focus.clone(),
                button: BUTTON,
                location: (x, y).into(),
            }),
            None,
            SourceMetadata {
                mime_types,
                dnd_action: DndAction::Copy,
            },
        );
        // The grab offers the drag to the surface under the pointer on motion.
        let pointer = self.state.seat.get_pointer().expect("pointer");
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
        Ok(true)
    }

    /// The presented root that may receive a carried drag, focused or not.
    ///
    /// Unlike [`Self::input_target`], this admits only
    /// [`Self::begin_foreign_drag`] and the carried motion and drop.
    pub fn drop_target(&self) -> Option<(Target, [u32; 2])> {
        let target = self.state.target()?;
        (!self.cancelled() && self.presented == Some(target) && self.state.clipboard.is_some())
            .then_some((target, self.state.logical_size))
    }

    /// The state of a drag carried into this display, while one is active.
    pub fn foreign_drag(&self) -> Option<ForeignDrag> {
        let foreign = &self.state.foreign;
        foreign.active.then(|| ForeignDrag {
            wanted: foreign.wanted(),
            ..foreign.state.clone()
        })
    }

    /// Supplies the bytes for `mime` to the client's current and later receivers.
    ///
    /// Supply each type that [`ForeignDrag::wanted`] reports, before and after the drop.
    pub fn supply_foreign_drag(&mut self, mime: &str, bytes: Arc<[u8]>) {
        if self.state.foreign.active && bytes.len() <= MAX_DRAG_BYTES {
            self.state.foreign.payload = Some((mime.to_owned(), bytes));
            self.state.foreign.poll();
        }
    }

    /// Withdraws a carried drag that has not dropped, cancelling its offer.
    pub fn cancel_foreign_drag(&mut self) {
        let foreign = &mut self.state.foreign;
        if !foreign.active {
            return;
        }
        foreign.writers.clear();
        foreign.payload = None;
        if !foreign.state.dropped && self.buttons.remove(&BUTTON) {
            let time = self.origin.elapsed().as_millis() as u32;
            let pointer = self.state.seat.get_pointer().expect("pointer");
            // Leaving every surface deactivates the offer, so unsetting cancels it.
            pointer.motion(
                &mut self.state,
                None,
                &MotionEvent {
                    location: (-1., -1.).into(),
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                },
            );
            pointer.unset_grab(&mut self.state, SERIAL_COUNTER.next_serial(), time);
            pointer.frame(&mut self.state);
        }
        self.state.foreign = Foreign::default();
    }
}

impl state::State {
    /// Records the source of a client drag that started on this display.
    pub(super) fn drag_started(&mut self, source: Option<WlDataSource>) {
        self.drag_source = source.filter(|source| source.is_alive());
    }
}
