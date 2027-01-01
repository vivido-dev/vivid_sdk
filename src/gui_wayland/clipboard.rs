//! Bounded, nonblocking native selection transfers with scoped platform authority.

// Rust guideline compliant 2026-10-07
mod drag;
use super::*;
use crate::gui_host::clipboard as platform;
use smithay::{
    input::Seat,
    reexports::wayland_server::{
        Client, DisplayHandle,
        backend::ClientId,
        protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    },
    utils::Serial,
    wayland::selection::{
        SelectionSource, SelectionTarget,
        data_device::{
            ClientDragOffer, DataDeviceState, set_data_device_focus, set_data_device_selection,
        },
        primary_selection::{PrimarySelectionState, set_primary_focus, set_primary_selection},
    },
};
use std::{
    fs::File,
    io::{Read as _, Write as _},
    os::{fd::OwnedFd, unix::net::UnixStream},
    time::Duration,
};

const MAX_TRANSFERS: usize = 4;
const IO_BUDGET: usize = 16 * 1024;
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_SERIALS: usize = 16;
const SERIAL_LIFETIME: Duration = Duration::from_secs(5);
pub(super) const MIME_TYPES: [&str; 4] = [
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
];
const FILE_MIME: &str = "text/uri-list";
const PNG_MIME: &str = "image/png";
const MAX_PNG_BYTES: usize = 1024 * 1024;
#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyFormat {
    Text,
    Files,
    Png,
}
impl CopyFormat {
    fn limit(self) -> usize {
        if self == Self::Png {
            MAX_PNG_BYTES
        } else {
            platform::MAX_TEXT_BYTES
        }
    }
}
type Decoded = std::sync::mpsc::Receiver<Option<gpui::ClipboardPng>>;
fn decode_png(bytes: Vec<u8>) -> io::Result<Decoded> {
    static DECODERS: std::sync::LazyLock<crate::gui_host::ResourceBudget> =
        std::sync::LazyLock::new(|| crate::gui_host::ResourceBudget::new(2));
    let permit = DECODERS.try_acquire()?;
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("wayland-clipboard-png".into())
        .spawn(move || {
            let _permit = permit;
            let image = gpui::ClipboardPng::from_encoded(gpui::ImageFormat::Png, &bytes)
                .ok()
                .filter(|image| image.as_bytes().len() <= MAX_PNG_BYTES);
            let _ = send.send(image);
        })?;
    Ok(receive)
}
enum Pending {
    Text(platform::PendingRead),
    Files(platform::PendingFileRead),
    Png(platform::PendingRead<Option<gpui::ClipboardPasteMedia>>),
}
impl Pending {
    fn poll(&mut self) -> Option<io::Result<Vec<u8>>> {
        match self {
            Self::Text(read) => read.poll().map(|r| r.map(String::into_bytes)),
            Self::Files(read) => read
                .poll()
                .map(|result| result.map(|files| files.into_uri_list().into_bytes())),
            Self::Png(read) => read.poll().map(|r| match r? {
                Some(gpui::ClipboardPasteMedia::Image(image))
                    if image.as_bytes().len() <= MAX_PNG_BYTES =>
                {
                    Ok(image.into_bytes())
                }
                _ => Err(invalid("bounded clipboard image unavailable")),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Stamp {
    epoch: u64,
    target: Target,
    revision: u64,
    kind: platform::Target,
}
struct Focus {
    owner: Client,
    target: Target,
    _scope: platform::Scope,
    client: platform::Client,
}
#[derive(Default)]
struct Buffer {
    revision: u64,
    scope: Option<(platform::Scope, platform::Client)>,
    publish: bool,
}
/// Revocation stops native writes immediately, including while a record of
/// the issued endpoint still accounts for an undelivered or held writer.
struct CopyReader(Arc<UnixStream>);
impl Drop for CopyReader {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Read);
    }
}
struct IssuedWriter {
    owner: Client,
    reader: Arc<UnixStream>,
}
fn disconnected(client: &Client) -> bool {
    client
        .get_data::<state::ClientState>()
        .is_some_and(|state| state.closed.load(std::sync::atomic::Ordering::Acquire))
}
impl IssuedWriter {
    fn pending(&self) -> bool {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        // The active job and this record share a single file description.
        if Arc::strong_count(&self.reader) > 1 {
            return true;
        }
        if disconnected(&self.owner) {
            return false;
        }
        let mut fds = [PollFd::new(self.reader.as_ref(), PollFlags::empty())];
        !matches!(poll(&mut fds, Some(&Timespec::default())), Ok(1)
            if fds[0].revents().contains(PollFlags::HUP))
    }
}
/// A client selection whose data the platform has copied.
///
/// The client keeps owning it until the platform's data differs. Cancelling it earlier
/// would clear the client's highlight and lose every format the platform did not copy.
struct Own {
    owner: ClientId,
    source: SelectionSource,
    format: CopyFormat,
    bytes: Vec<u8>,
}
enum Transfer {
    Copy {
        reader: CopyReader,
        bytes: Vec<u8>,
        format: CopyFormat,
        source: SelectionSource,
    },
    Decode(Decoded, SelectionSource),
    /// Reads the platform's data to compare with the client's own selection.
    Compare(Pending),
    Paste {
        writer: File,
        pending: Option<Pending>,
        bytes: Option<Vec<u8>>,
        offset: usize,
    },
}
struct Job {
    stamp: Stamp,
    deadline: Instant,
    transfer: Transfer,
}
pub(super) struct Clipboard {
    pub(super) device: DataDeviceState,
    pub(super) primary: Option<PrimarySelectionState>,
    display: DisplayHandle,
    base: platform::Client,
    focus: Option<Focus>,
    epoch: u64,
    buffers: [Buffer; 2],
    own: [Option<Own>; 2],
    serials: Vec<(Serial, Instant)>,
    jobs: Vec<Job>,
    // Cancellation invalidates jobs immediately. Endpoint records additionally
    // cover the period before the native owner receives or closes its writer.
    issued: Vec<IssuedWriter>,
    refused: u64,
    drags: drag::Drags,
    files_available: bool,
    image_available: bool,
}
impl Clipboard {
    pub(super) fn new(display: &DisplayHandle, client: platform::Client) -> Self {
        let files_available = client.file_list_available();
        let image_available = client.image_available();
        Self {
            device: DataDeviceState::new::<state::State>(display),
            primary: client
                .has_primary()
                .then(|| PrimarySelectionState::new::<state::State>(display)),
            display: display.clone(),
            base: client,
            focus: None,
            epoch: 0,
            buffers: Default::default(),
            own: Default::default(),
            serials: Vec::new(),
            jobs: Vec::new(),
            issued: Vec::new(),
            refused: 0,
            drags: Default::default(),
            files_available,
            image_available,
        }
    }
    pub(super) fn account(&self, usage: &mut ResourceUsage) {
        self.drags.account(usage);
        usage.selection_jobs = self.jobs.len();
        usage.selection_source_endpoints = self.issued.len();
        usage.selection_io_descriptors = self.issued.len();
        usage.selection_refusals = self.refused;
        usage.selection_buffered_bytes += self
            .own
            .iter()
            .flatten()
            .map(|own| own.bytes.len())
            .sum::<usize>();
        for job in &self.jobs {
            match &job.transfer {
                Transfer::Copy { bytes, .. } => usage.selection_buffered_bytes += bytes.len(),
                Transfer::Paste { bytes, .. } => {
                    usage.selection_io_descriptors += 1;
                    usage.selection_buffered_bytes += bytes.as_ref().map_or(0, Vec::len);
                }
                Transfer::Decode(..) | Transfer::Compare(_) => (),
            }
        }
    }
    pub(super) fn focus(
        &mut self,
        seat: &Seat<state::State>,
        client: Option<Client>,
        target: Option<Target>,
    ) {
        if self
            .focus
            .as_ref()
            .map(|focus| (focus.owner.id(), focus.target))
            == client
                .as_ref()
                .zip(target)
                .map(|(client, target)| (client.id(), target))
        {
            return;
        }
        self.revoke();
        // Remove the old client first: it must never receive a new owner's offer.
        set_data_device_focus(&self.display, seat, None);
        if self.primary.is_some() {
            set_primary_focus(&self.display, seat, None);
        }
        let Some(epoch) = self.epoch.checked_add(1) else {
            return;
        };
        self.epoch = epoch;
        if let (Some(client), Some(target)) = (client, target)
            && let Ok((scope, scoped)) = self.base.scoped()
        {
            self.focus = Some(Focus {
                owner: client.clone(),
                target,
                _scope: scope,
                client: scoped,
            });
            self.refresh(platform::Target::Clipboard);
            if self.primary.is_some() {
                self.refresh(platform::Target::Primary);
            }
            self.publish(seat);
            set_data_device_focus(&self.display, seat, Some(client.clone()));
            if self.primary.is_some() {
                set_primary_focus(&self.display, seat, Some(client));
            }
        }
    }
    fn revoke(&mut self) {
        self.drags.revoke();
        self.focus.take();
        for buffer in &mut self.buffers {
            buffer.scope.take();
            buffer.publish = false;
        }
        self.jobs.clear();
        self.serials.clear();
    }
    pub(super) fn note_serial(&mut self, serial: Serial) {
        if self.focus.is_none() {
            return;
        }
        self.serials
            .retain(|(_, at)| at.elapsed() <= SERIAL_LIFETIME);
        if self.serials.len() >= MAX_SERIALS {
            self.serials.remove(0);
        }
        self.serials.push((serial, Instant::now()));
    }
    pub(super) fn allow_selection(
        &self,
        client: &Client,
        serial: Serial,
        current: Option<Target>,
    ) -> bool {
        self.focus
            .as_ref()
            .is_some_and(|focus| focus.owner.id() == client.id() && Some(focus.target) == current)
            && self
                .serials
                .iter()
                .any(|(known, at)| *known == serial && at.elapsed() <= SERIAL_LIFETIME)
    }
    fn renew_buffer(&mut self, kind: platform::Target) {
        let buffer = &mut self.buffers[index(kind)];
        buffer.scope.take();
        buffer.publish = false;
        self.jobs.retain(|job| job.stamp.kind != kind);
        let Some(revision) = buffer.revision.checked_add(1) else {
            return;
        };
        buffer.revision = revision;
        buffer.scope = self
            .focus
            .as_ref()
            .and_then(|focus| focus.client.scoped().ok());
        buffer.publish = buffer.scope.is_some();
    }
    /// Offers the platform's data, or first compares it with the client's own selection.
    fn refresh(&mut self, kind: platform::Target) {
        self.renew_buffer(kind);
        let (Some(stamp), Some(focus)) = (self.stamp(kind), &self.focus) else {
            return;
        };
        let own = self.own[index(kind)]
            .as_ref()
            .filter(|own| own.owner == focus.owner.id() && own.source.is_alive())
            .filter(|own| match own.format {
                CopyFormat::Text => true,
                CopyFormat::Files => self.files_available,
                CopyFormat::Png => self.image_available,
            });
        if let Some(own) = own
            && self.jobs.len() < MAX_TRANSFERS
            && let Ok(pending) = self.begin_read(kind, own.format)
        {
            self.buffers[index(kind)].publish = false;
            self.jobs.push(Job {
                stamp,
                deadline: Instant::now() + TRANSFER_TIMEOUT,
                transfer: Transfer::Compare(pending),
            });
        } else {
            self.own[index(kind)] = None;
        }
    }
    fn begin_read(&self, kind: platform::Target, format: CopyFormat) -> io::Result<Pending> {
        let (_, client) = self.buffers[index(kind)]
            .scope
            .as_ref()
            .ok_or_else(|| invalid("clipboard is not focused"))?;
        match format {
            CopyFormat::Text => client.begin_read(kind).map(Pending::Text),
            CopyFormat::Files => client.begin_read_files().map(Pending::Files),
            CopyFormat::Png => client.begin_read_media().map(Pending::Png),
        }
    }
    fn stamp(&self, kind: platform::Target) -> Option<Stamp> {
        let focus = self.focus.as_ref()?;
        let buffer = &self.buffers[index(kind)];
        buffer.scope.as_ref()?;
        Some(Stamp {
            epoch: self.epoch,
            target: focus.target,
            revision: buffer.revision,
            kind,
        })
    }
    fn current(&self, stamp: Stamp) -> bool {
        self.stamp(stamp.kind) == Some(stamp)
    }
    pub(super) fn selected(&mut self, kind: SelectionTarget, source: Option<SelectionSource>) {
        let kind = target(kind);
        if self.stamp(kind).is_none() {
            return;
        }
        self.renew_buffer(kind);
        self.own[index(kind)] = None;
        // Do not cancel the source before its requested bytes have arrived.
        self.buffers[index(kind)].publish = false;
        let Some(source) = source else {
            if let Some((_, client)) = &self.buffers[index(kind)].scope {
                let _ = client.write(kind, String::new());
            }
            self.buffers[index(kind)].publish = true;
            return;
        };
        let types = source.mime_types();
        let files = kind == platform::Target::Clipboard
            && self.base.has_file_lists()
            && types.iter().any(|mime| mime == FILE_MIME);
        let (format, mime) = if files {
            (CopyFormat::Files, FILE_MIME)
        } else if kind == platform::Target::Clipboard
            && self.base.has_media()
            && types.iter().any(|mime| mime == PNG_MIME)
        {
            (CopyFormat::Png, PNG_MIME)
        } else if let Some(mime) = MIME_TYPES
            .iter()
            .find(|mime| types.iter().any(|offered| offered == **mime))
        {
            (CopyFormat::Text, *mime)
        } else {
            self.buffers[index(kind)].publish = true;
            return;
        };
        self.issued.retain(IssuedWriter::pending);
        if self.jobs.len() >= MAX_TRANSFERS || self.issued.len() >= MAX_TRANSFERS {
            self.refused = self.refused.saturating_add(1);
            self.buffers[index(kind)].publish = true;
            return;
        }
        if let Ok((reader, writer)) = UnixStream::pair()
            && reader.set_nonblocking(true).is_ok()
            && let Some(stamp) = self.stamp(kind)
            && let Some(focus) = &self.focus
            && source.request_data(mime.to_string(), writer.into())
        {
            let reader = Arc::new(reader);
            self.issued.push(IssuedWriter {
                owner: focus.owner.clone(),
                reader: reader.clone(),
            });
            self.jobs.push(Job {
                stamp,
                deadline: Instant::now() + TRANSFER_TIMEOUT,
                transfer: Transfer::Copy {
                    reader: CopyReader(reader),
                    bytes: Vec::new(),
                    format,
                    source,
                },
            });
        } else {
            self.buffers[index(kind)].publish = true;
        }
    }
    pub(super) fn send(&mut self, stamp: Stamp, mime: &str, fd: OwnedFd, kind: SelectionTarget) {
        let files = mime == FILE_MIME
            && self.base.file_list_available()
            && stamp.kind == platform::Target::Clipboard;
        let png = mime == PNG_MIME
            && self.base.image_available()
            && stamp.kind == platform::Target::Clipboard;
        if !self.current(stamp)
            || stamp.kind != target(kind)
            || (!files && !png && !MIME_TYPES.contains(&mime))
        {
            return;
        }
        if self.jobs.len() >= MAX_TRANSFERS {
            self.refused = self.refused.saturating_add(1);
            return;
        }
        let Ok(writer) = nonblocking_writer(fd) else {
            return;
        };
        let format = if png {
            CopyFormat::Png
        } else if files {
            CopyFormat::Files
        } else {
            CopyFormat::Text
        };
        let Ok(pending) = self.begin_read(stamp.kind, format) else {
            return;
        };
        self.jobs.push(Job {
            stamp,
            deadline: Instant::now() + TRANSFER_TIMEOUT,
            transfer: Transfer::Paste {
                writer,
                pending: Some(pending),
                bytes: None,
                offset: 0,
            },
        });
    }
    pub(super) fn poll(&mut self, seat: &Seat<state::State>) {
        self.drags.poll();
        let files_available = self.base.file_list_available();
        let image_available = self.base.image_available();
        if self.files_available != files_available || self.image_available != image_available {
            self.image_available = image_available;
            self.files_available = files_available;
            // A withdrawn MIME offer cannot regain authority if its format returns.
            self.refresh(platform::Target::Clipboard);
        }
        for kind in [platform::Target::Clipboard, platform::Target::Primary] {
            // The platform's copy outlives the client's selection.
            if self.own[index(kind)]
                .take_if(|own| !own.source.is_alive())
                .is_some()
            {
                self.refresh(kind);
            }
        }
        let mut jobs = std::mem::take(&mut self.jobs);
        for mut job in jobs.drain(..) {
            if !self.current(job.stamp) {
                continue;
            }
            let own = &mut self.own[index(job.stamp.kind)];
            if Instant::now() >= job.deadline {
                if !matches!(job.transfer, Transfer::Paste { .. }) {
                    *own = None;
                    self.buffers[index(job.stamp.kind)].publish = true;
                }
                continue;
            }
            let complete = match &mut job.transfer {
                Transfer::Copy {
                    reader,
                    bytes,
                    format,
                    source,
                } => {
                    let mut chunk = [0; IO_BUDGET];
                    match reader.0.as_ref().read(&mut chunk) {
                        Ok(0) if *format == CopyFormat::Png => {
                            if let Ok(decoded) = decode_png(std::mem::take(bytes)) {
                                job.transfer = Transfer::Decode(decoded, source.clone());
                                self.jobs.push(job);
                                continue;
                            }
                            true
                        }
                        Ok(0) => {
                            if let Ok(text) = String::from_utf8(std::mem::take(bytes))
                                && let Some((_, client)) =
                                    &self.buffers[index(job.stamp.kind)].scope
                                && let Some(owner) = self.focus.as_ref().map(|f| f.owner.id())
                            {
                                let (bytes, written) = if *format == CopyFormat::Files {
                                    match platform::FileList::from_uri_list(&text) {
                                        Ok(files) => {
                                            (files.as_uri_list().into(), client.write_files(files))
                                        }
                                        Err(error) => (Vec::new(), Err(error)),
                                    }
                                } else {
                                    (text.clone().into(), client.write(job.stamp.kind, text))
                                };
                                *own = written.is_ok().then(|| Own {
                                    owner,
                                    source: source.clone(),
                                    format: *format,
                                    bytes,
                                });
                            }
                            true
                        }
                        Ok(count) => {
                            if bytes
                                .len()
                                .checked_add(count)
                                .is_none_or(|size| size > format.limit())
                            {
                                true
                            } else {
                                bytes.extend_from_slice(&chunk[..count]);
                                false
                            }
                        }
                        Err(error) => {
                            error.kind() != io::ErrorKind::WouldBlock
                                && error.kind() != io::ErrorKind::Interrupted
                        }
                    }
                }
                Transfer::Decode(decoded, source) => match decoded.try_recv() {
                    Ok(Some(image)) => {
                        if let Some((_, client)) = &self.buffers[index(job.stamp.kind)].scope
                            && let Some(focus) = &self.focus
                        {
                            let bytes = image.as_bytes().to_vec();
                            *own = client.write_image(image).is_ok().then(|| Own {
                                owner: focus.owner.id(),
                                source: source.clone(),
                                format: CopyFormat::Png,
                                bytes,
                            });
                        }
                        true
                    }
                    Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => true,
                    Err(std::sync::mpsc::TryRecvError::Empty) => false,
                },
                Transfer::Compare(pending) => match pending.poll() {
                    Some(result) => {
                        own.take_if(|own| result.as_ref().ok() != Some(&own.bytes));
                        true
                    }
                    None => false,
                },
                Transfer::Paste {
                    writer,
                    pending,
                    bytes,
                    offset,
                } => {
                    if let Some(read) = pending.as_mut()
                        && let Some(result) = read.poll()
                    {
                        pending.take();
                        match result {
                            Ok(text) => *bytes = Some(text),
                            Err(_) => continue,
                        }
                    }
                    if let Some(text) = bytes {
                        let end = offset.saturating_add(IO_BUDGET).min(text.len());
                        match writer.write(&text[*offset..end]) {
                            Ok(0) => true,
                            Ok(count) => {
                                *offset += count;
                                *offset == text.len()
                            }
                            Err(error) => {
                                error.kind() != io::ErrorKind::WouldBlock
                                    && error.kind() != io::ErrorKind::Interrupted
                            }
                        }
                    } else {
                        false
                    }
                }
            };
            if !complete {
                self.jobs.push(job);
            } else if !matches!(job.transfer, Transfer::Paste { .. }) && own.is_none() {
                self.buffers[index(job.stamp.kind)].publish = true;
            }
        }
        self.issued.retain(IssuedWriter::pending);
        self.publish(seat);
    }
    fn publish(&mut self, seat: &Seat<state::State>) {
        for kind in [platform::Target::Clipboard, platform::Target::Primary] {
            let buffer = &mut self.buffers[index(kind)];
            if !buffer.publish {
                continue;
            }
            buffer.publish = false;
            if let Some(stamp) = self.stamp(kind) {
                let mut types: Vec<String> =
                    MIME_TYPES.iter().map(|mime| (*mime).to_string()).collect();
                if kind == platform::Target::Clipboard && self.base.file_list_available() {
                    types.push(FILE_MIME.into());
                }
                if kind == platform::Target::Clipboard && self.base.image_available() {
                    types.push(PNG_MIME.into());
                }
                match kind {
                    platform::Target::Clipboard => {
                        set_data_device_selection(&self.display, seat, types, stamp)
                    }
                    platform::Target::Primary => {
                        set_primary_selection(&self.display, seat, types, stamp)
                    }
                }
            }
        }
    }
}
pub(super) fn nonblocking_writer(fd: OwnedFd) -> io::Result<File> {
    use rustix::fs::{FileType, OFlags, fcntl_getfl, fcntl_setfl, fstat};
    let stat = fstat(&fd)?;
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::Fifo => (),
        // Datagram and sequenced-packet sockets would split the byte stream.
        FileType::Socket
            if rustix::net::sockopt::socket_type(&fd)? == rustix::net::SocketType::STREAM => {}
        _ => return Err(invalid("selection output must be a pipe or stream socket")),
    }
    let flags = fcntl_getfl(&fd)?;
    if !matches!(flags & OFlags::ACCMODE, OFlags::WRONLY | OFlags::RDWR) {
        return Err(invalid("selection output must be writable"));
    }
    fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
    Ok(File::from(fd))
}
pub(super) fn target(kind: SelectionTarget) -> platform::Target {
    match kind {
        SelectionTarget::Clipboard => platform::Target::Clipboard,
        SelectionTarget::Primary => platform::Target::Primary,
    }
}
fn index(kind: platform::Target) -> usize {
    match kind {
        platform::Target::Clipboard => 0,
        platform::Target::Primary => 1,
    }
}

impl state::State {
    pub(super) fn clipboard_focus(
        &mut self,
        seat: &Seat<Self>,
        focus: Option<&smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    ) {
        let target = focus.and(self.target());
        if let Some(clipboard) = &mut self.clipboard {
            clipboard.focus(seat, focus.and_then(|surface| surface.client()), target);
        }
    }
}
impl smithay::wayland::selection::SelectionHandler for state::State {
    type SelectionUserData = Stamp;
    fn allow_selection(
        &mut self,
        _: SelectionTarget,
        client: &Client,
        seat: &Seat<Self>,
        serial: Serial,
    ) -> bool {
        seat == &self.seat
            && self
                .clipboard
                .as_ref()
                .is_some_and(|clipboard| clipboard.allow_selection(client, serial, self.target()))
    }
    fn allow_mime_type(&mut self, mime: &str, offered: usize) -> bool {
        offered < 32
            && !mime.is_empty()
            && mime.len() <= 128
            && mime.is_ascii()
            && !mime.bytes().any(|byte| byte.is_ascii_control())
    }
    fn new_selection(
        &mut self,
        ty: SelectionTarget,
        source: Option<SelectionSource>,
        seat: Seat<Self>,
    ) {
        if seat == self.seat
            && let Some(clipboard) = &mut self.clipboard
        {
            clipboard.selected(ty, source);
        }
    }
    fn send_selection(
        &mut self,
        ty: SelectionTarget,
        mime_type: String,
        fd: OwnedFd,
        seat: Seat<Self>,
        user_data: &Stamp,
    ) {
        if seat == self.seat
            && self.target() == Some(user_data.target)
            && let Some(clipboard) = &mut self.clipboard
        {
            clipboard.send(*user_data, &mime_type, fd, ty);
        }
    }
}
impl smithay::wayland::selection::data_device::DataDeviceHandler for state::State {
    fn data_device_state(&self) -> &DataDeviceState {
        &self
            .clipboard
            .as_ref()
            .expect("registered clipboard backend")
            .device
    }
    fn allow_drag_origin(
        &mut self,
        client: &Client,
        seat: &Seat<Self>,
        serial: Serial,
        origin: &WlSurface,
    ) -> bool {
        !self.dragging
            && seat == &self.seat
            && self.scene.has_tree(origin)
            && self
                .clipboard
                .as_ref()
                .is_some_and(|clipboard| clipboard.allow_selection(client, serial, self.target()))
            && seat.get_pointer().is_some_and(|pointer| {
                pointer.has_grab(serial)
                    && pointer
                        .grab_start_data()
                        .and_then(|start| start.focus)
                        .is_some_and(|(surface, _)| &surface == origin)
            })
    }
}
impl smithay::wayland::selection::data_device::ClientDndGrabHandler for state::State {
    fn started(&mut self, source: Option<WlDataSource>, icon: Option<WlSurface>, _: Seat<Self>) {
        self.drag_started(source);
        self.dragging = true;
        self.dirty = true;
        if self.cursor.drag_icon(icon).is_err() {
            self.error = Some("Wayland cursor revision exhausted");
        }
    }
    fn drag_focus_epoch(&self) -> u64 {
        self.clipboard
            .as_ref()
            .map_or(0, |clipboard| clipboard.epoch)
    }
    fn send_drag_data(
        &mut self,
        source: &WlDataSource,
        offer: ClientDragOffer,
        mime: String,
        fd: OwnedFd,
    ) {
        if let Some(clipboard) = &mut self.clipboard
            && clipboard.focus.is_some()
            && clipboard.epoch == offer.focus_epoch
        {
            clipboard.drags.receive(source, offer, mime, fd);
        }
    }
    fn dropped(&mut self, _: Option<WlSurface>, _: bool, _: Seat<Self>) {
        self.drag_source = None;
        self.dragging = false;
        self.dirty = true;
        if self.cursor.drag_icon(None).is_err() {
            self.error = Some("Wayland cursor revision exhausted");
        }
    }
}
impl smithay::wayland::selection::primary_selection::PrimarySelectionHandler for state::State {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        self.clipboard
            .as_ref()
            .and_then(|clipboard| clipboard.primary.as_ref())
            .expect("registered primary-selection backend")
    }
}
smithay::delegate_data_device!(state::State);
smithay::delegate_primary_selection!(state::State);
