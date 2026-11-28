//! Reattach the same released SHM object while retaining older delivered pixels.

// Rust guideline compliant 2026-10-07
use super::*;
use std::{
    fs::File,
    os::unix::fs::FileExt as _,
    sync::atomic::{AtomicBool, Ordering},
};
use vivid_sdk::gui_wayland::FrameDamage;

pub(super) struct Buffer {
    object: wl_buffer::WlBuffer,
    file: File,
    size: [u32; 2],
}

impl Dispatch<wl_buffer::WlBuffer, AtomicBool> for Fixture {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        event: wl_buffer::Event,
        busy: &AtomicBool,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            assert!(
                busy.swap(false, Ordering::Relaxed),
                "duplicate buffer release"
            );
        }
    }
}

pub(super) fn configure(state: &mut Fixture, qh: &QueueHandle<Fixture>) {
    if state
        .reusable
        .as_ref()
        .is_some_and(|b| b.size == state.size)
    {
        return;
    }
    let [width, height] = state.size.map(|n| i32::try_from(n).unwrap());
    let bytes = width.checked_mul(height).unwrap().checked_mul(4).unwrap();
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(&[30, 20, 10, 255].repeat(bytes as usize / 4))
        .unwrap();
    let pool = state
        .shm
        .as_ref()
        .unwrap()
        .create_pool(file.as_fd(), bytes, qh, ());
    let object = pool.create_buffer(
        0,
        width,
        height,
        width * 4,
        wl_shm::Format::Argb8888,
        qh,
        AtomicBool::new(true),
    );
    pool.destroy();
    // Expose the actual connection-local buffer ID in the first pixel.
    let [r, g, b, high] = object.id().protocol_id().to_le_bytes();
    assert_eq!(high, 0);
    file.write_all_at(&[b, g, r, 255], 0).unwrap();
    if let Some(old) = state.reusable.take() {
        assert!(
            !old.object
                .data::<AtomicBool>()
                .unwrap()
                .load(Ordering::Relaxed)
        );
        old.object.destroy();
    }
    let surface = state.surface.as_ref().unwrap();
    surface.attach(Some(&object), 0, 0);
    surface.damage_buffer(0, 0, width, height);
    surface.commit();
    state.reusable = Some(Buffer {
        object,
        file,
        size: state.size,
    });
}

impl Buffer {
    pub(super) fn paint(&self, surface: &wl_surface::WlSurface, key: u32) {
        assert!(
            !self
                .object
                .data::<AtomicBool>()
                .unwrap()
                .swap(true, Ordering::Relaxed),
            "client reused SHM before wl_buffer.release"
        );
        let (x, y, bgra) = match key {
            34 => (1, 1, [0, 0, 240, 255]),
            35 => (1, 1, [0, 200, 0, 255]),
            36 => (5, 3, [200, 0, 0, 255]),
            _ => unreachable!(),
        };
        self.file
            .write_all_at(&bgra, (u64::from(self.size[0]) * y as u64 + x as u64) * 4)
            .unwrap();
        surface.attach(Some(&self.object), 0, 0);
        surface.damage_buffer(x, y, 1, 1);
        surface.commit();
    }
}

