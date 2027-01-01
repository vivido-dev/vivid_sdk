//! SHM admission and retained-storage limits through real native connections.
#![cfg(all(feature = "gui-wayland", target_os = "linux"))]

// Rust guideline compliant 2026-10-07
#[path = "support/gui_wayland_shm_client.rs"]
#[expect(
    dead_code,
    reason = "The region command is exercised by native object-limit checks"
)]
mod client;
use client::{Failure, Operation, Peer, Reply};
use vivid_sdk::gui_wayland::{
    MAX_SHM_BUFFERS, MAX_SHM_BYTES, MAX_SHM_POOL_BYTES, MAX_SHM_POOLS, WaylandHost,
};

fn no_memory(reply: Reply) {
    // libwayland maps wl_display.no_memory to ENOMEM rather than EPROTO.
    assert!(
        reply == Err(Failure::Protocol(2, "wl_display".into()))
            || reply == Err(Failure::Io(std::io::ErrorKind::OutOfMemory)),
        "expected an explicit native memory-limit error, got {reply:?}"
    );
}

#[test]
fn oversize_pool_and_growth_reject_only_the_offending_native_owner() {
    for grow in [false, true] {
        let mut host = WaylandHost::new(16, 16).unwrap();
        let client = Peer::new(&host);
        let mut other = WaylandHost::new(16, 16).unwrap();
        let peer = Peer::new(&other);
        peer.apply(&mut other, Operation::Pool(MAX_SHM_POOL_BYTES))
            .unwrap();
        if grow {
            client.apply(&mut host, Operation::Pool(4)).unwrap();
            no_memory(client.apply(
                &mut host,
                Operation::Resize(0, (MAX_SHM_POOL_BYTES + 1) as i32),
            ));
        } else {
            no_memory(client.apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES + 1)));
        }
        peer.apply(&mut other, Operation::Buffer(0)).unwrap();
        peer.apply(&mut other, Operation::Resize(0, MAX_SHM_POOL_BYTES as i32))
            .unwrap();
        let replacement = Peer::new(&host);
        replacement
            .apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES))
            .unwrap();
    }
}

#[test]
fn total_storage_is_shared_by_helper_connections_and_reclaimed_after_disconnect() {
    let mut host = WaylandHost::new(16, 16).unwrap();
    let root = Peer::new(&host);
    let helper = Peer::new(&host);
    root.apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES))
        .unwrap();
    helper
        .apply(
            &mut host,
            Operation::Pool(MAX_SHM_BYTES - MAX_SHM_POOL_BYTES),
        )
        .unwrap();
    no_memory(helper.apply(&mut host, Operation::Pool(1)));
    root.apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES))
        .unwrap();
    root.apply(&mut host, Operation::Buffer(0)).unwrap();
}

#[test]
fn pool_destruction_does_not_release_storage_still_retained_by_buffers() {
    let mut host = WaylandHost::new(16, 16).unwrap();
    let client = Peer::new(&host);
    for index in 0..MAX_SHM_POOLS {
        client.apply(&mut host, Operation::Pool(4)).unwrap();
        client.apply(&mut host, Operation::Buffer(index)).unwrap();
        client.apply(&mut host, Operation::DropPool(index)).unwrap();
    }
    client.apply(&mut host, Operation::DropBuffer(0)).unwrap();
    client.apply(&mut host, Operation::Pool(4)).unwrap();
    no_memory(client.apply(&mut host, Operation::Pool(4)));
    let next = Peer::new(&host);
    next.apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES))
        .unwrap();
}

#[test]
fn buffer_metadata_is_bounded_without_attach_and_destroyed_slots_are_reclaimed() {
    let mut host = WaylandHost::new(16, 16).unwrap();
    let client = Peer::new(&host);
    client.apply(&mut host, Operation::Pool(4)).unwrap();
    for _ in 0..MAX_SHM_BUFFERS {
        client.apply(&mut host, Operation::Buffer(0)).unwrap();
    }
    client.apply(&mut host, Operation::DropBuffer(0)).unwrap();
    client.apply(&mut host, Operation::Buffer(0)).unwrap();
    no_memory(client.apply(&mut host, Operation::Buffer(0)));
    let next = Peer::new(&host);
    next.apply(&mut host, Operation::Pool(4)).unwrap();
    next.apply(&mut host, Operation::Buffer(0)).unwrap();
}

#[test]
fn growth_checks_the_total_ceiling_before_remapping_and_preserves_another_connection() {
    let mut host = WaylandHost::new(16, 16).unwrap();
    let root = Peer::new(&host);
    let helper = Peer::new(&host);
    root.apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES))
        .unwrap();
    root.apply(&mut host, Operation::Pool(4)).unwrap();
    helper
        .apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES - 4))
        .unwrap();
    no_memory(helper.apply(&mut host, Operation::Resize(0, MAX_SHM_POOL_BYTES as i32)));
    root.apply(&mut host, Operation::Buffer(0)).unwrap();
    root.apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES - 4))
        .unwrap();
}

#[test]
fn malformed_resize_cannot_panic_and_failed_mappings_cannot_leak_capacity() {
    let mut host = WaylandHost::new(16, 16).unwrap();
    for size in [0, -1] {
        let bad = Peer::new(&host);
        bad.apply(&mut host, Operation::Pool(4)).unwrap();
        assert!(bad.apply(&mut host, Operation::Resize(0, size)).is_err());
    }
    for _ in 0..MAX_SHM_POOLS + 1 {
        let bad = Peer::new(&host);
        assert!(bad.apply(&mut host, Operation::BadPool).is_err());
    }
    let good = Peer::new(&host);
    good.apply(&mut host, Operation::Pool(MAX_SHM_POOL_BYTES))
        .unwrap();
    good.apply(&mut host, Operation::Buffer(0)).unwrap();
}

