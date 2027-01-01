//! Exercise centered transients, independent placement and primary promotion.

// Rust guideline compliant 2026-10-07
use super::*;
use vivid_sdk::gui_wayland::Target;
#[derive(Default)]
pub(super) struct Windows {
    pub(super) compositor: Option<wl_compositor::WlCompositor>,
    pub(super) primary: Option<xdg_toplevel::XdgToplevel>,
    pub(super) additional: Option<Window>,
    pub(super) seat: Option<wl_seat::WlSeat>,
    pub(super) interaction: u32,
    pub(super) focus: Option<wl_surface::WlSurface>,
    active: Option<xdg_toplevel::XdgToplevel>,
    /// Windows told that the pane has 64×48 pixels of room.
    pub(super) bounded: Vec<xdg_toplevel::XdgToplevel>,
    /// The latest configure changed nothing but which window is active.
    pub(super) activation_only: bool,
}
pub(super) struct Window {
    surface: wl_surface::WlSurface,
    pub(super) xdg: xdg_surface::XdgSurface,
    pub(super) role: xdg_toplevel::XdgToplevel,
    pub(super) size: [u32; 2],
    pub(super) green: u8,
}
impl Windows {
    /// Records a window's states and returns them as a bit set, lowest value first.
    pub(super) fn states(
        &mut self,
        role: &xdg_toplevel::XdgToplevel,
        states: &[u8],
        resized: bool,
    ) -> u8 {
        let bits = (states.as_chunks().0.iter())
            .map(|state| 1 << (u32::from_ne_bytes(*state) - 1))
            .sum();
        let active = bits & ACTIVATED != 0;
        let changed = active != (self.active.as_ref() == Some(role));
        if changed {
            self.active = active.then(|| role.clone());
        }
        self.activation_only = changed && !resized;
        bits
    }
}
const ACTIVATED: u8 = 1 << 3;
const MAXIMIZED: u8 = 1;
impl Fixture {
    pub(super) fn draw_additional(&self, qh: &QueueHandle<Self>) {
        let window = self.windows.additional.as_ref().unwrap();
        self.draw_surface(
            qh,
            &window.surface,
            window.size,
            [160, window.green, 15, 255],
            false,
        );
    }
    pub(super) fn window_command(&mut self, qh: &QueueHandle<Self>, key: u32) -> bool {
        match key {
            20 if self.windows.additional.is_none() => {
                let surface = self
                    .windows
                    .compositor
                    .as_ref()
                    .unwrap()
                    .create_surface(qh, ());
                let xdg = self
                    .shell
                    .as_ref()
                    .unwrap()
                    .get_xdg_surface(&surface, qh, ());
                let role = xdg.get_toplevel(qh, ());
                role.set_parent(self.windows.primary.as_ref());
                surface.commit();
                self.windows.additional = Some(Window {
                    surface,
                    xdg,
                    role,
                    green: 60,
                    size: [24, 16],
                });
            }
            49..=51 => {
                self.windows.interaction = key;
                if key == 50
                    && let Some(window) = &self.windows.additional
                {
                    window.role.set_min_size(10, 8);
                    window.role.set_max_size(40, 24);
                    window.surface.commit();
                }
            }
            19 => {
                let Some(window) = &self.windows.additional else {
                    return false;
                };
                window.role.set_parent(None);
                window.surface.commit();
            }
            32 if self.windows.additional.is_some() => {
                self.windows.primary.take().unwrap().destroy();
                self.xdg.take().unwrap().destroy();
                self.surface.take().unwrap().destroy();
            }
            33 => {
                let Some(window) = &mut self.windows.additional else {
                    return false;
                };
                if self.windows.focus.as_ref() == Some(&window.surface) {
                    window.green += 1;
                    self.draw_additional(qh);
                } else {
                    self.color[1] += 1;
                    self.draw(qh, false);
                }
            }
            _ => return false,
        }
        true
    }
}
fn press(host: &mut WaylandHost, target: Target, code: u32) {
    for pressed in [true, false] {
        assert!(host.input(target, Input::Key { code, pressed }).unwrap());
    }
}
fn at(frame: &Frame, x: u32, y: u32) -> [u8; 4] {
    let off = ((y * frame.width + x) * 4) as usize;
    frame.rgba[off..off + 4].try_into().unwrap()
}
#[track_caller]
pub(super) fn until(host: &mut WaylandHost, matches: impl Fn(&Frame) -> bool) -> Frame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            present(host, &frame);
            if matches(&frame) {
                return frame;
            }
        }
        assert!(
            Instant::now() < deadline,
            "expected window pixels did not appear"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}
