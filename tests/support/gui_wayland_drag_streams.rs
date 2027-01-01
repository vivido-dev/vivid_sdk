//! Exercise receiver-supplied drag descriptors on two private native displays.

// Rust guideline compliant 2026-10-07
use super::*;
use wayland_client::protocol::wl_data_device_manager::DndAction;

const PIECE: &[u8] = b"partial drag data";

#[derive(Default)]
pub(super) struct FixtureDrag {
    pub(super) armed: bool,
    pub(super) blocked: bool,
    pub(super) second_grab: bool,
    /// Accepts one type while hovering and requests another after the drop, as GTK does.
    pub(super) late: Option<Option<wl_data_offer::WlDataOffer>>,
    pub(super) offer: Option<wl_data_offer::WlDataOffer>,
    readers: Vec<File>,
    writers: Vec<File>,
    filler: Vec<usize>,
    source_writes: u8,
    regular: Option<File>,
    refused_sockets: Vec<OwnedFd>,
}

impl FixtureDrag {
    pub(super) fn request(&mut self, offer: &wl_data_offer::WlDataOffer, serial: u32) {
        self.armed = false;
        offer.accept(serial, Some(MIME.to_owned()));
        offer.set_actions(DndAction::Copy, DndAction::Copy);
        let regular = tempfile::tempfile().unwrap();
        offer.receive(MIME.to_owned(), regular.as_fd());
        self.regular = Some(regular);
        let (read_only, _writer) = std::io::pipe().unwrap();
        offer.receive(MIME.to_owned(), read_only.as_fd());
        // Neither a device, an eventfd, a memfd nor a message socket is a byte stream.
        let null = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .unwrap();
        offer.receive(MIME.to_owned(), null.as_fd());
        let event = rustix::event::eventfd(0, rustix::event::EventfdFlags::CLOEXEC).unwrap();
        offer.receive(MIME.to_owned(), event.as_fd());
        let memfd =
            rustix::fs::memfd_create("drag-receiver", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        offer.receive(MIME.to_owned(), memfd.as_fd());
        for kind in [
            rustix::net::SocketType::DGRAM,
            rustix::net::SocketType::SEQPACKET,
        ] {
            let (reader, writer) = rustix::net::socketpair(
                rustix::net::AddressFamily::UNIX,
                kind,
                rustix::net::SocketFlags::CLOEXEC,
                None,
            )
            .unwrap();
            offer.receive(MIME.to_owned(), writer.as_fd());
            self.refused_sockets.push(reader);
        }
        for index in 0..5 {
            if index == 0 && !self.blocked {
                let (reader, writer) = std::io::pipe().unwrap();
                offer.receive(MIME.to_owned(), writer.as_fd());
                self.readers.push(File::from(OwnedFd::from(reader)));
                continue;
            }
            let (reader, mut writer) = UnixStream::pair().unwrap();
            if self.blocked {
                writer.set_nonblocking(true).unwrap();
                let mut filled = 0;
                loop {
                    match writer.write(&[0; 4096]) {
                        Ok(0) => panic!("zero-byte write to a live fixture socket"),
                        Ok(count) => filled += count,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(error) => panic!("fill drag receiver: {error}"),
                    }
                }
                self.filler.push(filled);
            }
            reader
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            offer.receive(MIME.to_owned(), writer.as_fd());
            self.readers.push(File::from(OwnedFd::from(reader)));
        }
        self.offer = Some(offer.clone());
    }
}

impl Fixture {
    pub(super) fn late_drop(&mut self, connection: &Connection, qh: &QueueHandle<Self>) {
        let Some(Some(offer)) = self.clipboard.drag.late.take() else {
            return;
        };
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        offer.receive(FILE_MIME.to_owned(), writer.as_fd());
        drop(writer);
        connection.flush().unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        offer.finish();
        self.root_color = Some([121, bytes.len() as u8, 0, 255]);
        self.draw(qh);
    }
    pub(crate) fn begin_test_drag(&mut self, serial: u32, qh: &QueueHandle<Self>) -> bool {
        let second = std::mem::take(&mut self.clipboard.drag.second_grab);
        if !self.clipboard.drag.armed && !second {
            return false;
        }
        let source = self
            .clipboard
            .manager
            .as_ref()
            .unwrap()
            .create_data_source(qh, 109);
        for mime in [
            MIME,
            "application/vnd.portal.filetransfer",
            FILE_MIME,
            "application/vnd.portal.files",
        ] {
            source.offer(mime.to_owned());
        }
        source.set_actions(DndAction::Copy);
        self.clipboard.device.as_ref().unwrap().start_drag(
            Some(&source),
            self.root.as_ref().unwrap(),
            None,
            serial,
        );
        self.root_color = Some([if second { 113 } else { 109 }, 0, 1, 255]);
        self.draw(qh);
        true
    }
    pub(super) fn hold_drag_writer(&mut self, fd: OwnedFd, qh: &QueueHandle<Self>) {
        let mut writer = File::from(fd);
        writer.write_all(PIECE).unwrap();
        let drag = &mut self.clipboard.drag;
        if !drag.blocked {
            drag.writers.push(writer);
        }
        drag.source_writes += 1;
        self.root_color = Some([109, drag.source_writes, 2, 255]);
        self.draw(qh);
    }
    pub(super) fn check_backpressure(&mut self, connection: &Connection, qh: &QueueHandle<Self>) {
        let drag = &mut self.clipboard.drag;
        let (mut refused, writer) = UnixStream::pair().unwrap();
        refused
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        drag.offer
            .as_ref()
            .unwrap()
            .receive(MIME.to_owned(), writer.as_fd());
        drop(writer);
        connection.flush().unwrap();
        assert_eq!(
            refused.read(&mut [0]).unwrap(),
            0,
            "closed source returned a busy job's slot"
        );
        for (i, (mut reader, filled)) in drag
            .readers
            .drain(..)
            .zip(drag.filler.drain(..))
            .enumerate()
        {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert!(bytes[..filled].iter().all(|byte| *byte == 0));
            assert_eq!(&bytes[filled..], if i < 4 { PIECE } else { &[] });
        }
        self.root_color = Some([112, 4, 0, 255]);
        self.draw(qh);
    }
    pub(super) fn check_drag_streams(&mut self, connection: &Connection, qh: &QueueHandle<Self>) {
        let drag = &mut self.clipboard.drag;
        assert_eq!(drag.regular.take().unwrap().metadata().unwrap().len(), 0);
        for socket in drag.refused_sockets.drain(..) {
            // The host closed the refused writer without sending anything.
            match rustix::net::recv(&socket, &mut [0; 64], rustix::net::RecvFlags::DONTWAIT) {
                Ok((0, _)) | Err(rustix::io::Errno::AGAIN) => (),
                other => panic!("a message socket received drag data: {other:?}"),
            }
        }
        assert_eq!(drag.writers.len(), 4);
        for mut writer in drag.writers.drain(..) {
            assert_eq!(
                writer.write(b"late").unwrap_err().kind(),
                std::io::ErrorKind::BrokenPipe
            );
        }
        for (i, mut reader) in drag.readers.drain(..).enumerate() {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, if i < 4 { PIECE } else { &[] });
        }
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        drag.offer
            .take()
            .unwrap()
            .receive(MIME.to_owned(), writer.as_fd());
        drop(writer);
        connection.flush().unwrap();
        assert_eq!(
            reader.read(&mut [0]).unwrap(),
            0,
            "old drag offer recovered authority"
        );
        self.root_color = Some([110, 4, 0, 255]);
        self.draw(qh);
    }
}

