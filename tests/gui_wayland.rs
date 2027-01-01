//! Real native clients, independent displays, and presentation-qualified input.
#![cfg(all(feature = "gui-wayland", target_os = "linux"))]

// Rust guideline compliant 2026-10-07
use smithay::input::keyboard::xkb;
use std::{
    io::Write as _,
    os::fd::AsFd as _,
    os::unix::net::UnixStream,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use vivid_sdk::gui_wayland::{Frame, Input, WaylandHost};
use wayland_client::{
    Connection, Dispatch, Proxy as _, QueueHandle, WEnum, delegate_noop,
    protocol::{
        wl_buffer, wl_callback, wl_compositor, wl_keyboard, wl_pointer, wl_registry, wl_seat,
        wl_shm, wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// Reads a `WAYLAND_DEBUG` trace in libwayland 1.23's `interface#id` form.
///
/// libwayland 1.22 and earlier print `interface@id`; both are normalized.
fn read_trace(path: &std::path::Path) -> String {
    let raw = std::fs::read_to_string(path).unwrap();
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '@' && chars.peek().is_some_and(char::is_ascii_digit) {
            out.push('#');
        } else {
            out.push(c);
        }
    }
    out
}
#[cfg(feature = "gui-process")]
#[path = "support/gui_wayland_model.rs"]
mod model;
#[path = "support/gui_wayland_reuse.rs"]
mod reuse;
#[path = "support/gui_wayland_weston_drag.rs"]
mod weston_drag;
#[path = "support/gui_wayland_weston_editor.rs"]
mod weston_editor;
#[path = "support/gui_wayland_windows.rs"]
mod window_tests;

struct Client(Child);
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn client(host: &WaylandHost) -> Client {
    client_with(host, &[])
}
fn client_with(host: &WaylandHost, environment: &[(&str, &str)]) -> Client {
    Client(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "wayland_child_fixture",
                "--nocapture",
            ])
            .env("VIVID_TEST_WAYLAND_SOCKET", host.socket_path())
            .envs(environment.iter().copied())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
fn next(host: &mut WaylandHost) -> Frame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "Wayland client did not supply pixels"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn present(host: &mut WaylandHost, frame: &Frame) {
    assert!(host.presented(frame.id, frame.target));
}
fn color(frame: &Frame) -> [u8; 4] {
    frame.rgba[..4].try_into().unwrap()
}

#[test]
fn deferred_startup_dispatch_preserves_frame_callbacks_and_first_presentation() {
    let mut host = WaylandHost::new(64, 48).unwrap();
    host.set_active(true);
    let _owner = client(&host);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !host.is_mapped() {
        host.dispatch_without_frame().unwrap();
        assert!(
            Instant::now() < deadline,
            "native model startup did not map"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(host.input_target().is_none());
    for _ in 0..3 {
        host.dispatch_without_frame().unwrap();
    }
    let first = next(&mut host);
    assert_eq!(color(&first), [10, 20, 30, 255]);
    present(&mut host, &first);
    assert_eq!(color(&next(&mut host)), [11, 20, 30, 255]);
}

#[test]
fn private_displays_reject_foreign_and_stale_input_and_keep_peers_alive() {
    let mut first = WaylandHost::new(64, 48).unwrap();
    let mut second = WaylandHost::new(64, 48).unwrap();
    assert_ne!(first.socket_path(), second.socket_path());
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        std::fs::metadata(first.socket_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(first.runtime_directory())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let _first_client = client(&first);
    let _second_client = client(&second);
    let original = next(&mut first);
    let peer = next(&mut second);
    assert_eq!(original.id, peer.id);
    assert_ne!(original.target, peer.target);
    assert_eq!(original.logical_size, [64, 48]);
    assert_eq!(color(&original), [10, 20, 30, 255]);
    assert_eq!(
        &original.rgba[4..8],
        &peer.rgba[4..8],
        "fixture roots did not reuse protocol object IDs"
    );
    assert_ne!(original.rgba[4], 0);
    first.set_active(true);
    second.set_active(true);
    assert!(first.input_target().is_none());
    assert!(
        !first
            .input(
                original.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    assert!(!second.presented(original.id, original.target));
    present(&mut first, &original);
    present(&mut second, &peer);
    let after_callback = next(&mut first);
    let peer_callback = next(&mut second);
    assert_eq!(color(&after_callback), [11, 20, 30, 255]);
    assert_eq!(color(&peer_callback), [11, 20, 30, 255]);
    present(&mut first, &after_callback);
    present(&mut second, &peer_callback);
    assert!(
        !first
            .input(
                peer.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    assert!(
        first
            .input(
                original.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    assert!(
        !first
            .input(
                original.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap(),
        "repeats must not become presses"
    );
    let pressed = next(&mut first);
    assert_eq!(color(&pressed), [11, 21, 30, 255]);
    present(&mut first, &pressed);
    first.set_active(false);
    let released = next(&mut first);
    assert_eq!(color(&released), [11, 21, 31, 255]);
    present(&mut first, &released);
    assert!(first.input_target().is_none());
    first.set_active(true);
    assert!(
        first
            .input(original.target, Input::Motion { x: 1., y: 2. })
            .unwrap()
    );
    assert!(
        first
            .input(
                original.target,
                Input::Button {
                    code: 0x110,
                    pressed: true
                }
            )
            .unwrap()
    );
    let clicked = next(&mut first);
    assert_eq!(color(&clicked), [200, 21, 31, 255]);
    present(&mut first, &clicked);
    first.set_active(false);
    let cancelled = next(&mut first);
    assert_eq!(
        color(&cancelled),
        [200, 21, 31, 255],
        "focus loss activated a release-based widget"
    );
    present(&mut first, &cancelled);
    first.set_active(true);
    first.resize(100, 80).unwrap();
    assert!(
        !first
            .input(
                original.target,
                Input::Key {
                    code: 30,
                    pressed: false
                }
            )
            .unwrap()
    );
    assert!(!first.presented(clicked.id, clicked.target));
    let resized = next(&mut first);
    assert_eq!(resized.logical_size, [100, 80]);
    assert_ne!(resized.target, original.target);
    assert!(first.input_target().is_none());
    present(&mut first, &resized);
    let resize_callback = next(&mut first);
    present(&mut first, &resize_callback);
    assert!(
        first
            .input(resized.target, Input::Motion { x: f64::NAN, y: 1. })
            .is_err()
    );
    assert!(
        first
            .input(resized.target, Input::Motion { x: 100., y: 1. })
            .is_err()
    );
    assert!(
        !first
            .input(
                original.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    for _ in 0..20 {
        assert!(
            second.dispatch().unwrap().is_none(),
            "another owner's input changed the peer"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        first
            .input(
                resized.target,
                Input::Key {
                    code: 31,
                    pressed: true
                }
            )
            .unwrap()
    );
    let remapped = next(&mut first);
    assert_eq!(remapped.logical_size, resized.logical_size);
    assert_ne!(
        remapped.target, resized.target,
        "unmap/remap reused old input authority"
    );
    assert!(first.input_target().is_none());
    assert!(
        !first
            .input(
                resized.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    present(&mut first, &remapped);
    let directory = first.runtime_directory().to_owned();
    drop(first);
    assert!(
        !directory.exists(),
        "private socket directory survived teardown"
    );
    assert!(
        second
            .input(
                peer.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    let survivor = next(&mut second);
    assert_eq!(color(&survivor), [11, 21, 30, 255]);
}

#[test]
fn clients_read_keys_through_the_desktops_keymap_and_modifiers() {
    let keymap = |layouts: &str| {
        xkb::Keymap::new_from_names(
            &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
            "evdev",
            "pc105",
            layouts,
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .unwrap()
    };
    let german = keymap("us,de");
    let text: std::sync::Arc<str> = german.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1).into();
    let mask = |name| 1 << german.mod_get_index(name);
    let (shift, caps) = (mask(xkb::MOD_NAME_SHIFT), mask(xkb::MOD_NAME_CAPS));
    let altgr = mask(xkb::MOD_NAME_ISO_LEVEL3_SHIFT);

    #[track_caller]
    fn types(host: &mut WaylandHost, code: u32, expected: char) {
        let (target, _) = host.input_target().unwrap();
        for pressed in [true, false] {
            assert!(host.input(target, Input::Key { code, pressed }).unwrap());
        }
        window_tests::until(host, |frame| {
            u32::from(color(frame)[1]) == u32::from(expected)
        });
    }
    let mut displays = [(), ()].map(|()| {
        let mut host = WaylandHost::new(64, 48).unwrap();
        host.set_active(true);
        let owner = client_with(&host, &[("VIVID_TEST_WAYLAND_KEYMAP", "1")]);
        let first = next(&mut host);
        present(&mut host, &first);
        types(&mut host, 26, '[');
        (host, owner)
    });
    let [(host, _), (peer, _)] = &mut displays;
    host.set_keymap(Some(&text)).unwrap();
    for (code, depressed, locked, layout, expected) in [
        (26, 0, 0, 1, 'ü'),
        (26, shift, 0, 1, 'Ü'),
        (26, 0, caps, 1, 'Ü'),
        (16, altgr, 0, 1, '@'),
        (21, 0, 0, 1, 'z'),
        (21, 0, 0, 0, 'y'),
        (16, altgr, 0, 1, '@'),
    ] {
        host.set_xkb_state(vivid_sdk::gui::XkbState {
            depressed,
            locked,
            layout,
            ..Default::default()
        });
        types(host, code, expected);
    }
    // A held modifier doesn't outlive activation, but the layout does.
    host.set_active(false);
    host.set_active(true);
    types(host, 16, 'q');
    types(host, 26, 'ü');
    assert!(host.set_keymap(Some(&"broken".into())).is_err());
    types(host, 12, 'ß');
    types(peer, 26, '[');
    host.set_keymap(None).unwrap();
    types(host, 12, '-');
}

#[test]
fn each_display_tells_its_own_client_how_to_repeat_a_held_key() {
    // The client paints its rate in green and its delay, in hundredths of a second, in blue.
    let mut displays = [(), ()].map(|()| {
        let mut host = WaylandHost::new(64, 48).unwrap();
        host.set_active(true);
        let owner = client_with(&host, &[("VIVID_TEST_WAYLAND_KEY_REPEAT", "1")]);
        window_tests::until(&mut host, |frame| color(frame)[1..3] == [25, 60]);
        (host, owner)
    });
    let [(changed, _), (peer, _)] = &mut displays;
    for (delay, interval, expected) in [
        (500, 33, [30, 50]),
        (500, 0, [0, 50]),
        (0, 0, [0, 0]),
        (250, 10, [100, 25]),
    ] {
        changed.set_key_repeat(
            Duration::from_millis(delay),
            Duration::from_millis(interval),
        );
        window_tests::until(changed, |frame| color(frame)[1..3] == expected);
    }
    for _ in 0..20 {
        if let Some(frame) = peer.dispatch().unwrap() {
            assert_eq!(color(&frame)[1..3], [25, 60], "peer setting changed");
            present(peer, &frame);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn invalid_extents_fail_before_opening_a_display() {
    for (width, height) in [(0, 1), (1, 0), (2049, 1), (u32::MAX, u32::MAX)] {
        assert!(WaylandHost::new(width, height).is_err());
    }
}

#[test]
fn configure_ack_with_unchanged_buffer_requires_new_presentation_and_target() {
    let mut host = WaylandHost::new(64, 48).unwrap();
    let _client = Client(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "wayland_child_fixture",
                "--nocapture",
            ])
            .env("VIVID_TEST_WAYLAND_SOCKET", host.socket_path())
            .env("VIVID_TEST_WAYLAND_KEEP_BUFFER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let initial = next(&mut host);
    host.set_active(true);
    present(&mut host, &initial);
    let original = next(&mut host);
    present(&mut host, &original);
    host.resize(100, 80).unwrap();
    assert!(host.input_target().is_none());
    let fresh = next(&mut host);
    assert_eq!(fresh.rgba, original.rgba);
    assert_eq!(
        fresh.logical_size,
        [64, 48],
        "the client may ignore an advisory size"
    );
    assert_ne!(fresh.target, original.target);
    assert!(host.input_target().is_none());
    assert!(
        !host
            .input(
                original.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    present(&mut host, &fresh);
    assert_eq!(host.input_target().unwrap().0, fresh.target);
}

#[test]
fn resize_releases_presented_old_frame_callbacks_without_rearming_old_input() {
    let mut host = WaylandHost::new(64, 48).unwrap();
    let _client = Client(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "wayland_child_fixture",
                "--nocapture",
            ])
            .env("VIVID_TEST_WAYLAND_SOCKET", host.socket_path())
            .env("VIVID_TEST_WAYLAND_WAIT_FRAME", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let original = next(&mut host);
    host.set_active(true);
    host.resize(100, 80).unwrap();
    assert!(
        !host.presented(original.id, original.target),
        "old presentation cannot rearm geometry"
    );
    assert!(
        !host
            .input(
                original.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    // This client acknowledges configure but waits for the old frame callback
    // before drawing. Dropping that callback deadlocks ordinary resize.
    let resized = next(&mut host);
    assert_eq!(resized.logical_size, [100, 80]);
    assert_ne!(original.target, resized.target);
    assert_eq!(color(&resized)[0], 11, "old callback was not delivered");
    assert!(host.input_target().is_none());
    present(&mut host, &resized);
    assert!(host.input_target().is_some());
}

#[test]
fn oversized_native_client_is_disconnected_without_retiring_its_peer() {
    let mut first = WaylandHost::new(64, 48).unwrap();
    let mut second = WaylandHost::new(64, 48).unwrap();
    let mut bad = Client(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "wayland_child_fixture",
                "--nocapture",
            ])
            .env("VIVID_TEST_WAYLAND_SOCKET", first.socket_path())
            .env("VIVID_TEST_WAYLAND_OVERSIZE", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let _peer = client(&second);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(first.dispatch().unwrap().is_none());
        if bad.0.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "oversized client stayed connected"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    let frame = next(&mut second);
    second.set_active(true);
    present(&mut second, &frame);
    assert!(
        second
            .input(
                frame.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
}

#[test]
#[ignore = "child process fixture invoked by the native display regression"]
fn wayland_child_fixture() {
    let socket = std::env::var_os("VIVID_TEST_WAYLAND_SOCKET").expect("child socket");
    let connection = Connection::from_socket(UnixStream::connect(socket).unwrap()).unwrap();
    let mut queue = connection.new_event_queue();
    let qh = queue.handle();
    connection.display().get_registry(&qh, ());
    let mut state = Fixture::new();
    loop {
        if queue.blocking_dispatch(&mut state).is_err() {
            break;
        }
    }
}

struct Fixture {
    reusable: Option<reuse::Buffer>,
    windows: window_tests::Windows,
    surface: Option<wl_surface::WlSurface>,
    shm: Option<wl_shm::WlShm>,
    shell: Option<xdg_wm_base::XdgWmBase>,
    xdg: Option<xdg_surface::XdgSurface>,
    size: [u32; 2],
    color: [u8; 4],
    configured_once: bool,
    pointer: (f64, f64),
    xkb: Option<xkb::State>,
}
impl Fixture {
    fn new() -> Self {
        Self {
            reusable: None,
            windows: Default::default(),
            surface: None,
            shm: None,
            shell: None,
            xdg: None,
            size: [64, 48],
            color: [10, 20, 30, 255],
            configured_once: false,
            pointer: (-1., -1.),
            xkb: None,
        }
    }

    fn setup(&mut self, qh: &QueueHandle<Self>) {
        if self.xdg.is_none()
            && let (Some(surface), Some(shell)) = (&self.surface, &self.shell)
        {
            let xdg = shell.get_xdg_surface(surface, qh, ());
            self.windows.primary = Some(xdg.get_toplevel(qh, ()));
            self.xdg = Some(xdg);
            surface.commit();
        }
    }
    fn draw(&mut self, qh: &QueueHandle<Self>, callback: bool) {
        if std::env::var_os("VIVID_TEST_WAYLAND_REUSE").is_some() {
            reuse::configure(self, qh);
            return;
        }
        let (width, height) = if std::env::var_os("VIVID_TEST_WAYLAND_OVERSIZE").is_some() {
            (4096, 1)
        } else {
            (self.size[0], self.size[1])
        };
        self.draw_surface(
            qh,
            self.surface.as_ref().unwrap(),
            [width, height],
            self.color,
            callback,
        );
    }
    fn draw_surface(
        &self,
        qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        [width, height]: [u32; 2],
        color: [u8; 4],
        callback: bool,
    ) {
        let bytes = width as usize * height as usize * 4;
        let mut file = tempfile::tempfile().unwrap();
        let pixel = [color[2], color[1], color[0], color[3]];
        let mut pixels = pixel.repeat(bytes / 4);
        let protocol_id = surface.id().protocol_id().to_le_bytes();
        // Distinguish full server identity from a client's reused object IDs.
        pixels[4..8].copy_from_slice(&[protocol_id[2], protocol_id[1], protocol_id[0], 255]);
        file.write_all(&pixels).unwrap();
        let pool = self
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), bytes as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            width as i32 * 4,
            wl_shm::Format::Argb8888,
            qh,
            (),
        );
        pool.destroy();
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, width as i32, height as i32);
        if callback {
            surface.frame(qh, ());
        }
        surface.commit();
    }
}
impl Dispatch<wl_registry::WlRegistry, ()> for Fixture {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => {
                    let compositor = registry.bind::<wl_compositor::WlCompositor, _, _>(
                        name,
                        version.min(4),
                        qh,
                        (),
                    );
                    state.surface = Some(compositor.create_surface(qh, ()));
                    state.windows.compositor = Some(compositor);
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind(name, 1, qh, ()));
                }
                "xdg_wm_base" => {
                    state.shell = Some(registry.bind(name, version.min(4), qh, ()));
                }
                "wl_seat" => {
                    state.windows.seat = Some(registry.bind(name, version.min(5), qh, ()));
                }
                _ => (),
            }
            state.setup(qh);
        }
    }
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Fixture {
    fn event(
        _: &mut Self,
        shell: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for Fixture {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            if std::mem::take(&mut state.windows.activation_only) && state.configured_once {
                return;
            }
            if let Some(window) = &state.windows.additional
                && &window.xdg == surface
            {
                state.draw_additional(qh);
                return;
            }
            if state.configured_once && std::env::var_os("VIVID_TEST_WAYLAND_KEEP_BUFFER").is_some()
            {
                state.surface.as_ref().unwrap().commit();
                return;
            }
            if !state.configured_once || std::env::var_os("VIVID_TEST_WAYLAND_WAIT_FRAME").is_none()
            {
                state.draw(qh, true);
            }
            state.configured_once = true;
        }
    }
}
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for Fixture {
    fn event(
        state: &mut Self,
        role: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let (width, height, states) = match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => (width, height, states),
            xdg_toplevel::Event::ConfigureBounds {
                width: 64,
                height: 48,
            } => {
                state.windows.bounded.push(role.clone());
                return;
            }
            _ => return,
        };
        let size = (width > 0 && height > 0).then_some([width as u32, height as u32]);
        let additional = (state.windows.additional.as_ref())
            .filter(|window| &window.role == role)
            .map(|window| window.size);
        let resized = size.is_some_and(|size| size != additional.unwrap_or(state.size));
        let states = state.windows.states(role, &states, resized);
        let (current, green) = match &mut state.windows.additional {
            Some(window) if &window.role == role => (&mut window.size, &mut window.green),
            _ => (&mut state.size, &mut state.color[1]),
        };
        *current = size.unwrap_or(*current);
        if std::env::var_os("VIVID_TEST_WAYLAND_STATES").is_some() {
            assert!(state.windows.bounded.contains(role));
            *green = states;
            state.windows.activation_only = false;
        }
    }
}
impl Dispatch<wl_seat::WlSeat, ()> for Fixture {
    fn event(
        _: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            if capabilities.contains(wl_seat::Capability::Keyboard) {
                seat.get_keyboard(qh, ());
            }
            if capabilities.contains(wl_seat::Capability::Pointer) {
                seat.get_pointer(qh, ());
            }
        }
    }
}
impl Fixture {
    /// Paints the Latin-1 code of each typed character in green, as a real client decodes it.
    fn typed(&mut self, event: wl_keyboard::Event, qh: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Keymap { fd, size, .. } => {
                let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                // SAFETY: The server transferred this read-only keymap and its length.
                let keymap = unsafe {
                    xkb::Keymap::new_from_fd(
                        &context,
                        fd,
                        size as usize,
                        xkb::KEYMAP_FORMAT_TEXT_V1,
                        xkb::KEYMAP_COMPILE_NO_FLAGS,
                    )
                };
                self.xkb = Some(xkb::State::new(&keymap.unwrap().unwrap()));
            }
            wl_keyboard::Event::Modifiers {
                mods_depressed,
                mods_latched,
                mods_locked,
                group,
                ..
            } => {
                let xkb = self.xkb.as_mut().unwrap();
                xkb.update_mask(mods_depressed, mods_latched, mods_locked, 0, 0, group);
            }
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                let text = self.xkb.as_ref().unwrap().key_get_utf8((key + 8).into());
                self.color[1] = u8::try_from(u32::from(text.chars().next().unwrap())).unwrap();
                self.draw(qh, false);
            }
            _ => (),
        }
    }
}
impl Dispatch<wl_keyboard::WlKeyboard, ()> for Fixture {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if std::env::var_os("VIVID_TEST_WAYLAND_KEYMAP").is_some() {
            state.typed(event, qh);
            return;
        }
        if let wl_keyboard::Event::RepeatInfo { rate, delay } = event
            && std::env::var_os("VIVID_TEST_WAYLAND_KEY_REPEAT").is_some()
        {
            (state.color[1], state.color[2]) = (rate as u8, (delay / 10) as u8);
            if state.configured_once {
                state.draw(qh, false);
            }
        }
        if let wl_keyboard::Event::Enter { ref surface, .. } = event {
            state.windows.focus = Some(surface.clone());
        }
        if let wl_keyboard::Event::Key {
            key: key @ (34..=36),
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
            && let Some(buffer) = &state.reusable
        {
            buffer.paint(state.surface.as_ref().unwrap(), key);
            return;
        }
        if let wl_keyboard::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
            && state.window_command(qh, key)
        {
            return;
        }
        if let wl_keyboard::Event::Key {
            key: 31,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
        {
            let surface = state.surface.as_ref().unwrap();
            surface.attach(None, 0, 0);
            surface.commit();
        }
        if let wl_keyboard::Event::Key {
            key: 30,
            state: WEnum::Value(key_state),
            ..
        } = event
        {
            match key_state {
                wl_keyboard::KeyState::Pressed => state.color[1] += 1,
                wl_keyboard::KeyState::Released => state.color[2] += 1,
                _ => (),
            }
            state.draw(qh, false);
        }
    }
}
impl Dispatch<wl_pointer::WlPointer, ()> for Fixture {
    fn event(
        state: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface_x,
                surface_y,
                ..
            }
            | wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => state.pointer = (surface_x, surface_y),
            wl_pointer::Event::Leave { .. } => {
                state.pointer = (-1., -1.);
                if state.windows.interaction != 0
                    && let Some(window) = &mut state.windows.additional
                {
                    window.green = window.green.saturating_add(1);
                    state.draw_additional(qh);
                }
            }
            _ => (),
        }
        if let wl_pointer::Event::Button {
            state: WEnum::Value(button),
            serial,
            ..
        } = event
        {
            if button == wl_pointer::ButtonState::Pressed {
                if let Some(window) = &state.windows.additional {
                    let seat = state.windows.seat.as_ref().unwrap();
                    match state.windows.interaction {
                        49 => window.role._move(seat, serial),
                        50 => window
                            .role
                            .resize(seat, serial, xdg_toplevel::ResizeEdge::TopLeft),
                        51 => window.role._move(seat, serial.wrapping_sub(1)),
                        _ => (),
                    }
                }
                state.color[0] = 200;
            } else if state.pointer.0 >= 0.
                && state.pointer.1 >= 0.
                && state.pointer.0 < f64::from(state.size[0])
                && state.pointer.1 < f64::from(state.size[1])
            {
                state.color[0] = 201;
            }
            state.draw(qh, false);
        }
    }
}
impl Dispatch<wl_buffer::WlBuffer, ()> for Fixture {
    fn event(
        _: &mut Self,
        buffer: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for Fixture {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.color[0] += 1;
            state.draw(
                qh,
                std::env::var_os("VIVID_TEST_WAYLAND_WAIT_FRAME").is_some(),
            );
        }
    }
}
delegate_noop!(Fixture: ignore wl_compositor::WlCompositor);
delegate_noop!(Fixture: ignore wl_surface::WlSurface);
delegate_noop!(Fixture: ignore wl_shm::WlShm);
delegate_noop!(Fixture: ignore wl_shm_pool::WlShmPool);

/// Run explicitly on a Linux host with the Weston demonstration clients installed.
#[test]
#[ignore = "requires an installed weston-stacking executable"]
fn weston_stacking_maps_a_transient_and_preserves_an_independent_display() {
    let mut host = WaylandHost::new(640, 480).unwrap();
    let mut other = WaylandHost::new(64, 48).unwrap();
    host.set_active(true);
    other.set_active(true);
    let _other = client(&other);
    let peer = next(&mut other);
    present(&mut other, &peer);
    let callback = next(&mut other);
    present(&mut other, &callback);

    let trace = tempfile::NamedTempFile::new().unwrap();
    let mut weston = Client(
        Command::new("weston-stacking")
            .env("WAYLAND_DISPLAY", host.socket_path())
            .env("XDG_RUNTIME_DIR", host.runtime_directory())
            .env("WAYLAND_DEBUG", "client")
            .stdout(Stdio::null())
            .stderr(Stdio::from(trace.reopen().unwrap()))
            .spawn()
            .unwrap(),
    );
    let base = next(&mut host);
    present(&mut host, &base);
    for pressed in [true, false] {
        assert!(
            host.input(base.target, Input::Key { code: 20, pressed })
                .unwrap()
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(weston.0.try_wait().unwrap().is_none());
        if let Some(frame) = host.dispatch().unwrap() {
            present(&mut host, &frame);
            if frame.target != base.target && frame.rgba != base.rgba {
                let protocol = read_trace(trace.path());
                if protocol.contains(".set_parent(") {
                    assert!(!protocol.contains(".close()"));
                    assert!(
                        !host
                            .input(
                                base.target,
                                Input::Key {
                                    code: 30,
                                    pressed: true
                                }
                            )
                            .unwrap()
                    );
                    window_tests::exercise_weston_decorations(&mut host, trace.path(), &frame);
                    break;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "Weston did not present its transient window"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    drop(weston);
    while host.input_target().is_some() {
        if let Some(frame) = host.dispatch().unwrap() {
            present(&mut host, &frame);
        }
        assert!(
            Instant::now() < deadline,
            "disconnected windows retained input"
        );
    }
    assert!(
        other
            .input(
                callback.target,
                Input::Key {
                    code: 30,
                    pressed: true
                }
            )
            .unwrap()
    );
    assert_eq!(color(&next(&mut other))[1], 21);
}