#[test]
fn windows_learn_which_one_is_active_and_that_the_root_fills_its_pane() {
    let start = || {
        let mut host = WaylandHost::new(64, 48).unwrap();
        let client = client_with(&host, &[("VIVID_TEST_WAYLAND_STATES", "1")]);
        let frame = until(&mut host, |f| color(f)[1] == MAXIMIZED);
        (host, client, frame)
    };
    let (mut host, _client, primary) = start();
    let (mut other, _peer, peer) = start();
    assert_eq!(primary.id, peer.id, "owners should reuse local frame IDs");
    host.set_active(true);
    let active = until(&mut host, |f| color(f)[1] == MAXIMIZED | ACTIVATED);
    // A second window takes focus, and only the root fills the pane.
    press(&mut host, active.target, 20);
    until(&mut host, |f| {
        color(f)[1] == MAXIMIZED && at(f, 20, 16)[..2] == [160, ACTIVATED]
    });
    host.set_active(false);
    until(&mut host, |f| {
        color(f)[1] == MAXIMIZED && at(f, 20, 16)[..2] == [160, 0]
    });
    assert!(
        other.dispatch().unwrap().is_none(),
        "another display changed state"
    );
    other.set_active(true);
    until(&mut other, |f| color(f)[1] == MAXIMIZED | ACTIVATED);
}
#[test]
fn remapped_parent_geometry_focus_and_primary_promotion_preserve_the_peer() {
    let mut host = WaylandHost::new(64, 48).unwrap();
    let mut other = WaylandHost::new(64, 48).unwrap();
    host.set_active(true);
    other.set_active(true);
    let _client = client(&host);
    let _peer = client(&other);
    let primary = until(&mut host, |f| color(f)[0] == 11);
    let peer = until(&mut other, |f| color(f)[0] == 11);
    assert_eq!(at(&primary, 1, 0), at(&peer, 1, 0));
    press(&mut host, primary.target, 20);
    let centered = until(&mut host, |f| at(f, 20, 16)[0] == 160);
    assert_eq!(at(&centered, 19, 16)[0], 11);
    assert_eq!(at(&centered, 43, 31)[0], 160);
    assert_eq!(at(&centered, 44, 31)[0], 11);
    assert_ne!(centered.target, primary.target);
    press(&mut host, centered.target, 33);
    let focused = until(&mut host, |f| at(f, 20, 16)[1] == 61);
    press(&mut host, focused.target, 19);
    let independent = until(&mut host, |f| at(f, 16, 16)[0] == 160);
    assert_eq!(at(&independent, 40, 16)[0], 11);
    assert!(
        host.input(independent.target, Input::Motion { x: 2., y: 2. })
            .unwrap()
    );
    for pressed in [true, false] {
        assert!(
            host.input(independent.target, Input::Button { code: 272, pressed })
                .unwrap()
        );
    }
    press(&mut host, independent.target, 33);
    let changed = until(&mut host, |f| color(f)[1] == 21);
    assert_eq!(at(&changed, 16, 16)[1], 61);
    press(&mut host, changed.target, 32);
    let promoted = until(&mut host, |f| f.logical_size == [24, 16]);
    assert_eq!(color(&promoted), [160, 61, 15, 255]);
    assert!(
        !host
            .input(
                changed.target,
                Input::Key {
                    code: 33,
                    pressed: true
                }
            )
            .unwrap()
    );
    press(&mut host, promoted.target, 33);
    // The promoted window is told to fill the pane.
    until(&mut host, |f| {
        color(f)[1] == 62 && f.logical_size == [64, 48]
    });
    press(&mut other, peer.target, 30);
    until(&mut other, |f| color(f)[1] == 21);
}

fn point(host: &mut WaylandHost, target: Target, x: f64, y: f64) {
    assert!(host.input(target, Input::Motion { x, y }).unwrap());
}
fn button(host: &mut WaylandHost, target: Target, pressed: bool) {
    assert!(
        host.input(target, Input::Button { code: 272, pressed })
            .unwrap()
    );
}