#[test]
fn undelivered_repaints_accumulate_against_the_last_delivery() {
    let mut host = WaylandHost::new(64, 48).unwrap();
    let _client = client_with(&host, &[("VIVID_TEST_WAYLAND_REUSE", "1")]);
    let base = next(&mut host);
    host.set_active(true);
    present(&mut host, &base);
    for code in [34, 36] {
        let before = host.readback_stats().partial_reads;
        for pressed in [true, false] {
            assert!(
                host.input(base.target, Input::Key { code, pressed })
                    .unwrap()
            );
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while host.readback_stats().partial_reads == before {
            host.dispatch_without_frame().unwrap();
            assert!(Instant::now() < deadline, "SHM repaint timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    let frame = next(&mut host);
    assert_eq!(
        frame.damage_since(base.target, base.id),
        FrameDamage::Region {
            x: 1,
            y: 1,
            width: 5,
            height: 3
        }
    );
    for (x, y, rgba) in [(1, 1, [240, 0, 0, 255]), (5, 3, [0, 0, 200, 255])] {
        let at = (y * frame.width as usize + x) * 4;
        assert_eq!(&frame.rgba[at..at + 4], &rgba);
    }
}

fn repaint(host: &mut WaylandHost, previous: &Frame, key: u32, expected: [u8; 4]) -> Frame {
    let before = host.readback_stats();
    for pressed in [true, false] {
        assert!(
            host.input(previous.target, Input::Key { code: key, pressed })
                .unwrap()
        );
    }
    let frame = next(host);
    let at = (frame.width as usize + 1) * 4;
    let mut pixels = previous.rgba.to_vec();
    pixels[at..at + 4].copy_from_slice(&expected);
    assert_eq!(frame.rgba.as_ref(), pixels);
    assert_eq!(
        frame.damage_since(previous.target, previous.id),
        FrameDamage::Region {
            x: 1,
            y: 1,
            width: 1,
            height: 1
        }
    );
    let after = host.readback_stats();
    assert_eq!(after.partial_reads - before.partial_reads, 1);
    assert_eq!(after.pixel_bytes - before.pixel_bytes, 4);
    frame
}

#[test]
fn released_buffers_with_equal_ids_stay_independent_across_repaint_and_resize() {
    let start = || {
        let mut host = WaylandHost::new(64, 48).unwrap();
        let client = client_with(&host, &[("VIVID_TEST_WAYLAND_REUSE", "1")]);
        let first = next(&mut host);
        host.set_active(true);
        present(&mut host, &first);
        (host, client, first)
    };
    let (mut a, _client_a, first) = start();
    let (mut b, _client_b, peer) = start();
    assert_ne!(first.target, peer.target);
    assert_ne!(&first.rgba[..3], &[0; 3]);
    assert_eq!(first.rgba, peer.rgba);
    let red = repaint(&mut a, &first, 34, [240, 0, 0, 255]);
    let green = repaint(&mut b, &peer, 35, [0, 200, 0, 255]);
    assert_eq!(red.id, green.id);
    assert_eq!(red.damage_since(green.target, green.id), FrameDamage::Full);
    assert!(!b.presented(red.id, red.target));
    let before = a.readback_stats();
    a.resize(80, 56).unwrap();
    assert!(!a.presented(red.id, red.target));
    let resized = next(&mut a);
    assert_eq!([resized.width, resized.height], [80, 56]);
    assert_eq!(resized.damage_since(red.target, red.id), FrameDamage::Full);
    assert_ne!(&resized.rgba[..4], &first.rgba[..4]);
    assert_eq!(a.readback_stats().full_reads - before.full_reads, 1);
    assert_eq!(
        a.readback_stats().pixel_bytes - before.pixel_bytes,
        80 * 56 * 4
    );
    assert!(!a.presented(red.id, red.target));
    assert!(a.input_target().is_none());
    present(&mut a, &resized);
    present(&mut b, &green);
    let _ = repaint(&mut a, &resized, 35, [0, 200, 0, 255]);
    let peer_red = repaint(&mut b, &green, 34, [240, 0, 0, 255]);
    assert_eq!(
        peer_red.damage_since(peer.target, peer.id),
        FrameDamage::Full
    );
    assert_eq!(
        peer_red.damage_since(peer_red.target, peer_red.id),
        FrameDamage::Unchanged
    );
    let at = (first.width as usize + 1) * 4;
    assert_eq!(&first.rgba[at..at + 4], &[10, 20, 30, 255]);
    assert_eq!(&red.rgba[at..at + 4], &[240, 0, 0, 255]);
    assert_eq!(&green.rgba[at..at + 4], &[0, 200, 0, 255]);
}
