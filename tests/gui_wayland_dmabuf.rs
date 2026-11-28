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
use vivid_sdk::gui_wayland::{Frame, FrameDamage, WaylandHost};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, delegate_noop,
    protocol::{wl_buffer, wl_compositor, wl_registry, wl_surface},
};
use wayland_protocols::{
    wp::linux_dmabuf::zv1::client::{zwp_linux_buffer_params_v1, zwp_linux_dmabuf_v1},
    xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Event {
    Configured([u32; 2]),
    Created { index: usize, protocol_id: u32 },
    Release(usize),
    Failed,
    Disconnected,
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
    wm: Option<xdg_wm_base::XdgWmBase>,
    dmabuf: Option<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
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
                "xdg_wm_base" => state.wm = Some(registry.bind(name, 1, qh, ())),
                "zwp_linux_dmabuf_v1" => state.dmabuf = Some(registry.bind(name, 3, qh, ())),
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

fn run(socket: std::path::PathBuf, node: u64, commands: mpsc::Receiver<Command>, log: Arc<Log>) {
    let connection = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut state = State {
        log: log.clone(),
        compositor: None,
        wm: None,
        dmabuf: None,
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
    let mut buffers: Vec<(Exported, wl_buffer::WlBuffer)> = Vec::new();
    let mut next_index = 0;
    let mut hold: Option<Hold<'_>> = None;
    let mut flood = Vec::new();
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
            Ok(Command::ReleaseHold) => hold.take().unwrap().release().unwrap(),
            Ok(Command::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if connection.flush().is_err() {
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
    assert!(first.rgba.chunks_exact(4).all(|p| p == RED));
    assert!(peer.rgba.chunks_exact(4).all(|p| p == BLUE));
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
    client_b.wait(&mut b, "peer release", |_| client_b.log.releases(0) == 1);
    client_b.paint(0, region(0, 0, 4, 4), GREEN);
    let peer_green = next(&mut b);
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
    let replaced = next(&mut a);
    let mut colors = std::collections::BTreeMap::<[u8; 4], usize>::new();
    for p in replaced.rgba.chunks_exact(4) {
        *colors.entry(p.try_into().unwrap()).or_default() += 1;
    }
    eprintln!(
        "after release: {colors:?} damage {:?}",
        replaced.damage_since(green.target, green.id)
    );
    assert!(
        replaced.rgba.chunks_exact(4).all(|p| p == CYAN),
        "replacement commit did not apply after its predecessor's fence"
    );
    client_a.wait(&mut a, "ordered releases", |events| {
        let at = |index| events.iter().rposition(|e| *e == Event::Release(index));
        matches!((at(0), at(1)), (Some(zero), Some(one)) if zero < one)
            && client_a.log.releases(0) == 3
    });
    assert_eq!(a.resource_usage().unwrap().dmabuf_pending_acquires, 0);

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
    assert!(resized.rgba.chunks_exact(4).all(|p| p == BLUE));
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
    assert!(survivor.rgba.chunks_exact(4).all(|p| p == YELLOW));
    assert_eq!(b.resource_usage().unwrap().dmabuf_buffers, 2);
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
            .flat_map(|frame| frame.rgba.chunks_exact(4))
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