#[test]
fn resource_usage_observes_a_real_shm_descriptor_without_receiving_it() {
    use std::time::{Duration, Instant};
    let mut host = WaylandHost::new(8, 8).unwrap();
    let owner = Peer::new(&host);
    owner.apply(&mut host, Operation::Pool(4)).unwrap();
    let mut other = WaylandHost::new(8, 8).unwrap();
    let peer = Peer::new(&other);
    peer.apply(&mut other, Operation::Pool(4)).unwrap();
    let untouched = other.resource_usage().unwrap();
    let baseline = host.resource_usage().unwrap();
    assert_eq!(baseline.connections, 1);
    assert_eq!((baseline.shm_pools, baseline.shm_bytes), (1, 4));
    assert_eq!(baseline.protocol_objects, untouched.protocol_objects);
    assert_eq!(baseline.kernel_receive_bytes, 0);
    owner.queue(Operation::Pool(64));
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let usage = host.resource_usage().unwrap();
        if usage.kernel_receive_bytes != 0 {
            if baseline.kernel_receive_descriptors.is_some() {
                assert_eq!(usage.kernel_receive_descriptors, Some(1));
                assert_eq!(
                    host.resource_usage().unwrap().kernel_receive_descriptors,
                    Some(1)
                );
            }
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    owner.finish(&mut host).unwrap();
    let after = host.resource_usage().unwrap();
    assert_eq!(after.protocol_objects, baseline.protocol_objects + 1);
    assert_eq!(after.kernel_receive_bytes, 0);
    assert_eq!((after.shm_pools, after.shm_bytes), (2, 68));
    owner.apply(&mut host, Operation::Buffer(1)).unwrap();
    owner.apply(&mut host, Operation::DropPool(1)).unwrap();
    let held = host.resource_usage().unwrap();
    assert_eq!(
        (held.shm_buffers, held.shm_pools, held.shm_bytes),
        (1, 2, 68)
    );
    owner.apply(&mut host, Operation::DropBuffer(0)).unwrap();
    assert_eq!(host.resource_usage().unwrap().shm_bytes, 4);
    assert_eq!(
        after.kernel_receive_descriptors,
        baseline.kernel_receive_descriptors
    );
    drop(owner);
    let timeout = Instant::now() + Duration::from_secs(2);
    while host.resource_usage().unwrap().connections != 0 {
        host.dispatch().unwrap();
        assert!(Instant::now() < timeout);
    }
    let retired = host.resource_usage().unwrap();
    assert_eq!(
        (
            retired.protocol_objects,
            retired.shm_bytes,
            retired.shm_pools,
            retired.shm_buffers
        ),
        (0, 0, 0, 0)
    );
    assert_eq!(other.resource_usage().unwrap(), untouched);
}

/// Counts this process's descriptors for `path`. Other tests share the process.
fn open_descriptors(path: &str) -> usize {
    (std::fs::read_dir("/proc/self/fd").unwrap())
        .filter(|entry| {
            (entry.as_ref().ok())
                .and_then(|entry| std::fs::read_link(entry.path()).ok())
                .is_some_and(|target| target == std::path::Path::new(path))
        })
        .count()
}

#[test]
fn descriptors_beyond_the_receive_buffer_disconnect_only_their_connection() {
    use std::{
        io::IoSlice,
        mem::MaybeUninit,
        os::fd::AsFd as _,
        time::{Duration, Instant},
    };
    use vivid_sdk::gui_wayland::MAX_BUFFERED_DESCRIPTORS;
    let mut host = WaylandHost::new(8, 8).unwrap();
    let mut other = WaylandHost::new(8, 8).unwrap();
    let peer = Peer::new(&other);
    peer.apply(&mut other, Operation::Pool(4)).unwrap();
    // No other test here opens this device.
    const FLOOD: &str = "/dev/full";
    let stream = std::os::unix::net::UnixStream::connect(host.socket_path()).unwrap();
    let flood = std::fs::File::open(FLOOD).unwrap();
    // wl_display.sync requests take no descriptor, so every attached one stays
    // buffered. The kernel caps one batch at 28; send batches past the buffer.
    let batch = [flood.as_fd(); 28];
    let batches = MAX_BUFFERED_DESCRIPTORS / batch.len() + 2;
    for index in 0..batches {
        let callback = 2 + index as u32;
        let mut message = Vec::with_capacity(12);
        message.extend_from_slice(&1u32.to_ne_bytes());
        message.extend_from_slice(&(12u32 << 16).to_ne_bytes());
        message.extend_from_slice(&callback.to_ne_bytes());
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(28))];
        let mut ancillary = rustix::net::SendAncillaryBuffer::new(&mut space);
        assert!(ancillary.push(rustix::net::SendAncillaryMessage::ScmRights(&batch)));
        // The host may already have disconnected the flooding client.
        let _ = rustix::net::sendmsg(
            &stream,
            &[IoSlice::new(&message)],
            &mut ancillary,
            rustix::net::SendFlags::NOSIGNAL,
        );
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let _ = host.dispatch_without_frame();
        if host.resource_usage().unwrap().connections == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "flooding connection survived");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(open_descriptors(FLOOD) > 0);
    drop((stream, flood));
    // The host closed every received descriptor with the connection.
    assert_eq!(
        open_descriptors(FLOOD),
        0,
        "received descriptors outlived their connection"
    );
    // The other display and its connection are unaffected.
    peer.apply(&mut other, Operation::Pool(4)).unwrap();
    let usage = other.resource_usage().unwrap();
    assert_eq!((usage.connections, usage.shm_pools), (1, 2));
}
