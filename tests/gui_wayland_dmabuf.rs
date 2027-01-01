//! Native client DMA-BUF import, implicit acquire fences and owner isolation.
//!
//! Each display hosts an in-process client that renders into tiled Vulkan images on its own
//! logical device. Run with `cargo test --features gui-wayland --test gui_wayland_dmabuf --
//! --ignored` on a Vulkan driver exposing a DRM render node and DMA-BUF import.
#![cfg(all(feature = "gui-wayland", target_os = "linux"))]

// Rust guideline compliant 2026-10-07
use std::{
    os::unix::net::UnixStream,
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant},
};
use vivid_gpu_share::dmabuf::client::{
    Region, fourcc,
    testing::{Exported, Hold, Producer},
};
use vivid_sdk::gui_wayland::{Frame, FrameDamage, ResourceUsage, WaylandHost};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, delegate_noop,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_registry, wl_subcompositor, wl_subsurface,
        wl_surface,
    },
};
use wayland_protocols::{
    wp::{
        linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1},
        linux_drm_syncobj::v1::client::{
            wp_linux_drm_syncobj_manager_v1, wp_linux_drm_syncobj_surface_v1,
            wp_linux_drm_syncobj_timeline_v1,
        },
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Configured([u32; 2]),
    Created { index: usize, protocol_id: u32 },
    Release(usize),
    Failed,
    Disconnected,
    SyncReady,
    TimelinePoint(u64),
    FrameDone,
    Protocol(u32, String),
}

enum Command {
    /// Allocates two buffers of the current configured size.
    Allocate,
    /// Imports this many additional small buffers without destroying any.
    Flood(usize),
    Paint {
        buffer: usize,
        region: Region,
        rgba: [u8; 4],
        held: bool,
    },
    Commit {
        buffer: usize,
        damage: Region,
    },
    SetupSync,
    CommitExplicit {
        buffer: usize,
        damage: Region,
        acquire: u64,
        release: u64,
    },
    Signal(u64),
    Query,
    Subsurface {
        x: i32,
        y: i32,
        rgba: [u8; 4],
    },
    DropSubsurface,
    HoldPlanes(usize),
    DestroyPlanes,
    Timelines(usize),
    ReleaseHold,
    Stop,
}

#[derive(Default)]
struct Log(Mutex<Vec<Event>>);
impl Log {
    fn push(&self, event: Event) {
        self.0.lock().unwrap().push(event);
    }
    fn snapshot(&self) -> Vec<Event> {
        self.0.lock().unwrap().clone()
    }
    fn releases(&self, index: usize) -> usize {
        self.snapshot()
            .iter()
            .filter(|event| **event == Event::Release(index))
            .count()
    }
}

struct State {
    log: Arc<Log>,
    compositor: Option<wl_compositor::WlCompositor>,
    subcompositor: Option<wl_subcompositor::WlSubcompositor>,
    wm: Option<xdg_wm_base::XdgWmBase>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
    syncobj: Option<wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1>,
    timeline: Option<wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1>,
    sync_surface: Option<wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1>,
    modifiers: Vec<u64>,
    size: [u32; 2],
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => state.compositor = Some(registry.bind(name, 4, qh, ())),
                "wl_subcompositor" => state.subcompositor = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_base" => state.wm = Some(registry.bind(name, 1, qh, ())),
                "zwp_linux_dmabuf_v1" => state.dmabuf = Some(registry.bind(name, 3, qh, ())),
                "wp_linux_drm_syncobj_manager_v1" => {
                    state.syncobj = Some(registry.bind(name, 1, qh, ()))
                }
                _ => (),
            }
        }
    }
}
impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        event: zwp_linux_dmabuf_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_v1::Event::Modifier {
            format,
            modifier_hi,
            modifier_lo,
        } = event
            && format == fourcc::ARGB8888
        {
            state
                .modifiers
                .push(u64::from(modifier_hi) << 32 | u64::from(modifier_lo));
        }
    }
}
impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_buffer_params_v1::Event::Failed = event {
            state.log.push(Event::Failed);
        }
    }
}
impl Dispatch<wl_buffer::WlBuffer, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.log.push(Event::Release(*index));
        }
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        wm: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm.pong(serial);
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.log.push(Event::Configured(state.size));
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event
            && width > 0
            && height > 0
        {
            state.size = [width as u32, height as u32];
        }
    }
}
delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(State: ignore wl_subsurface::WlSubsurface);
impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.log.push(Event::FrameDone);
        }
    }
}
delegate_noop!(State: ignore wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1);
delegate_noop!(State: ignore wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1);
delegate_noop!(State: ignore wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1);

// DRM syncobj timeline ioctls on the render node (drm/drm.h).
#[repr(C)]
struct SyncobjCreate {
    handle: u32,
    flags: u32,
}
#[repr(C)]
struct SyncobjHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}
#[repr(C)]
struct SyncobjTimelineArray {
    handles: u64,
    points: u64,
    count_handles: u32,
    flags: u32,
}
const fn drm_iowr(nr: u64, size: usize) -> libc::c_ulong {
    (3 << 30)
        | ((size as libc::c_ulong) << 16)
        | ((b'd' as libc::c_ulong) << 8)
        | (nr as libc::c_ulong)
}

struct Timeline {
    device: std::fs::File,
    handle: u32,
}
impl Timeline {
    fn create(node: u64) -> (Self, std::os::fd::OwnedFd) {
        use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _};
        let device =
            std::fs::File::open(format!("/dev/dri/renderD{}", rustix::fs::minor(node))).unwrap();
        let mut create = SyncobjCreate {
            handle: 0,
            flags: 0,
        };
        // SAFETY: DRM_IOCTL_SYNCOBJ_CREATE with its matching C layout.
        let rc = unsafe {
            libc::ioctl(
                device.as_raw_fd(),
                drm_iowr(0xBF, std::mem::size_of::<SyncobjCreate>()),
                &mut create,
            )
        };
        assert_eq!(rc, 0, "SYNCOBJ_CREATE: {}", std::io::Error::last_os_error());
        let mut export = SyncobjHandle {
            handle: create.handle,
            flags: 0,
            fd: -1,
        };
        // SAFETY: DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD with its matching C layout.
        let rc = unsafe {
            libc::ioctl(
                device.as_raw_fd(),
                drm_iowr(0xC1, std::mem::size_of::<SyncobjHandle>()),
                &mut export,
            )
        };
        assert_eq!(
            rc,
            0,
            "SYNCOBJ_HANDLE_TO_FD: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: the kernel transferred ownership of the exported descriptor.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(export.fd) };
        let _ = fd.as_fd();
        (
            Self {
                device,
                handle: create.handle,
            },
            fd,
        )
    }
    fn signal(&self, point: u64) {
        use std::os::fd::AsRawFd as _;
        let handles = [self.handle];
        let points = [point];
        let mut array = SyncobjTimelineArray {
            handles: handles.as_ptr() as u64,
            points: points.as_ptr() as u64,
            count_handles: 1,
            flags: 0,
        };
        // SAFETY: DRM_IOCTL_SYNCOBJ_TIMELINE_SIGNAL over live arrays.
        let rc = unsafe {
            libc::ioctl(
                self.device.as_raw_fd(),
                drm_iowr(0xCD, std::mem::size_of::<SyncobjTimelineArray>()),
                &mut array,
            )
        };
        assert_eq!(
            rc,
            0,
            "TIMELINE_SIGNAL: {}",
            std::io::Error::last_os_error()
        );
    }
    fn query(&self) -> u64 {
        use std::os::fd::AsRawFd as _;
        let handles = [self.handle];
        let mut points = [0u64];
        let mut array = SyncobjTimelineArray {
            handles: handles.as_ptr() as u64,
            points: points.as_mut_ptr() as u64,
            count_handles: 1,
            flags: 0,
        };
        // SAFETY: DRM_IOCTL_SYNCOBJ_QUERY over live arrays.
        let rc = unsafe {
            libc::ioctl(
                self.device.as_raw_fd(),
                drm_iowr(0xCB, std::mem::size_of::<SyncobjTimelineArray>()),
                &mut array,
            )
        };
        assert_eq!(rc, 0, "SYNCOBJ_QUERY: {}", std::io::Error::last_os_error());
        points[0]
    }
}

