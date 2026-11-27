//! Verify pending writer accounting from a real receiver's own Linux socket.

// Rust guideline compliant 2026-10-07
use super::*;
use std::{fs, os::fd::AsRawFd as _};

impl Fixture {
    pub(super) fn queue_test_selections(
        &mut self,
        serial: u32,
        connection: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        for i in 0..5 {
            if i % 2 == 0 {
                let source = self
                    .clipboard
                    .manager
                    .as_ref()
                    .unwrap()
                    .create_data_source(qh, 104);
                source.offer(MIME.to_owned());
                self.clipboard
                    .device
                    .as_ref()
                    .unwrap()
                    .set_selection(Some(&source), serial);
            } else {
                let source = self
                    .clipboard
                    .primary
                    .as_ref()
                    .unwrap()
                    .create_source(qh, 104);
                source.offer(MIME.to_owned());
                self.clipboard
                    .primary_device
                    .as_ref()
                    .unwrap()
                    .set_selection(Some(&source), serial);
            }
        }
        connection.flush().unwrap();
        // Wait inside the client callback so it cannot receive any of the issued
        // writers until the parent has sampled admission and exercised its peer.
        let dir = std::path::PathBuf::from(std::env::var_os("VIVID_TEST_SELECTION_GATE").unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("release").exists() {
            assert!(
                Instant::now() < deadline,
                "selection fixture gate timed out"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        if let Some(queued) = fs::read_to_string(format!(
            "/proc/self/fdinfo/{}",
            connection.as_fd().as_raw_fd()
        ))
        .ok()
        .and_then(|data| {
            data.lines()
                .find_map(|l| l.strip_prefix("scm_fds:")?.trim().parse::<usize>().ok())
        }) {
            assert_eq!(
                queued, 4,
                "four writers must still be in the receiving socket"
            );
            eprintln!("selection receiver observed {queued} queued SCM_RIGHTS descriptors");
        }
    }
    pub(super) fn receive_test_pastes(&mut self, connection: &Connection, qh: &QueueHandle<Self>) {
        let mut readers = Vec::new();
        let offer = self
            .clipboard
            .offer
            .as_ref()
            .expect("current clipboard offer");
        for _ in 0..5 {
            let (reader, writer) = UnixStream::pair().unwrap();
            reader
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            offer.receive(MIME.to_owned(), writer.as_fd());
            readers.push(reader);
        }
        connection.flush().unwrap();
        for (i, mut reader) in readers.into_iter().enumerate() {
            let mut text = String::new();
            reader.read_to_string(&mut text).unwrap();
            assert_eq!(text, if i < 4 { HOST_TEXT } else { "" });
        }
        self.root_color = Some([107, 4, 1, 255]);
        self.draw(qh);
    }
    pub(super) fn hold_test_writer(&mut self, fd: OwnedFd, qh: &QueueHandle<Self>) {
        let mut writer = File::from(fd);
        // Revoked requests refuse late writes; only the final primary job is live.
        let _ = writer.write_all(b"part");
        self.clipboard.held.push(writer.into());
        self.root_color = Some([104, self.clipboard.held.len() as u8, 0, 255]);
        self.draw(qh);
    }
}

#[test]
fn pending_source_writers_stay_charged_across_replacement_and_leave_the_peer_free() {
    let gate = tempfile::tempdir().unwrap();
    let (platform, client_side) = platform::Host::new(true);
    platform.set_active(true);
    let mut host = WaylandHost::with_clipboard(64, 48, client_side).unwrap();
    let owner = client_with(
        &host,
        &[("VIVID_TEST_SELECTION_GATE", gate.path().to_str().unwrap())],
    );
    let first = next(&mut host);
    host.set_active(true);
    present(&mut host, &first);
    let mut service = Platform::new();
    let (mut peer, peer_platform, mut peer_service, _peer, other) = start();
    assert_eq!(first.id, other.id);
    assert_ne!(first.target, other.target);
    let ids = |host: &mut WaylandHost, target: Target| {
        key(host, target, 105);
        loop {
            let frame = next(host);
            let ids = pixel(&frame, 0, 0);
            present(host, &frame);
            if ids[0] == 105 {
                return ids;
            }
        }
    };
    let local_ids = ids(&mut host, first.target);
    assert_eq!(local_ids, ids(&mut peer, other.target));
    eprintln!(
        "reused native surface and data-device IDs: {:?}",
        &local_ids[1..3]
    );
    key(&mut host, first.target, 104);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            present(&mut host, &frame);
        }
        let usage = host.resource_usage().unwrap();
        if usage.selection_refusals == 1 {
            assert_eq!(
                (
                    usage.selection_jobs,
                    usage.selection_source_endpoints,
                    usage.selection_io_descriptors
                ),
                (1, 4, 4)
            );
            break;
        }
        assert!(Instant::now() < deadline, "selection accounting: {usage:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
    key(&mut peer, other.target, 90);
    let live = wait(
        &mut peer,
        &peer_platform,
        &mut peer_service,
        [220, HOST_TEXT.len() as u8, 1, 255],
    );
    present(&mut peer, &live);
    assert_eq!(peer.resource_usage().unwrap().selection_refusals, 0);
    fs::write(gate.path().join("release"), []).unwrap();
    let received = wait(&mut host, &platform, &mut service, [104, 4, 0, 255]);
    present(&mut host, &received);
    assert_eq!(host.resource_usage().unwrap().selection_buffered_bytes, 4);
    host.set_active(false);
    let retired = host.resource_usage().unwrap();
    assert_eq!(
        (
            retired.selection_jobs,
            retired.selection_buffered_bytes,
            retired.selection_source_endpoints
        ),
        (0, 0, 4)
    );
    host.set_active(true);
    key(&mut host, received.target, 107);
    // Pause the platform service until its four received writer FDs are observable.
    let busy = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(frame) = host.dispatch().unwrap() {
            present(&mut host, &frame);
        }
        let usage = host.resource_usage().unwrap();
        if usage.selection_refusals == 2 {
            assert_eq!(
                (usage.selection_jobs, usage.selection_io_descriptors),
                (4, 8)
            );
            break;
        }
        assert!(Instant::now() < busy, "pending paste accounting: {usage:?}");
        std::thread::sleep(Duration::from_millis(2));
    }
    let paste = wait(&mut host, &platform, &mut service, [107, 4, 1, 255]);
    present(&mut host, &paste);
    assert_eq!(service.reads, 4);
    key(&mut host, paste.target, 108);
    let closed = wait(&mut host, &platform, &mut service, [108, 3, 0, 255]);
    present(&mut host, &closed);
    assert_eq!(host.resource_usage().unwrap().selection_source_endpoints, 3);
    key(&mut host, closed.target, 91);
    let copied = wait(&mut host, &platform, &mut service, [91, 20, 30, 255]);
    present(&mut host, &copied);
    pump(&mut host, &platform, &mut service, 16);
    assert_eq!(service.text[0], NATIVE_TEXT);
    assert_eq!(service.writes, 1);
    key(&mut host, copied.target, 94);
    let stalled = wait(&mut host, &platform, &mut service, [94, 20, 30, 255]);
    present(&mut host, &stalled);
    assert_eq!(host.resource_usage().unwrap().selection_source_endpoints, 4);
    let timeout = Instant::now() + Duration::from_secs(3);
    while host.resource_usage().unwrap().selection_jobs != 0 {
        pump(&mut host, &platform, &mut service, 1);
        assert!(Instant::now() < timeout, "selection didn't time out");
    }
    assert_eq!(host.resource_usage().unwrap().selection_source_endpoints, 4);
    assert_eq!(service.writes, 1);
    drop(owner);
    let disconnected = Instant::now() + Duration::from_secs(5);
    while host.resource_usage().unwrap().selection_source_endpoints != 0 {
        host.dispatch().unwrap();
        assert!(Instant::now() < disconnected);
    }
    assert_eq!(host.resource_usage().unwrap().selection_io_descriptors, 0);
    key(&mut peer, live.target, 93);
    let selected = wait(
        &mut peer,
        &peer_platform,
        &mut peer_service,
        [93, 20, 30, 255],
    );
    present(&mut peer, &selected);
    pump(&mut peer, &peer_platform, &mut peer_service, 16);
    assert_eq!(peer_service.text[1], NATIVE_TEXT);
}
