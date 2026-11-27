//! Exercise centered transients, independent placement and primary promotion.

// Rust guideline compliant 2026-10-07
use super::*;
use vivid_sdk::gui_wayland::Target;
#[derive(Default)]
pub(super) struct Windows {
    pub(super) compositor: Option<wl_compositor::WlCompositor>,
    pub(super) primary: Option<xdg_toplevel::XdgToplevel>,
    pub(super) additional: Option<Window>,
    pub(super) focus: Option<wl_surface::WlSurface>,
}
pub(super) struct Window {
    surface: wl_surface::WlSurface,
    pub(super) xdg: xdg_surface::XdgSurface,
    role: xdg_toplevel::XdgToplevel,
    green: u8,
}
impl Fixture {
    pub(super) fn draw_additional(&self, qh: &QueueHandle<Self>) {
        let window = self.windows.additional.as_ref().unwrap();
        self.draw_surface(
            qh,
            &window.surface,
            [24, 16],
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
                });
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
fn until(host: &mut WaylandHost, matches: impl Fn(&Frame) -> bool) -> Frame {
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
    until(&mut host, |f| color(f)[1] == 62);
    press(&mut other, peer.target, 30);
    until(&mut other, |f| color(f)[1] == 21);
}