fn run(socket: std::path::PathBuf, node: u64, commands: mpsc::Receiver<Command>, log: Arc<Log>) {
    let connection = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut state = State {
        log: log.clone(),
        compositor: None,
        subcompositor: None,
        wm: None,
        dmabuf: None,
        syncobj: None,
        timeline: None,
        sync_surface: None,
        modifiers: Vec::new(),
        size: [0; 2],
    };
    queue.roundtrip(&mut state).unwrap();
    queue.roundtrip(&mut state).unwrap();
    assert!(
        !state.modifiers.is_empty(),
        "host advertised no ARGB8888 modifier"
    );
    let surface = state.compositor.as_ref().unwrap().create_surface(&qh, ());
    let xdg = state
        .wm
        .as_ref()
        .unwrap()
        .get_xdg_surface(&surface, &qh, ());
    let _toplevel = xdg.get_toplevel(&qh, ());
    surface.commit();
    let producer = Producer::open(node).unwrap();
    let mut timeline: Option<Timeline> = None;
    let mut buffers: Vec<(Exported, wl_buffer::WlBuffer)> = Vec::new();
    let mut next_index = 0;
    let mut hold: Option<Hold<'_>> = None;
    let mut flood = Vec::new();
    let mut held_params = Vec::new();
    let mut subsurface = None;
    let mut timelines = Vec::new();
    loop {
        match commands.recv_timeout(Duration::from_millis(1)) {
            Ok(Command::Allocate) => {
                for (_, old) in buffers.drain(..) {
                    old.destroy();
                }
                for _ in 0..2 {
                    let [width, height] = state.size;
                    let exported = producer
                        .allocate(width, height, fourcc::ARGB8888, &state.modifiers)
                        .unwrap();
                    let params = state.dmabuf.as_ref().unwrap().create_params(&qh, ());
                    params.add(
                        exported.fd(),
                        0,
                        exported.offset,
                        exported.stride,
                        (exported.modifier >> 32) as u32,
                        exported.modifier as u32,
                    );
                    let buffer = params.create_immed(
                        width as i32,
                        height as i32,
                        fourcc::ARGB8888,
                        zwp_linux_buffer_params_v1::Flags::empty(),
                        &qh,
                        next_index,
                    );
                    params.destroy();
                    log.push(Event::Created {
                        index: next_index,
                        protocol_id: buffer.id().protocol_id(),
                    });
                    next_index += 1;
                    buffers.push((exported, buffer));
                }
            }
            Ok(Command::Flood(count)) => {
                for _ in 0..count {
                    let exported = producer
                        .allocate(8, 8, fourcc::ARGB8888, &state.modifiers)
                        .unwrap();
                    let params = state.dmabuf.as_ref().unwrap().create_params(&qh, ());
                    params.add(
                        exported.fd(),
                        0,
                        exported.offset,
                        exported.stride,
                        (exported.modifier >> 32) as u32,
                        exported.modifier as u32,
                    );
                    let buffer = params.create_immed(
                        8,
                        8,
                        fourcc::ARGB8888,
                        zwp_linux_buffer_params_v1::Flags::empty(),
                        &qh,
                        next_index,
                    );
                    params.destroy();
                    next_index += 1;
                    flood.push((exported, buffer));
                }
            }
            Ok(Command::Paint {
                buffer,
                region,
                rgba,
                held,
            }) => {
                let target = &buffers[buffer % 2].0;
                if held {
                    assert!(hold.is_none());
                    hold = Some(producer.write_held(target, region, rgba).unwrap());
                } else {
                    producer.write(target, region, rgba).unwrap();
                }
            }
            Ok(Command::Commit { buffer, damage }) => {
                surface.attach(Some(&buffers[buffer % 2].1), 0, 0);
                surface.damage_buffer(
                    damage.x as i32,
                    damage.y as i32,
                    damage.width as i32,
                    damage.height as i32,
                );
                surface.commit();
            }
            Ok(Command::SetupSync) => {
                use std::os::fd::AsFd as _;
                let (created, fd) = Timeline::create(node);
                state.timeline = Some(
                    state
                        .syncobj
                        .as_ref()
                        .expect("host did not advertise linux-drm-syncobj-v1")
                        .import_timeline(fd.as_fd(), &qh, ()),
                );
                state.sync_surface = Some(state.syncobj.as_ref().unwrap().get_surface(
                    &surface,
                    &qh,
                    (),
                ));
                timeline = Some(created);
                log.push(Event::SyncReady);
            }
            Ok(Command::CommitExplicit {
                buffer,
                damage,
                acquire,
                release,
            }) => {
                let sync = state.sync_surface.as_ref().unwrap();
                let timeline_ref = state.timeline.as_ref().unwrap();
                sync.set_acquire_point(timeline_ref, (acquire >> 32) as u32, acquire as u32);
                sync.set_release_point(timeline_ref, (release >> 32) as u32, release as u32);
                surface.frame(&qh, ());
                surface.attach(Some(&buffers[buffer % 2].1), 0, 0);
                surface.damage_buffer(
                    damage.x as i32,
                    damage.y as i32,
                    damage.width as i32,
                    damage.height as i32,
                );
                surface.commit();
            }
            Ok(Command::Signal(point)) => timeline.as_ref().unwrap().signal(point),
            Ok(Command::Query) => {
                log.push(Event::TimelinePoint(timeline.as_ref().unwrap().query()))
            }
            Ok(Command::Subsurface { x, y, rgba }) => {
                let exported = producer
                    .allocate(16, 12, fourcc::ARGB8888, &state.modifiers)
                    .unwrap();
                producer
                    .write(&exported, region(0, 0, 16, 12), rgba)
                    .unwrap();
                let params = state.dmabuf.as_ref().unwrap().create_params(&qh, ());
                params.add(
                    exported.fd(),
                    0,
                    exported.offset,
                    exported.stride,
                    (exported.modifier >> 32) as u32,
                    exported.modifier as u32,
                );
                let buffer = params.create_immed(
                    16,
                    12,
                    fourcc::ARGB8888,
                    zwp_linux_buffer_params_v1::Flags::empty(),
                    &qh,
                    100,
                );
                params.destroy();
                let child = state.compositor.as_ref().unwrap().create_surface(&qh, ());
                let role =
                    state
                        .subcompositor
                        .as_ref()
                        .unwrap()
                        .get_subsurface(&child, &surface, &qh, ());
                role.set_position(x, y);
                child.attach(Some(&buffer), 0, 0);
                child.damage_buffer(0, 0, 16, 12);
                child.commit();
                surface.commit();
                subsurface = Some((exported, buffer, child, role));
            }
            Ok(Command::DropSubsurface) => {
                if let Some((_, buffer, child, role)) = subsurface.take() {
                    role.destroy();
                    child.destroy();
                    buffer.destroy();
                    surface.commit();
                }
            }
            Ok(Command::HoldPlanes(count)) => {
                let exported = &buffers[0].0;
                for _ in 0..count {
                    let params = state.dmabuf.as_ref().unwrap().create_params(&qh, ());
                    params.add(
                        exported.fd(),
                        0,
                        exported.offset,
                        exported.stride,
                        (exported.modifier >> 32) as u32,
                        exported.modifier as u32,
                    );
                    held_params.push(params);
                }
            }
            Ok(Command::DestroyPlanes) => {
                for params in held_params.drain(..) {
                    params.destroy();
                }
            }
            Ok(Command::Timelines(count)) => {
                use std::os::fd::AsFd as _;
                for _ in 0..count {
                    let (created, fd) = Timeline::create(node);
                    let manager = state
                        .syncobj
                        .as_ref()
                        .expect("host did not advertise linux-drm-syncobj-v1");
                    timelines.push((created, manager.import_timeline(fd.as_fd(), &qh, ())));
                }
            }
            Ok(Command::ReleaseHold) => hold.take().unwrap().release().unwrap(),
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if connection.flush().is_err() {
            if let Some(error) = connection.protocol_error() {
                log.push(Event::Protocol(error.code, error.object_interface));
            }
            log.push(Event::Disconnected);
            break;
        }
        if let Some(guard) = queue.prepare_read() {
            let fd = guard.connection_fd();
            let mut poll = [rustix::event::PollFd::new(
                &fd,
                rustix::event::PollFlags::IN,
            )];
            let ready = rustix::event::poll(&mut poll, Some(&rustix::event::Timespec::default()))
                .unwrap_or(0);
            if ready != 0 {
                let _ = guard.read();
            }
        }
        if queue.dispatch_pending(&mut state).is_err() {
            if let Some(error) = connection.protocol_error() {
                log.push(Event::Protocol(error.code, error.object_interface));
            }
            log.push(Event::Disconnected);
            break;
        }
    }
    drop(hold);
    drop(flood);
}

struct Client {
    commands: mpsc::Sender<Command>,
    log: Arc<Log>,
    thread: Option<JoinHandle<()>>,
}
impl Client {
    fn new(host: &WaylandHost, node: u64) -> Self {
        let (commands, receiver) = mpsc::channel();
        let log = Arc::new(Log::default());
        let socket = host.socket_path().to_owned();
        let shared = log.clone();
        let thread = std::thread::spawn(move || run(socket, node, receiver, shared));
        Self {
            commands,
            log,
            thread: Some(thread),
        }
    }
    fn send(&self, command: Command) {
        self.commands.send(command).unwrap();
    }
    fn paint(&self, buffer: usize, region: Region, rgba: [u8; 4]) {
        self.send(Command::Paint {
            buffer,
            region,
            rgba,
            held: false,
        });
        self.send(Command::Commit {
            buffer,
            damage: region,
        });
    }
    /// Waits for `predicate` while dispatching `host`.
    fn wait(&self, host: &mut WaylandHost, what: &str, predicate: impl Fn(&[Event]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !predicate(&self.log.snapshot()) {
            host.dispatch_without_frame().unwrap();
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
        if let Some(thread) = self.thread.take()
            && let Err(panic) = thread.join()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

fn region(x: u32, y: u32, width: u32, height: u32) -> Region {
    Region {
        x,
        y,
        width,
        height,
    }
}

fn next(host: &mut WaylandHost) -> Frame {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            assert!(host.presented(frame.id, frame.target));
            return frame;
        }
        assert!(Instant::now() < deadline, "DMA-BUF frame timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn pixel(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
    let at = (y * frame.width + x) as usize * 4;
    frame.rgba[at..at + 4].try_into().unwrap()
}

fn start(width: u32, height: u32) -> (WaylandHost, Client, u64) {
    let mut host = WaylandHost::new(width, height).unwrap();
    let node = host.enable_dmabuf(None).unwrap();
    let client = Client::new(&host, node);
    client.wait(&mut host, "configure", |events| {
        events.contains(&Event::Configured([width, height]))
    });
    client.send(Command::Allocate);
    client.wait(&mut host, "buffers", |events| {
        events
            .iter()
            .filter(|event| matches!(event, Event::Created { .. }))
            .count()
            == 2
    });
    (host, client, node)
}

const RED: [u8; 4] = [240, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 220, 255];
const GREEN: [u8; 4] = [0, 200, 0, 255];
const YELLOW: [u8; 4] = [250, 250, 0, 255];
const CYAN: [u8; 4] = [0, 210, 210, 255];

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn tiled_client_buffers_track_damage_fences_and_release_per_owner() {
    let (mut a, client_a, node) = start(64, 48);
    let (mut b, client_b, _) = start(64, 48);
    assert_eq!(
        client_a.log.snapshot()[1..3],
        client_b.log.snapshot()[1..3],
        "both owners must reuse the same connection-local buffer IDs"
    );
    eprintln!(
        "render node {}:{}",
        rustix::fs::major(node),
        rustix::fs::minor(node)
    );

    // Initial full posters.
    client_a.paint(0, region(0, 0, 64, 48), RED);
    client_b.paint(0, region(0, 0, 64, 48), BLUE);
    let first = next(&mut a);
    let peer = next(&mut b);
    assert!(first.rgba.as_chunks().0.iter().all(|p| *p == RED));
    assert!(peer.rgba.as_chunks().0.iter().all(|p| *p == BLUE));
    assert_eq!(a.readback_stats().full_reads, 1);
    assert_eq!(a.readback_stats().dmabuf_reads, 1);
    assert_eq!(a.readback_stats().pixel_bytes, 64 * 48 * 4);
    client_a.wait(&mut a, "first release", |_| client_a.log.releases(0) == 1);
    let usage = a.resource_usage().unwrap();
    assert_eq!(usage.dmabuf_buffers, 2);
    assert_eq!(usage.dmabuf_pending_acquires, 0);

    // Reuse the released buffer for a partial repaint.
    let before = a.readback_stats();
    client_a.paint(0, region(8, 4, 16, 12), GREEN);
    let green = next(&mut a);
    assert_eq!(
        green.damage_since(first.target, first.id),
        FrameDamage::Region {
            x: 8,
            y: 4,
            width: 16,
            height: 12
        }
    );
    let after = a.readback_stats();
    assert_eq!(after.partial_reads - before.partial_reads, 1);
    assert_eq!(after.pixel_bytes - before.pixel_bytes, 16 * 12 * 4);
    assert_eq!(after.dmabuf_reads - before.dmabuf_reads, 1);
    assert_eq!(pixel(&green, 8, 4), GREEN);
    assert_eq!(pixel(&green, 23, 15), GREEN);
    assert_eq!(pixel(&green, 24, 15), RED);
    assert_eq!(
        pixel(&first, 8, 4),
        RED,
        "delivered posters must stay immutable"
    );
    client_a.wait(&mut a, "partial release", |_| client_a.log.releases(0) == 2);

    if Producer::open(node).unwrap().can_hold() {
        hold_beside_a_peer((&mut a, &client_a, &green), (&mut b, &client_b));
    } else {
        eprintln!("skipped the held write, which could hang this adapter");
        client_b.wait(&mut b, "peer release", |_| client_b.log.releases(0) == 1);
        client_b.paint(0, region(0, 0, 4, 4), GREEN);
        next(&mut b);
    }

    // Resize A and recreate its buffers while B keeps repainting.
    let before = a.readback_stats();
    a.resize(80, 56).unwrap();
    client_a.wait(&mut a, "resize configure", |events| {
        events.contains(&Event::Configured([80, 56]))
    });
    client_a.send(Command::Allocate);
    client_a.wait(&mut a, "resized buffers", |events| {
        events
            .iter()
            .filter(|event| matches!(event, Event::Created { .. }))
            .count()
            == 4
    });
    client_b.paint(0, region(4, 4, 4, 4), RED);
    client_a.paint(0, region(0, 0, 80, 56), BLUE);
    let resized = next(&mut a);
    assert_eq!([resized.width, resized.height], [80, 56]);
    assert!(resized.rgba.as_chunks().0.iter().all(|p| *p == BLUE));
    let after = a.readback_stats();
    assert_eq!(after.full_reads - before.full_reads, 1);
    assert_eq!(after.pixel_bytes - before.pixel_bytes, 80 * 56 * 4);
    let peer_red = next(&mut b);
    assert_eq!(pixel(&peer_red, 4, 4), RED);
    assert_eq!(pixel(&peer_red, 0, 0), GREEN);
    let usage = a.resource_usage().unwrap();
    assert_eq!(
        usage.dmabuf_buffers, 2,
        "destroyed buffers kept their import"
    );
    assert_eq!(b.resource_usage().unwrap().dmabuf_buffers, 2);

    // Disconnecting A releases only its imports.
    drop(client_a);
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().connections != 0 {
        let _ = a.dispatch();
        assert!(Instant::now() < deadline, "owner disconnect timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(a.resource_usage().unwrap().dmabuf_buffers, 0);
    client_b.paint(1, region(0, 0, 64, 48), YELLOW);
    let survivor = next(&mut b);
    assert!(survivor.rgba.as_chunks().0.iter().all(|p| *p == YELLOW));
    assert_eq!(b.resource_usage().unwrap().dmabuf_buffers, 2);
}

/// Holds one owner's write while its peer keeps repainting, then applies a replacement.
fn hold_beside_a_peer(
    (a, client_a, green): (&mut WaylandHost, &Client, &Frame),
    (b, client_b): (&mut WaylandHost, &Client),
) {
    // Hold an acquire fence on buffer 0, then queue a ready replacement behind it.
    // The replacement is rendered first: the held write blocks the client's queue.
    client_a.send(Command::Paint {
        buffer: 1,
        region: region(0, 0, 64, 48),
        rgba: CYAN,
        held: false,
    });
    client_a.send(Command::Paint {
        buffer: 0,
        region: region(40, 20, 8, 8),
        rgba: YELLOW,
        held: true,
    });
    client_a.send(Command::Commit {
        buffer: 0,
        damage: region(40, 20, 8, 8),
    });
    client_a.send(Command::Commit {
        buffer: 1,
        damage: region(0, 0, 64, 48),
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().dmabuf_pending_acquires == 0 {
        assert!(a.dispatch().unwrap().is_none(), "held commit was presented");
        assert!(Instant::now() < deadline, "held commit never blocked");
        std::thread::sleep(Duration::from_millis(1));
    }
    let held_reads = a.readback_stats();
    // The peer keeps repainting through the same buffer IDs while A is blocked.
    client_b.wait(b, "peer release", |_| client_b.log.releases(0) == 1);
    client_b.paint(0, region(0, 0, 4, 4), GREEN);
    let peer_green = next(b);
    assert_eq!(pixel(&peer_green, 0, 0), GREEN);
    assert_eq!(pixel(&peer_green, 4, 4), BLUE);
    for _ in 0..100 {
        assert!(a.dispatch().unwrap().is_none(), "held commit was presented");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(a.readback_stats(), held_reads, "held buffer was read");
    assert_eq!(
        client_a.log.releases(0),
        2,
        "held buffer was released early"
    );
    assert_eq!(
        client_a.log.releases(1),
        0,
        "queued replacement was released early"
    );
    assert_eq!(a.resource_usage().unwrap().dmabuf_pending_acquires, 1);
    assert_eq!(b.resource_usage().unwrap().dmabuf_pending_acquires, 0);

    client_a.send(Command::ReleaseHold);
    let replaced = next(a);
    let mut colors = std::collections::BTreeMap::<[u8; 4], usize>::new();
    for p in replaced.rgba.as_chunks::<4>().0 {
        *colors.entry(*p).or_default() += 1;
    }
    eprintln!(
        "after release: {colors:?} damage {:?}",
        replaced.damage_since(green.target, green.id)
    );
    assert!(
        replaced.rgba.as_chunks().0.iter().all(|p| *p == CYAN),
        "replacement commit did not apply after its predecessor's fence"
    );
    client_a.wait(a, "ordered releases", |events| {
        let at = |index| events.iter().rposition(|e| *e == Event::Release(index));
        matches!((at(0), at(1)), (Some(zero), Some(one)) if zero < one)
            && client_a.log.releases(0) == 3
    });
    assert_eq!(a.resource_usage().unwrap().dmabuf_pending_acquires, 0);
}

struct Process(std::process::Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_installed(host: &WaylandHost, node: u64) -> Process {
    let program = std::env::var("VIVID_WAYLAND_DMABUF_CLIENT")
        .unwrap_or_else(|_| "weston-simple-dmabuf-egl".into());
    let render = format!("/dev/dri/renderD{}", rustix::fs::minor(node));
    Process(
        std::process::Command::new(program)
            .args(["-d", &render, "-s", "128"])
            .env("WAYLAND_DISPLAY", host.socket_path())
            .env("XDG_RUNTIME_DIR", host.runtime_directory())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(
                std::fs::File::create(
                    std::env::var("VIVID_WAYLAND_DMABUF_TRACE").unwrap_or("/dev/null".into()),
                )
                .unwrap(),
            ))
            .spawn()
            .unwrap(),
    )
}

/// Collects `count` delivered frames whose pixels changed since the previous one.
fn animate(host: &mut WaylandHost, count: usize) -> Vec<Frame> {
    let mut frames: Vec<Frame> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while frames.len() < count {
        assert!(
            Instant::now() < deadline,
            "installed client stopped animating"
        );
        let frame = next(host);
        if frames.last().is_none_or(|last| last.rgba != frame.rgba) {
            frames.push(frame);
        }
    }
    frames
}

#[test]
#[ignore = "requires weston-simple-dmabuf-egl and a GBM/EGL driver on the import adapter"]
fn installed_egl_clients_animate_independently_through_the_import_device() {
    let mut a = WaylandHost::new(128, 128).unwrap();
    let mut b = WaylandHost::new(128, 128).unwrap();
    let node = a.enable_dmabuf(None).unwrap();
    assert_eq!(b.enable_dmabuf(Some(node)).unwrap(), node);
    let first = spawn_installed(&a, node);
    let _second = spawn_installed(&b, node);
    let frames_a = animate(&mut a, 8);
    let frames_b = animate(&mut b, 8);
    for (name, host, frames) in [("a", &a, &frames_a), ("b", &b, &frames_b)] {
        let stats = host.readback_stats();
        let usage = host.resource_usage().unwrap();
        let distinct = frames
            .iter()
            .flat_map(|frame| frame.rgba.as_chunks::<4>().0)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        eprintln!(
            "{name}: {} frames {}x{}, {stats:?}, {} imported buffers ({} bytes), {distinct} colors",
            frames.len(),
            frames[0].width,
            frames[0].height,
            usage.dmabuf_buffers,
            usage.dmabuf_bytes
        );
        assert!(stats.dmabuf_reads >= 8, "client did not use DMA-BUF");
        assert!(usage.dmabuf_buffers >= 2 && usage.dmabuf_buffers <= 16);
        assert_eq!(usage.dmabuf_pending_acquires, 0);
        assert!(distinct > 2, "rendered content is blank");
    }
    if let Ok(path) = std::env::var("VIVID_WAYLAND_DMABUF_DUMP") {
        let last = frames_a.last().unwrap();
        std::fs::write(&path, last.rgba.as_ref()).unwrap();
        eprintln!("wrote {}x{} RGBA to {path}", last.width, last.height);
    }
    // The client recycles a bounded set of buffers only after each release.
    let before = a.readback_stats().dmabuf_reads;
    animate(&mut a, 60);
    assert!(a.readback_stats().dmabuf_reads >= before + 60);
    assert!(a.resource_usage().unwrap().dmabuf_buffers <= 16);
    drop(first);
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().connections != 0 {
        let _ = a.dispatch();
        let _ = b
            .dispatch()
            .unwrap()
            .map(|frame| b.presented(frame.id, frame.target));
        assert!(
            Instant::now() < deadline,
            "killed client did not disconnect"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(a.resource_usage().unwrap().dmabuf_buffers, 0);
    let survivor = animate(&mut b, 8);
    assert!(survivor.len() == 8);
}

#[test]
#[ignore = "requires weston-simple-egl on an EGL driver with linux-drm-syncobj-v1 support"]
fn installed_explicit_sync_client_animates_beside_an_implicit_peer() {
    let mut a = WaylandHost::new(128, 128).unwrap();
    let mut b = WaylandHost::new(128, 128).unwrap();
    let node = a.enable_dmabuf(None).unwrap();
    assert_eq!(b.enable_dmabuf(Some(node)).unwrap(), node);
    let trace = a.runtime_directory().join("simple-egl.trace");
    let explicit = Process(
        std::process::Command::new(
            std::env::var("VIVID_WAYLAND_EXPLICIT_CLIENT").unwrap_or("weston-simple-egl".into()),
        )
        .env("WAYLAND_DISPLAY", a.socket_path())
        .env("XDG_RUNTIME_DIR", a.runtime_directory())
        .env("WAYLAND_DEBUG", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::fs::File::create(&trace).unwrap())
        .spawn()
        .unwrap(),
    );
    let _implicit = spawn_installed(&b, node);
    let frames_a = animate(&mut a, 30);
    let frames_b = animate(&mut b, 8);
    let log = std::fs::read_to_string(&trace).unwrap();
    let count = |needle: &str| log.lines().filter(|line| line.contains(needle)).count();
    eprintln!(
        "explicit: {} frames {}x{}, {:?}, {} acquire and {} release points on {} timelines",
        frames_a.len(),
        frames_a[0].width,
        frames_a[0].height,
        a.readback_stats(),
        count(".set_acquire_point("),
        count(".set_release_point("),
        count("import_timeline"),
    );
    assert!(count("-> wp_linux_drm_syncobj_manager_v1") > 0 && count("import_timeline") > 0);
    assert!(
        count(".set_acquire_point(") >= 30 && count(".set_release_point(") >= 30,
        "client did not use explicit sync"
    );
    assert!(a.readback_stats().dmabuf_reads >= 30);
    assert_eq!(b.resource_usage().unwrap().dmabuf_pending_acquires, 0);
    assert!(frames_b.len() == 8);
    // The client can only keep animating if every release point was signaled.
    let before = a.readback_stats().dmabuf_reads;
    animate(&mut a, 60);
    assert!(a.readback_stats().dmabuf_reads >= before + 60);
    assert!(a.resource_usage().unwrap().dmabuf_buffers <= 16);
    // Commits still held on their acquire point must survive a resize whose
    // configure makes the client destroy and reallocate its buffers.
    for size in [[96, 160], [128, 128], [72, 72]] {
        a.resize(size[0], size[1]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let frame = next(&mut a);
            if frame.logical_size == size {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no frame after resize to {size:?}"
            );
        }
        assert!(animate(&mut a, 8).iter().all(|f| f.logical_size == size));
    }
    drop(explicit);
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().connections != 0 {
        let _ = a.dispatch();
        let _ = b
            .dispatch()
            .unwrap()
            .map(|frame| b.presented(frame.id, frame.target));
        assert!(
            Instant::now() < deadline,
            "killed client did not disconnect"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let usage = a.resource_usage().unwrap();
    assert_eq!(
        (usage.dmabuf_buffers, usage.dmabuf_pending_acquires),
        (0, 0)
    );
    assert!(animate(&mut b, 8).len() == 8);
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn import_limit_disconnects_only_the_flooding_owner() {
    let (mut a, flooder, _) = start(32, 24);
    let (mut b, peer, _) = start(32, 24);
    flooder.paint(0, region(0, 0, 32, 24), RED);
    peer.paint(0, region(0, 0, 32, 24), BLUE);
    next(&mut a);
    next(&mut b);
    // Two buffers are already imported; the sixteenth more exceeds the limit.
    flooder.send(Command::Flood(15));
    flooder.wait(&mut a, "flood", |events| {
        events.contains(&Event::Disconnected)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().connections != 0 {
        let _ = a.dispatch();
        assert!(Instant::now() < deadline, "flooding owner stayed connected");
        std::thread::sleep(Duration::from_millis(1));
    }
    let usage = a.resource_usage().unwrap();
    assert_eq!(usage.dmabuf_refusals, 1);
    assert_eq!(usage.dmabuf_buffers, 0);
    peer.wait(&mut b, "peer release", |_| peer.log.releases(0) == 1);
    peer.paint(0, region(2, 2, 4, 4), GREEN);
    let frame = next(&mut b);
    assert_eq!(pixel(&frame, 2, 2), GREEN);
    let usage = b.resource_usage().unwrap();
    assert_eq!((usage.dmabuf_buffers, usage.dmabuf_refusals), (2, 0));
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn explicit_sync_points_hold_and_release_per_owner() {
    let (mut a, client_a, _) = start(64, 48);
    let (mut b, client_b, _) = start(64, 48);
    client_a.send(Command::SetupSync);
    client_a.wait(&mut a, "syncobj setup", |events| {
        events.contains(&Event::SyncReady)
    });
    client_b.paint(0, region(0, 0, 64, 48), BLUE);
    next(&mut b);

    // Commit behind an unsignaled acquire point: no frame, no buffer release.
    client_a.send(Command::Paint {
        buffer: 0,
        region: region(0, 0, 64, 48),
        rgba: RED,
        held: false,
    });
    client_a.send(Command::CommitExplicit {
        buffer: 0,
        damage: region(0, 0, 64, 48),
        acquire: 1,
        release: 2,
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().dmabuf_pending_acquires == 0 {
        assert!(
            a.dispatch().unwrap().is_none(),
            "explicit commit presented early"
        );
        assert!(Instant::now() < deadline, "explicit acquire never blocked");
        std::thread::sleep(Duration::from_millis(1));
    }
    for _ in 0..50 {
        assert!(
            a.dispatch().unwrap().is_none(),
            "explicit commit presented early"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        client_a.log.releases(0),
        0,
        "buffer released before acquire"
    );
    // The peer repaints while A is held on its acquire point.
    client_b.paint(0, region(0, 0, 4, 4), GREEN);
    let peer = next(&mut b);
    assert_eq!(pixel(&peer, 0, 0), GREEN);

    client_a.send(Command::Signal(1));
    let frame = next(&mut a);
    assert!(frame.rgba.as_chunks().0.iter().all(|p| *p == RED));
    client_a.wait(&mut a, "explicit release", |_| {
        client_a.log.releases(0) == 1
    });
    assert_eq!(a.resource_usage().unwrap().dmabuf_pending_acquires, 0);
    // The host signals the release point after its copy retires.
    client_a.send(Command::Query);
    client_a.wait(&mut a, "release point", |events| {
        events
            .iter()
            .any(|event| matches!(event, Event::TimelinePoint(point) if *point >= 2))
    });

    // An already-signaled acquire point does not block the next commit.
    client_a.send(Command::Signal(3));
    client_a.send(Command::Paint {
        buffer: 0,
        region: region(0, 0, 64, 48),
        rgba: CYAN,
        held: false,
    });
    client_a.send(Command::CommitExplicit {
        buffer: 0,
        damage: region(0, 0, 64, 48),
        acquire: 3,
        release: 4,
    });
    let frame = next(&mut a);
    assert!(frame.rgba.as_chunks().0.iter().all(|p| *p == CYAN));
    client_a.wait(&mut a, "second release", |_| client_a.log.releases(0) == 2);
    client_a.send(Command::Query);
    client_a.wait(&mut a, "second release point", |events| {
        events
            .iter()
            .any(|event| matches!(event, Event::TimelinePoint(point) if *point >= 4))
    });
}

#[cfg(feature = "gpu-share-testing")]
#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn import_device_loss_reopens_and_reimports_per_owner() {
    let (mut a, client_a, _) = start(64, 48);
    let (mut b, client_b, _) = start(64, 48);
    client_a.paint(0, region(0, 0, 64, 48), RED);
    client_b.paint(0, region(0, 0, 64, 48), BLUE);
    next(&mut a);
    next(&mut b);
    client_a.wait(&mut a, "initial release", |_| client_a.log.releases(0) == 1);

    assert!(a.simulate_dmabuf_device_loss());
    // The same client buffer is re-imported on the reopened device.
    client_a.paint(0, region(0, 0, 64, 48), GREEN);
    let frame = next(&mut a);
    assert!(frame.rgba.as_chunks().0.iter().all(|p| *p == GREEN));
    client_a.wait(&mut a, "recovery release", |_| {
        client_a.log.releases(0) == 2
    });
    assert!(a.resource_usage().unwrap().dmabuf_buffers >= 1);
    // The peer's import device was never lost.
    client_b.paint(0, region(0, 0, 4, 4), YELLOW);
    let peer = next(&mut b);
    assert_eq!(pixel(&peer, 0, 0), YELLOW);
    assert_eq!(b.resource_usage().unwrap().dmabuf_buffers, 2);

    // Buffers created after the loss import on the replacement device.
    client_a.send(Command::Allocate);
    client_a.wait(&mut a, "post-loss buffers", |events| {
        events
            .iter()
            .filter(|event| matches!(event, Event::Created { .. }))
            .count()
            == 4
    });
    client_a.paint(0, region(0, 0, 64, 48), CYAN);
    let frame = next(&mut a);
    assert!(frame.rgba.as_chunks().0.iter().all(|p| *p == CYAN));
    assert_eq!(a.resource_usage().unwrap().dmabuf_buffers, 2);
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn a_commit_released_before_the_resize_ack_still_answers_its_frame_callback() {
    let (mut a, client, _) = start(64, 48);
    client.send(Command::SetupSync);
    client.wait(&mut a, "syncobj setup", |events| {
        events.contains(&Event::SyncReady)
    });
    client.send(Command::Paint {
        buffer: 0,
        region: region(0, 0, 64, 48),
        rgba: RED,
        held: false,
    });
    client.send(Command::CommitExplicit {
        buffer: 0,
        damage: region(0, 0, 64, 48),
        acquire: 1,
        release: 2,
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().dmabuf_pending_acquires == 0 {
        assert!(a.dispatch().unwrap().is_none());
        assert!(Instant::now() < deadline, "explicit acquire never blocked");
        std::thread::sleep(Duration::from_millis(1));
    }
    let done = |events: &[Event]| events.iter().filter(|e| **e == Event::FrameDone).count();
    let before = done(&client.log.snapshot());
    // The configure stays unflushed until the next host dispatch, so the
    // client cannot acknowledge it before the held commit is released.
    a.resize(80, 56).unwrap();
    client.send(Command::Signal(1));
    client.send(Command::Query);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !client
        .log
        .snapshot()
        .iter()
        .any(|event| matches!(event, Event::TimelinePoint(point) if *point >= 1))
    {
        assert!(Instant::now() < deadline, "client never signaled");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        a.dispatch().unwrap().is_none(),
        "stale geometry was presented"
    );
    assert_eq!(a.resource_usage().unwrap().dmabuf_pending_acquires, 0);
    client.wait(&mut a, "frame callback of the discarded commit", |events| {
        done(events) > before
    });
    client.wait(&mut a, "discarded buffer release", |_| {
        client.log.releases(0) == 1
    });
    client.send(Command::Query);
    client.wait(&mut a, "discarded release point", |events| {
        events
            .iter()
            .any(|event| matches!(event, Event::TimelinePoint(point) if *point >= 2))
    });
}

/// Dispatches `host` until `ready` observes its resource usage.
fn settle(host: &mut WaylandHost, what: &str, ready: impl Fn(&ResourceUsage) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready(&host.resource_usage().unwrap()) {
        let _ = host.dispatch();
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn no_memory(events: &[Event]) -> bool {
    events.contains(&Event::Protocol(2, "wl_display".into()))
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn pending_params_planes_are_bounded_per_display() {
    let (mut a, flooder, _) = start(32, 24);
    let (mut b, peer, _) = start(32, 24);
    flooder.paint(0, region(0, 0, 32, 24), RED);
    peer.paint(0, region(0, 0, 32, 24), BLUE);
    next(&mut a);
    next(&mut b);
    // Creating a buffer consumes its params' charge.
    assert_eq!(a.resource_usage().unwrap().dmabuf_pending_planes, 0);

    flooder.send(Command::HoldPlanes(16));
    settle(&mut a, "sixteen pending planes", |u| {
        u.dmabuf_pending_planes == 16
    });
    flooder.send(Command::DestroyPlanes);
    settle(&mut a, "destroyed params", |u| u.dmabuf_pending_planes == 0);

    flooder.send(Command::HoldPlanes(17));
    flooder.wait(&mut a, "plane limit", |events| {
        events.contains(&Event::Disconnected)
    });
    assert!(no_memory(&flooder.log.snapshot()));
    settle(&mut a, "flooder retirement", |u| u.connections == 0);
    let usage = a.resource_usage().unwrap();
    assert_eq!((usage.dmabuf_pending_planes, usage.dmabuf_buffers), (0, 0));

    // The same-ID peer on another display keeps its imports, budget and input.
    peer.send(Command::HoldPlanes(16));
    settle(&mut b, "peer pending planes", |u| {
        u.dmabuf_pending_planes == 16
    });
    peer.send(Command::DestroyPlanes);
    settle(&mut b, "peer params destroyed", |u| {
        u.dmabuf_pending_planes == 0
    });
    peer.wait(&mut b, "peer release", |_| peer.log.releases(0) == 1);
    peer.paint(0, region(2, 2, 4, 4), GREEN);
    assert_eq!(pixel(&next(&mut b), 2, 2), GREEN);
    assert!(!peer.log.snapshot().contains(&Event::Disconnected));
    assert_eq!(b.resource_usage().unwrap().dmabuf_buffers, 2);
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn syncobj_timelines_are_bounded_per_display() {
    let (mut a, flooder, _) = start(32, 24);
    let (mut b, peer, _) = start(32, 24);
    flooder.send(Command::Timelines(64));
    settle(&mut a, "64 timelines", |u| u.syncobj_timelines == 64);
    flooder.send(Command::Timelines(1));
    flooder.wait(&mut a, "timeline limit", |events| {
        events.contains(&Event::Disconnected)
    });
    assert!(no_memory(&flooder.log.snapshot()));
    settle(&mut a, "flooder retirement", |u| u.connections == 0);
    assert_eq!(a.resource_usage().unwrap().syncobj_timelines, 0);

    // The peer still synchronizes explicitly through its own display.
    peer.send(Command::SetupSync);
    peer.wait(&mut b, "peer syncobj", |events| {
        events.contains(&Event::SyncReady)
    });
    assert_eq!(b.resource_usage().unwrap().syncobj_timelines, 1);
    peer.send(Command::Signal(1));
    peer.send(Command::Paint {
        buffer: 0,
        region: region(0, 0, 32, 24),
        rgba: GREEN,
        held: false,
    });
    peer.send(Command::CommitExplicit {
        buffer: 0,
        damage: region(0, 0, 32, 24),
        acquire: 1,
        release: 2,
    });
    assert!(next(&mut b).rgba.as_chunks().0.iter().all(|p| *p == GREEN));
}

/// Reads a delivered client buffer on a separate import device, as RGBA.
fn read_direct(node: u64, buffer: &vivid_gpu_share::dmabuf::client::OwnedClientBuffer) -> Vec<u8> {
    let mut importer = vivid_gpu_share::dmabuf::client::Importer::open(Some(node)).unwrap();
    let image = importer.import(&buffer.buffer()).unwrap();
    let [width, height] = buffer.size();
    let mut pixels = Vec::new();
    importer
        .read(&image, region(0, 0, width, height), &mut pixels)
        .unwrap();
    pixels
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn direct_presentation_holds_the_root_buffer_until_superseded_and_dropped() {
    let (mut a, client_a, node) = start(64, 48);
    let (mut b, client_b, _) = start(64, 48);
    assert!(a.set_direct_presentation(true).unwrap());
    let reads = a.readback_stats().dmabuf_reads;
    client_a.paint(0, region(0, 0, 64, 48), RED);
    let first = next(&mut a);
    let direct = first.direct.clone().expect("direct delivery");
    assert_eq!(direct.size(), [64, 48]);
    assert!(first.rgba.iter().all(|byte| *byte == 0));
    assert_eq!(
        a.readback_stats().dmabuf_reads,
        reads,
        "host read the buffer"
    );
    assert_eq!(a.readback_stats().direct_frames, 1);
    assert!(
        read_direct(node, &direct)
            .as_chunks()
            .0
            .iter()
            .all(|p| *p == RED)
    );
    let idle = |host: &mut WaylandHost| {
        for _ in 0..20 {
            let _ = host.dispatch().unwrap();
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    // The current buffer stays with the host.
    idle(&mut a);
    assert_eq!(client_a.log.releases(0), 0);

    client_a.paint(1, region(0, 0, 64, 48), GREEN);
    let second = next(&mut a);
    let replacement = second.direct.clone().expect("direct replacement");
    assert!(
        read_direct(node, &replacement)
            .as_chunks()
            .0
            .iter()
            .all(|p| *p == GREEN)
    );
    // Superseded, but the first delivery still references buffer 0.
    idle(&mut a);
    assert_eq!(client_a.log.releases(0), 0);
    drop((first, direct));
    client_a.wait(&mut a, "superseded release", |_| {
        client_a.log.releases(0) == 1
    });
    assert_eq!(client_a.log.releases(1), 0);

    // A same-ID peer without direct presentation keeps host pixels.
    client_b.paint(0, region(0, 0, 64, 48), BLUE);
    let peer = next(&mut b);
    assert!(peer.direct.is_none());
    assert_eq!(pixel(&peer, 10, 10), BLUE);
    assert_eq!(b.readback_stats().direct_frames, 0);

    // Disabling reads the held buffer back into host pixels, then releases it.
    drop((second, replacement));
    assert!(!a.set_direct_presentation(false).unwrap());
    let host = next(&mut a);
    assert!(host.direct.is_none());
    assert!(host.rgba.as_chunks().0.iter().all(|p| *p == GREEN));
    client_a.wait(&mut a, "materialized release", |_| {
        client_a.log.releases(1) == 1
    });
}

#[test]
#[ignore = "requires a Vulkan adapter with DRM render-node identity and DMA-BUF import"]
fn direct_presentation_reads_back_while_a_subsurface_is_mapped() {
    let (mut a, client, _) = start(64, 48);
    assert!(a.set_direct_presentation(true).unwrap());
    client.paint(0, region(0, 0, 64, 48), RED);
    assert!(next(&mut a).direct.is_some());
    client.send(Command::Subsurface {
        x: 8,
        y: 4,
        rgba: GREEN,
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let composed = loop {
        let frame = next(&mut a);
        if frame.direct.is_none() && pixel(&frame, 8, 4) == GREEN {
            break frame;
        }
        assert!(Instant::now() < deadline, "subsurface never composed");
    };
    assert_eq!(pixel(&composed, 0, 0), RED);
    assert_eq!(pixel(&composed, 23, 15), GREEN);
    assert_eq!(pixel(&composed, 24, 16), RED);
    assert_eq!(pixel(&composed, 63, 47), RED);
    drop(composed);
    client.wait(&mut a, "read-back root release", |_| {
        client.log.releases(0) == 1
    });
    // With a child mapped, root commits keep partial readback.
    let direct_frames = a.readback_stats().direct_frames;
    client.paint(1, region(0, 0, 4, 4), BLUE);
    let partial = next(&mut a);
    assert!(partial.direct.is_none());
    assert_eq!(pixel(&partial, 0, 0), BLUE);
    assert_eq!(pixel(&partial, 8, 4), GREEN);
    assert_eq!(a.readback_stats().direct_frames, direct_frames);
    // Without the child, the root is presented directly again.
    client.send(Command::DropSubsurface);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let frame = next(&mut a);
        if pixel(&frame, 8, 4) != GREEN {
            break;
        }
        assert!(Instant::now() < deadline, "subsurface never removed");
    }
    client.paint(0, region(0, 0, 64, 48), CYAN);
    let frame = next(&mut a);
    assert!(frame.direct.is_some(), "root not presented directly again");
}

/// Presents `count` direct frames, keeping only the newest, and samples the last.
fn present_direct(host: &mut WaylandHost, node: u64, count: usize) -> (usize, Vec<u8>, [u32; 2]) {
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut direct = 0;
    let mut last = None;
    while direct < count {
        assert!(
            Instant::now() < deadline,
            "installed client stopped presenting"
        );
        let frame = next(host);
        if frame.direct.is_some() {
            direct += 1;
        }
        last = Some(frame);
    }
    let last = last.unwrap();
    let size = last.logical_size;
    let pixels = read_direct(node, last.direct.as_ref().unwrap());
    (direct, pixels, size)
}

#[test]
#[ignore = "requires weston-simple-egl, weston-simple-dmabuf-egl and a GBM/EGL driver on the import adapter"]
fn installed_clients_present_directly_through_resize() {
    let mut a = WaylandHost::new(128, 128).unwrap();
    let mut b = WaylandHost::new(128, 128).unwrap();
    let node = a.enable_dmabuf(None).unwrap();
    assert_eq!(b.enable_dmabuf(Some(node)).unwrap(), node);
    assert!(a.set_direct_presentation(true).unwrap());
    assert!(b.set_direct_presentation(true).unwrap());
    let explicit = Process(
        std::process::Command::new("weston-simple-egl")
            .env("WAYLAND_DISPLAY", a.socket_path())
            .env("XDG_RUNTIME_DIR", a.runtime_directory())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let _implicit = spawn_installed(&b, node);
    for (name, host) in [("explicit", &mut a), ("implicit", &mut b)] {
        let (direct, pixels, size) = present_direct(host, node, 60);
        let colors = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        let stats = host.readback_stats();
        eprintln!("{name}: {direct} direct frames at {size:?}, {colors} colors, {stats:?}");
        assert!(colors > 2, "{name} presented a blank buffer");
        assert!(host.resource_usage().unwrap().dmabuf_buffers <= 16);
    }
    for size in [[96, 160], [128, 128]] {
        a.resize(size[0], size[1]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while next(&mut a).logical_size != size {
            assert!(
                Instant::now() < deadline,
                "no frame after resize to {size:?}"
            );
        }
        let (direct, _, at) = present_direct(&mut a, node, 20);
        assert_eq!(at, size);
        eprintln!("explicit after resize: {direct} direct frames at {at:?}");
    }
    drop(explicit);
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.resource_usage().unwrap().connections != 0 {
        let _ = a.dispatch();
        let _ = b
            .dispatch()
            .unwrap()
            .map(|frame| b.presented(frame.id, frame.target));
        assert!(
            Instant::now() < deadline,
            "killed client did not disconnect"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(a.resource_usage().unwrap().dmabuf_buffers, 0);
    assert!(present_direct(&mut b, node, 20).0 == 20);
}
