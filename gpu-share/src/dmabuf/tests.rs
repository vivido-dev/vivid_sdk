use super::*;

#[test]
fn padded_plane_must_fit_the_actual_allocation() {
    let shape = Shape::new(3, 2, vk::Format::B8G8R8A8_UNORM).unwrap();
    let plane_for = |offset, pitch, size| {
        vk::SubresourceLayout::default()
            .offset(offset)
            .row_pitch(pitch)
            .size(size)
    };
    let plane = shape.plane(plane_for(4, 16, 28), 32).unwrap();
    assert!(shape.plane(plane_for(4, 16, 27), 32).is_err());
    assert_eq!((plane.offset, plane.row_pitch), (4, 16));
    assert_eq!(
        (plane.size, plane.array_pitch, plane.depth_pitch),
        (0, 0, 0)
    );
    for (offset, pitch, size) in [
        (4, 16, 31),
        (0, 11, 32),
        (u64::MAX, 16, 32),
        (0, u64::MAX, 32),
        (0, 16, MAX_BYTES + 1),
    ] {
        assert!(shape.plane(plane_for(offset, pitch, 28), size).is_err());
    }
    for (w, h, fmt) in [
        (0, 1, vk::Format::R8G8B8A8_UNORM),
        (1, 2049, vk::Format::B8G8R8A8_UNORM),
        (1, 1, vk::Format::R8_UNORM),
    ] {
        assert!(Shape::new(w, h, fmt).is_err());
    }
}

#[test]
fn stale_frames_keep_their_charge_and_peers_keep_their_identity() {
    let budget = Budget::new(2).unwrap();
    let owner = Pool::new(1, budget.clone()).unwrap();
    let peer = Pool::new(1, budget.clone()).unwrap();
    let stale = owner.reserve().unwrap();
    let healthy = peer.reserve().unwrap();
    assert!(peer.accepts(&healthy, &stale).is_err());
    let worker = owner.clone();
    assert!(!stale.is_revoked());
    let owner = owner.replace().unwrap();
    assert!(stale.is_revoked());
    assert!(!healthy.is_revoked());
    assert!(worker.reserve().is_err());
    assert!(worker.accepts(&stale, &stale).is_err());
    assert!(worker.replace().is_err());
    assert!(owner.accepts(&stale, &stale).is_err());
    assert!(peer.accepts(&healthy, &healthy).is_ok());
    assert_eq!(
        owner.reserve().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(stale);
    let fresh = owner.reserve().unwrap();
    assert!(owner.accepts(&fresh, &fresh).is_ok());
    assert!(peer.accepts(&healthy, &healthy).is_ok());
    let waiting = Pool::new(1, budget.clone()).unwrap();
    assert_eq!(
        waiting.reserve().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(fresh);
    drop(healthy);
    assert_eq!(budget.allocated(), 0);
    drop(waiting.reserve().unwrap());
    assert_eq!(budget.allocated(), 0);
}

#[test]
fn import_requires_both_physical_device_and_driver_identity() {
    let origin = Adapter {
        device: [1; 16],
        driver: [2; 16],
    };
    assert!(origin.check(origin).is_ok());
    for target in [
        Adapter {
            device: [3; 16],
            ..origin
        },
        Adapter {
            driver: [3; 16],
            ..origin
        },
    ] {
        assert_eq!(
            origin.check(target).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}

#[test]
fn negotiated_api_version_controls_the_modifier_dependency() {
    assert!(required_extensions(vk::API_VERSION_1_0).is_none());
    let extensions_11 = required_extensions(vk::API_VERSION_1_1).unwrap();
    let extensions_12 = required_extensions(vk::API_VERSION_1_2).unwrap();
    assert!(extensions_11.contains(&khr::image_format_list::NAME));
    assert!(!extensions_12.contains(&khr::image_format_list::NAME));
    assert!(extensions_12.iter().all(|ext| extensions_11.contains(ext)));
}