#[test]
fn carried_drops_report_the_type_requested_after_the_drop() {
    let (mut host, platform, mut service, _child, initial) = start_with_files(false);
    let (mut peer, peer_platform, mut peer_service, _peer, other) = start_with_files(false);
    assert_eq!(initial.id, other.id, "owners should reuse local frame IDs");
    let types = [MIME.to_owned(), FILE_MIME.to_owned()];
    #[track_caller]
    fn until(host: &mut WaylandHost, ready: impl Fn(&vivid_sdk::gui_wayland::ForeignDrag) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !host.foreign_drag().is_some_and(|drag| ready(&drag)) {
            if let Some(frame) = host.dispatch().unwrap() {
                present(host, &frame);
            }
            assert!(Instant::now() < deadline, "{:?}", host.foreign_drag());
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    for (host, platform, service, target) in [
        (&mut host, &platform, &mut service, initial.target),
        (&mut peer, &peer_platform, &mut peer_service, other.target),
    ] {
        key(host, target, 120);
        let armed = wait(host, platform, service, [120, 0, 0, 255]);
        present(host, &armed);
        assert!(host.begin_foreign_drag(target, 10., 10., &types).unwrap());
        until(host, |drag| drag.accepted.as_deref() == Some(MIME));
        assert_eq!(host.foreign_drag().unwrap().wanted, None);
        let drop = Input::Button {
            code: 272,
            pressed: false,
        };
        assert!(host.input(target, drop).unwrap());
    }
    for (host, platform, service, bytes) in [
        (&mut host, &platform, &mut service, "file:///a\r\n"),
        (
            &mut peer,
            &peer_platform,
            &mut peer_service,
            "file:///other\r\n",
        ),
    ] {
        until(host, |drag| drag.wanted.as_deref() == Some(FILE_MIME));
        host.supply_foreign_drag(FILE_MIME, bytes.as_bytes().into());
        assert_eq!(host.foreign_drag().unwrap().wanted, None);
        let read = wait(host, platform, service, [121, bytes.len() as u8, 0, 255]);
        present(host, &read);
        pump(host, platform, service, 10);
        assert_eq!(host.foreign_drag(), None);
    }
}

#[test]
fn received_drag_streams_are_bounded_revocable_and_local_to_the_display() {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum End {
        Revoke,
        Idle,
        Drain,
        Disconnect,
    }
    for end in [End::Revoke, End::Idle, End::Drain, End::Disconnect] {
        let blocked = end == End::Drain;
        let (mut host, platform, mut service, owner, initial) = start();
        let (mut peer, peer_platform, mut peer_service, _other, other) = start();
        assert_eq!(initial.id, other.id);
        assert_ne!(initial.target, other.target);
        assert_eq!(
            endpoints::local_ids(&mut host, initial.target),
            endpoints::local_ids(&mut peer, other.target)
        );
        key(&mut host, initial.target, if blocked { 111 } else { 109 });
        let armed = wait(&mut host, &platform, &mut service, [109, 0, 0, 255]);
        present(&mut host, &armed);
        let button = |pressed| Input::Button { code: 272, pressed };
        assert!(
            host.input(armed.target, Input::Motion { x: 1., y: 1. })
                .unwrap()
        );
        assert!(host.input(armed.target, button(true)).unwrap());
        let grab = wait(&mut host, &platform, &mut service, [109, 0, 1, 255]);
        present(&mut host, &grab);
        assert!(
            host.input(grab.target, Input::Motion { x: 2., y: 1. })
                .unwrap()
        );
        let sent = wait(&mut host, &platform, &mut service, [109, 4, 2, 255]);
        present(&mut host, &sent);
        assert_eq!(
            host.drag_mime_types().unwrap(),
            [MIME, FILE_MIME],
            "another display cannot use the portal's keys"
        );
        let usage = host.resource_usage().unwrap();
        assert_eq!(
            (
                usage.drag_jobs,
                usage.drag_source_endpoints,
                usage.drag_io_descriptors,
                usage.drag_refusals
            ),
            (4, 4, 8, 1)
        );
        assert!(host.input(sent.target, button(false)).unwrap());
        key(&mut peer, other.target, 90);
        let live = wait(
            &mut peer,
            &peer_platform,
            &mut peer_service,
            [220, HOST_TEXT.len() as u8, 1, 255],
        );
        present(&mut peer, &live);
        if blocked {
            assert_eq!(
                host.resource_usage().unwrap().drag_buffered_bytes,
                4 * PIECE.len()
            );
            // The previous accepted offer may finish after a subsequent grab.
            key(&mut host, sent.target, 113);
            let armed = wait(&mut host, &platform, &mut service, [113, 0, 0, 255]);
            present(&mut host, &armed);
            assert!(
                host.input(armed.target, Input::Motion { x: 1., y: 1. })
                    .unwrap()
            );
            assert!(host.input(armed.target, button(true)).unwrap());
            let later = wait(&mut host, &platform, &mut service, [113, 0, 1, 255]);
            present(&mut host, &later);
            assert!(host.input(later.target, button(false)).unwrap());
            key(&mut host, sent.target, 112);
            let drained = wait(&mut host, &platform, &mut service, [112, 4, 0, 255]);
            present(&mut host, &drained);
            let usage = host.resource_usage().unwrap();
            assert_eq!(
                (
                    usage.drag_io_descriptors,
                    usage.drag_buffered_bytes,
                    usage.drag_refusals
                ),
                (0, 0, 2)
            );
            assert_eq!(peer.resource_usage().unwrap().drag_refusals, 0);
            continue;
        }
        if end == End::Disconnect {
            drop(owner);
            let deadline = Instant::now() + Duration::from_secs(3);
            while host.resource_usage().unwrap().drag_io_descriptors != 0 {
                host.dispatch().unwrap();
                assert!(Instant::now() < deadline);
            }
            key(&mut peer, live.target, 93);
            let write = wait(
                &mut peer,
                &peer_platform,
                &mut peer_service,
                [93, 20, 30, 255],
            );
            present(&mut peer, &write);
            pump(&mut peer, &peer_platform, &mut peer_service, 16);
            assert_eq!(peer_service.text[1], NATIVE_TEXT);
            continue;
        }
        if end == End::Idle {
            let deadline = Instant::now() + Duration::from_secs(3);
            while host.resource_usage().unwrap().drag_jobs != 0 {
                pump(&mut host, &platform, &mut service, 1);
                assert!(Instant::now() < deadline);
            }
        }
        host.set_active(false);
        let retired = host.resource_usage().unwrap();
        assert_eq!(
            (
                retired.drag_jobs,
                retired.drag_buffered_bytes,
                retired.drag_io_descriptors
            ),
            (0, 0, 4)
        );
        host.set_active(true);
        key(&mut host, sent.target, 110);
        let verified = wait(&mut host, &platform, &mut service, [110, 4, 0, 255]);
        present(&mut host, &verified);
        assert_eq!(host.resource_usage().unwrap().drag_io_descriptors, 0);
        assert_eq!(peer.resource_usage().unwrap().drag_refusals, 0);
    }
}