#[test]
fn interactive_move_resize_requires_the_pressed_window_and_preserves_its_peer() {
    let mut host = WaylandHost::new(64, 48).unwrap();
    let mut peer = WaylandHost::new(64, 48).unwrap();
    host.set_active(true);
    peer.set_active(true);
    let _a = client(&host);
    let _b = client(&peer);
    let open = |host: &mut WaylandHost| {
        let root = until(host, |f| color(f)[0] == 11);
        press(host, root.target, 20);
        until(host, |f| at(f, 20, 16)[0] == 160)
    };
    let original = open(&mut host);
    let independent = open(&mut peer);
    assert_eq!(at(&original, 21, 16), at(&independent, 21, 16));
    assert_ne!(original.target, independent.target);

    // An old serial under a live click does not transfer pointer ownership.
    press(&mut host, original.target, 51);
    point(&mut host, original.target, 22., 18.);
    button(&mut host, original.target, true);
    until(&mut host, |f| color(f)[0] == 200);
    point(&mut host, original.target, 24., 19.);
    button(&mut host, original.target, false);
    until(&mut host, |f| color(f)[0] == 201 && at(f, 20, 16)[0] == 160);

    press(&mut host, original.target, 49);
    point(&mut host, original.target, 22., 18.);
    button(&mut host, original.target, true);
    until(&mut host, |f| at(f, 20, 16)[1] == 61);
    assert!(
        !host
            .input(independent.target, Input::Motion { x: 63., y: 47. })
            .unwrap()
    );
    point(&mut host, original.target, 63., 47.);
    let moved = until(&mut host, |f| {
        at(f, 40, 32)[0] == 160 && at(f, 20, 16)[0] != 160
    });
    assert_eq!(at(&moved, 63, 47)[0], 160);
    assert_ne!(moved.target, original.target);
    button(&mut host, original.target, false);
    assert!(
        !host
            .input(original.target, Input::Motion { x: 2., y: 2. })
            .unwrap()
    );

    // A top-left resize anchors the bottom-right at (64,48).
    press(&mut host, moved.target, 50);
    point(&mut host, moved.target, 41., 33.);
    button(&mut host, moved.target, true);
    until(&mut host, |f| at(f, 40, 32)[1] == 62);
    point(&mut host, moved.target, 33., 29.);
    let intermediate = until(&mut host, |f| {
        at(f, 32, 28)[0] == 160 && at(f, 31, 28)[0] != 160
    });
    assert_eq!(at(&intermediate, 63, 47)[0], 160);
    for x in (0..33).rev() {
        point(&mut host, moved.target, f64::from(x), 3.);
    }
    let resized = until(&mut host, |f| {
        at(f, 24, 24)[0] == 160 && at(f, 23, 24)[0] != 160
    });
    assert_eq!(at(&resized, 63, 47)[0], 160);
    // Revocation balances held input; reactivation cannot resume the capture.
    host.set_active(false);
    assert!(
        !host
            .input(moved.target, Input::Motion { x: 1., y: 1. })
            .unwrap()
    );
    host.set_active(true);
    assert!(
        !host
            .input(
                moved.target,
                Input::Button {
                    code: 272,
                    pressed: false
                }
            )
            .unwrap()
    );
    point(&mut host, resized.target, 2., 2.);
    press(&mut host, resized.target, 33);
    until(&mut host, |f| {
        at(f, 24, 24)[1] >= 63 && at(f, 23, 24)[0] != 160
    });
    press(&mut peer, independent.target, 33);
    let live = until(&mut peer, |f| at(f, 20, 16)[1] == 61);
    assert_eq!(at(&live, 19, 16)[0], 11);
}

pub(super) fn exercise_weston_decorations(
    host: &mut WaylandHost,
    trace: &std::path::Path,
    transient: &Frame,
) {
    // Weston 14's 300px SHM buffer includes 32px of CSD shadow on every edge.
    // Its 236px client window centers at (202,122) in the maximized main window.
    // It turns a brighter, yellower green when active. The main window is olive.
    let green = |f: &Frame, x, y| {
        let pixel = at(f, x, y);
        pixel[1] > 50 && pixel[0] < pixel[1] / 4 * 3 && pixel[2] < pixel[1] / 4
    };
    assert!(green(transient, 210, 348));
    fn wait_for_request(host: &mut WaylandHost, trace: &std::path::Path, request: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(frame) = host.dispatch().unwrap() {
                present(host, &frame);
            }
            let events = read_trace(trace);
            let mut after_request = events
                .lines()
                .skip_while(|line| !(line.contains("xdg_toplevel#") && line.contains(request)));
            if after_request.any(|line| line.contains("wl_pointer#") && line.contains(".leave(")) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "Weston did not start {request}, recent events: {}",
                events
                    .lines()
                    .filter(|l| l.contains("wl_pointer") || l.contains("xdg_toplevel"))
                    .rev()
                    .take(36)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    // The toolkit compares the first title press against a zero timestamp
    // when detecting a double-click (maximize). Advance beyond the interval.
    std::thread::sleep(Duration::from_millis(500));
    point(host, transient.target, 278., 133.);
    button(host, transient.target, true);
    wait_for_request(host, trace, ".move(");
    point(host, transient.target, 318., 153.);
    let moved = until(host, |f| !green(f, 210, 348) && green(f, 250, 368));
    button(host, transient.target, false);
    std::thread::sleep(Duration::from_millis(500));
    point(host, moved.target, 477., 377.);
    button(host, moved.target, true);
    wait_for_request(host, trace, ".resize(");
    point(host, moved.target, 517., 407.);
    let resized = until(host, |f| green(f, 498, 388));
    button(host, moved.target, false);
    assert_ne!(resized.target, moved.target);
    let events = read_trace(trace);
    assert!(events.contains(".configure(276, 266,"));
    assert!(events.contains(".set_window_geometry(32, 32, 276, 266)"));
}
