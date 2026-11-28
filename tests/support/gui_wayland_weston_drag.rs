//! Installed Weston data-device and SHM drag-icon acceptance.

// Rust guideline compliant 2026-10-07
use super::*;
use vivid_sdk::{
    gui_host::clipboard,
    gui_wayland::{CursorImage, Target},
};

fn pump(host: &mut WaylandHost, until: impl Fn(&Frame) -> bool) -> Frame {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            present(host, &frame);
            if until(&frame) {
                return frame;
            }
        }
        assert!(
            Instant::now() < deadline,
            "Weston did not render the expected drag state"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn wait_protocol(
    host: &mut WaylandHost,
    trace: &tempfile::NamedTempFile,
    needle: &str,
) -> Option<Frame> {
    let mut last = None;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            present(host, &frame);
            last = Some(frame);
        }
        let trace = std::fs::read_to_string(trace.path()).unwrap();
        assert!(
            !trace.contains("wl_display#1.error("),
            "Weston received a protocol error"
        );
        if protocol(&trace, needle) {
            return last;
        }
        assert!(Instant::now() < deadline, "Weston did not report {needle}");
        std::thread::sleep(Duration::from_millis(2));
    }
}
fn protocol(trace: &str, event: &str) -> bool {
    trace.lines().any(|line| {
        let Some((interface, method)) = event.split_once('.') else {
            return line.contains(event);
        };
        line.contains(&format!("{interface}#")) && line.contains(&format!(".{method}"))
    })
}
fn flower(frame: &Frame, offset: u32) -> Option<(f64, f64)> {
    // Weston 14 starts with an alternating grid. Locate a colored petal
    // inside the middle flower; the adjacent cell to its right is empty.
    (150..220.min(frame.height)).find_map(|y| {
        (200 + offset..(265 + offset).min(frame.width)).find_map(|x| {
            let at = (y * frame.width + x) as usize * 4;
            let rgb = &frame.rgba[at..at + 3];
            (rgb.iter().any(|c| *c > 90)).then_some((f64::from(x), f64::from(y)))
        })
    })
}
fn input(host: &mut WaylandHost, target: Target, event: Input) {
    assert!(host.input(target, event).unwrap());
}
#[test]
#[ignore = "requires an installed Weston 14 weston-dnd executable"]
fn weston_drag_icon_is_presented_and_focus_loss_cancels_its_source() {
    exercise_weston(true);
}
#[test]
#[ignore = "requires an installed Weston 14 weston-dnd executable"]
fn weston_drops_a_flower_and_completes_its_native_transfer() {
    exercise_weston(false);
}
fn exercise_weston(cancel: bool) {
    let mut peer = WaylandHost::new(64, 48).unwrap();
    let _peer = client(&peer);
    peer.set_active(true);
    let untouched = pump(&mut peer, |f| color(f)[0] == 11);
    let (_platform, client) = clipboard::Host::with_file_lists(false);
    let mut host = WaylandHost::with_clipboard(480, 320, client).unwrap();
    host.set_active(true);
    let trace = tempfile::NamedTempFile::new().unwrap();
    let mut weston = Client(
        Command::new("weston-dnd")
            .env("WAYLAND_DISPLAY", host.socket_path())
            .env("XDG_RUNTIME_DIR", host.runtime_directory())
            .env("WAYLAND_DEBUG", "client")
            .stdout(Stdio::null())
            .stderr(Stdio::from(trace.reopen().unwrap()))
            .spawn()
            .unwrap(),
    );
    let base = pump(&mut host, |f| flower(f, 0).is_some());
    let (x, y) = flower(&base, 0).unwrap();
    input(&mut host, base.target, Input::Motion { x, y });
    input(
        &mut host,
        base.target,
        Input::Button {
            code: 272,
            pressed: true,
        },
    );
    let drag = pump(
        &mut host,
        |f| matches!(&f.cursor, CursorImage::Surface(icon) if icon.rgba.as_chunks::<4>().0.iter().any(|rgba| rgba[3] != 0)),
    );
    let _ = wait_protocol(&mut host, &trace, "wl_data_device.start_drag(");
    input(&mut host, drag.target, Input::Motion { x: x + 80., y });
    let _ = wait_protocol(&mut host, &trace, "wl_data_device.enter(");
    if cancel {
        host.set_active(false);
        let _ = wait_protocol(&mut host, &trace, "wl_data_source.cancelled()");
        assert!(host.input_target().is_none());
    } else {
        let _ = wait_protocol(&mut host, &trace, "wl_data_offer.set_actions(");
        input(
            &mut host,
            drag.target,
            Input::Button {
                code: 272,
                pressed: false,
            },
        );
        let at_destination = |f: &Frame| flower(f, 0).is_none() && flower(f, 80).is_some();
        let moved = wait_protocol(&mut host, &trace, "wl_data_source.dnd_finished()")
            .filter(at_destination)
            .unwrap_or_else(|| pump(&mut host, at_destination));
        assert_eq!(moved.target, drag.target);
    }
    assert!(weston.0.try_wait().unwrap().is_none());
    let log = std::fs::read_to_string(trace.path()).unwrap();
    assert!(protocol(
        &log,
        "wl_data_source.offer(\"text/plain;charset=utf-8\")"
    ));
    assert_eq!(
        protocol(&log, "wl_data_source.dnd_drop_performed()"),
        !cancel
    );
    if !cancel {
        assert!(protocol(
            &log,
            "wl_data_source.send(\"application/x-wayland-dnd-flower\""
        ));
    }
    assert!(
        peer.input(
            untouched.target,
            Input::Key {
                code: 30,
                pressed: true
            }
        )
        .unwrap()
    );
    pump(&mut peer, |f| color(f)[1] == 21);
}
