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
        let trace = read_trace(trace.path());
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
    let log = read_trace(trace.path());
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

const FLOWER: &str = "application/x-wayland-dnd-flower";

/// Starts one Weston drag display; returns the host, its trace and first frame.
fn weston_display(
    active: bool,
) -> (
    WaylandHost,
    tempfile::NamedTempFile,
    Client,
    clipboard::Host,
    Frame,
) {
    let (platform, client) = clipboard::Host::with_file_lists(false);
    let mut host = WaylandHost::with_clipboard(480, 320, client).unwrap();
    host.set_active(active);
    let trace = tempfile::NamedTempFile::new().unwrap();
    let weston = Client(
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
    (host, trace, weston, platform, base)
}

#[test]
#[ignore = "requires an installed Weston weston-dnd executable"]
fn weston_carries_a_flower_into_another_display_as_a_copy() {
    exercise_carried(false, false);
}
#[test]
#[ignore = "requires an installed Weston weston-dnd executable"]
fn a_carried_drop_survives_activation_and_later_focus_loss() {
    exercise_carried(false, true);
}
#[test]
#[ignore = "requires an installed Weston weston-dnd executable"]
fn a_carried_weston_drag_withdrawn_before_its_drop_changes_neither_display() {
    exercise_carried(true, false);
}
fn exercise_carried(withdraw: bool, activate: bool) {
    let (mut a, trace_a, mut weston_a, _pa, base_a) = weston_display(true);
    let (mut b, trace_b, mut weston_b, _pb, base_b) = weston_display(false);
    let (x, y) = flower(&base_a, 0).unwrap();
    input(&mut a, base_a.target, Input::Motion { x, y });
    input(
        &mut a,
        base_a.target,
        Input::Button {
            code: 272,
            pressed: true,
        },
    );
    let _ = wait_protocol(&mut a, &trace_a, "wl_data_device.start_drag(");
    let types = a.drag_mime_types().expect("exported drag types");
    assert!(types.iter().any(|mime| mime == FLOWER), "{types:?}");
    // The pointer leaves A; the drag continues over B's empty cell.
    input(&mut a, base_a.target, Input::Leave);
    let (bx, by) = flower(&base_b, 0).map(|(x, y)| (x + 80., y)).unwrap();
    assert!(b.begin_foreign_drag(base_b.target, bx, by, &types).unwrap());
    let _ = wait_protocol(&mut b, &trace_b, "wl_data_device.enter(");
    let deadline = Instant::now() + Duration::from_secs(5);
    while b.foreign_drag().and_then(|drag| drag.accepted).is_none() {
        let _ = b.dispatch().unwrap().map(|frame| present(&mut b, &frame));
        assert!(Instant::now() < deadline, "target never accepted a type");
        std::thread::sleep(Duration::from_millis(2));
    }
    let accepted = b.foreign_drag().unwrap().accepted.unwrap();
    assert_eq!(accepted, FLOWER);
    if withdraw {
        b.cancel_foreign_drag();
        let _ = wait_protocol(&mut b, &trace_b, "wl_data_device.leave(");
        assert!(b.foreign_drag().is_none());
    } else {
        // Read from the source while its drag is still alive.
        a.read_drag(&accepted).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let bytes = loop {
            let _ = a.dispatch().unwrap();
            if let Some(result) = a.poll_drag_read() {
                break result.unwrap();
            }
            assert!(Instant::now() < deadline, "source never wrote its data");
            std::thread::sleep(Duration::from_millis(2));
        };
        assert!(!bytes.is_empty());
        b.supply_foreign_drag(&accepted, bytes);
        if activate {
            b.set_active(true);
            assert!(b.foreign_drag().is_some(), "activation withdrew the drag");
        } else {
            // B drops without keyboard focus; only the carried gesture is admitted.
            assert!(
                !b.input(
                    base_b.target,
                    Input::Key {
                        code: 30,
                        pressed: true
                    }
                )
                .unwrap()
            );
        }
        input(
            &mut b,
            base_b.target,
            Input::Button {
                code: 272,
                pressed: false,
            },
        );
        if activate {
            b.set_active(false);
        }
        let copied = wait_protocol(&mut b, &trace_b, "wl_data_offer.finish()")
            .filter(|f| flower(f, 80).is_some())
            .unwrap_or_else(|| pump(&mut b, |f| flower(f, 80).is_some()));
        assert!(flower(&copied, 0).is_some(), "target lost its own flower");
        let deadline = Instant::now() + Duration::from_secs(5);
        while b.foreign_drag().is_some() {
            let _ = b.dispatch().unwrap().map(|frame| present(&mut b, &frame));
            assert!(Instant::now() < deadline, "carried drag never ended");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    // A's drag ends outside its surfaces, so its source sees a cancellation.
    input(
        &mut a,
        base_a.target,
        Input::Button {
            code: 272,
            pressed: false,
        },
    );
    // The source redraws its restored flower after the cancellation.
    let source = wait_protocol(&mut a, &trace_a, "wl_data_source.cancelled()")
        .filter(|f| flower(f, 0).is_some())
        .unwrap_or_else(|| pump(&mut a, |f| flower(f, 0).is_some()));
    assert!(flower(&source, 80).is_none(), "source moved its flower");
    let log_a = read_trace(trace_a.path());
    assert!(!protocol(&log_a, "wl_data_source.dnd_drop_performed()"));
    let log_b = read_trace(trace_b.path());
    assert_eq!(protocol(&log_b, "wl_data_device.drop()"), !withdraw);
    assert!(!log_b.contains("wl_display#1.error(") && !log_b.contains("wl_display@1.error("));
    assert!(weston_a.0.try_wait().unwrap().is_none());
    assert!(weston_b.0.try_wait().unwrap().is_none());
}
