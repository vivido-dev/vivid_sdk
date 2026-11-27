//! Real sockets prove owner, credit, resume and terminal-result isolation.

// Rust guideline compliant 2026-10-07
use super::*;
use crate::presenter::SocketListener;
use crate::{
    IncomingFileTransferEvent, IncomingFileTransferRequest, RequestMetadata, Session, SessionEvent,
};

fn connect(p: &VirtualVivid, pane: u64) -> Session {
    connect_with_withdraw(p, pane, false)
}

fn connect_with_withdraw(p: &VirtualVivid, pane: u64, withdraw: bool) -> Session {
    p.update_metrics(pane, 80, 24, (8, 16));
    let secret = p.issue_pane_capability(pane).unwrap();
    let mut config = super::super::tests::producer(p.endpoint(), &secret);
    config.optional_profiles.extend([
        registry::FILE_DROP.to_owned(),
        registry::FILE_DROP_PATH.to_owned(),
    ]);
    if withdraw {
        config
            .optional_profiles
            .push(registry::FILE_DROP_WITHDRAW.to_owned());
    }
    config.optional_profiles.sort();
    Session::connect(config).unwrap()
}

fn bind(s: &Session) -> wire::FileDropBinding {
    bind_with_guard(s, &mut crate::FileDropBindingGuard::new())
}

fn bind_with_guard(s: &Session, guard: &mut crate::FileDropBindingGuard) -> wire::FileDropBinding {
    let request = guard
        .enable(
            s.info().root_context_id,
            0,
            SurfaceGeneration::ZERO,
            wire::FileDropDestination::ShellCwd,
            MAX_BYTES + 1,
            4,
            2,
            1024,
            2_000_000,
            3_000_000,
        )
        .unwrap();
    let grant = s
        .set_file_drop_binding(&request, &RequestMetadata::default())
        .unwrap();
    guard.handle_bound(grant).unwrap();
    assert_eq!(grant.maximum_file_bytes, MAX_BYTES);
    assert_eq!(grant.maximum_pending_offers, 1);
    assert_eq!(grant.maximum_active_transfers, 1);
    assert_eq!(
        s.set_file_drop_binding(&request, &RequestMetadata::default())
            .unwrap(),
        grant
    );
    let mut changed = request.clone();
    changed.maximum_file_bytes = MAX_BYTES;
    assert!(
        s.set_file_drop_binding(&changed, &RequestMetadata::default())
            .is_err()
    );
    request
}

fn receive_offer(s: &Session) -> wire::FileDropOffer {
    loop {
        if let SessionEvent::FileDropOffered(offer) = s
            .wait_event(Duration::from_secs(2))
            .unwrap()
            .expect("producer received offer")
        {
            return offer;
        }
    }
}

fn accepted(s: &Session) -> IncomingFileTransferRequest {
    let offer = receive_offer(s);
    let accepted = wire::AcceptFileDrop {
        binding: offer.binding,
        transfer_id: 9,
        transfer_generation: FileTransferGeneration::new(1),
        maximum_record_body: 1024,
        initial_maximum_body_bytes: 0,
        initial_maximum_records: 0,
    };
    s.accept_file_drop(accepted, &RequestMetadata::default())
        .unwrap();
    IncomingFileTransferRequest {
        context_id: offer.binding.context_id,
        surface_id: offer.binding.surface_id,
        producer_epoch: offer.binding.producer_epoch,
        grant_generation: offer.binding.grant_generation,
        surface_generation: offer.binding.surface_generation,
        drop_id: offer.binding.drop_id,
        transfer_id: 9,
        transfer_generation: accepted.transfer_generation,
        resume_offset: 0,
        declared_length: offer.declared_length,
        maximum_record_body: 1024,
        maximum_body_bytes: 0,
        maximum_records: 0,
    }
}

fn advance(s: &Session, r: &mut IncomingFileTransferRequest, offset: u64) {
    let next = r.transfer_generation.advance().unwrap();
    s.advance_file_transfer(
        wire::AdvanceFileTransfer {
            context_id: r.context_id,
            surface_id: r.surface_id,
            drop_id: r.drop_id,
            transfer_id: r.transfer_id,
            expected_generation: r.transfer_generation,
            new_generation: next,
            committed_offset: offset,
            maximum_body_bytes: 4096,
            maximum_records: 4,
        },
        &RequestMetadata::default(),
    )
    .unwrap();
    r.transfer_generation = next;
    r.resume_offset = offset;
    r.maximum_body_bytes = 4096;
    r.maximum_records = 4;
}

#[test]
fn two_owners_recover_and_cancel_without_regranting_stale_routes() {
    let p = VirtualVivid::start_configured_eventless(
        SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
        PresenterConfig::terminal(MediaConfig::default()),
    )
    .unwrap();
    let early = connect(&p, 40);
    assert!(!early.supports(registry::FILE_DROP));
    p.enable_file_drop_relay(true);
    assert!(!early.supports(registry::FILE_DROP));
    let a = connect(&p, 41);
    let b = connect(&p, 42);
    assert!(a.supports(registry::FILE_DROP));
    assert!(!a.supports(registry::FILE_DROP_PATH));
    let binding = bind(&a);
    bind(&b);
    let targets = p.file_drop_bindings();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0].context, targets[1].context);
    assert_ne!(targets[0].producer, targets[1].producer);
    let bytes = vec![0xb5; 1500];
    let ha = p
        .offer_file_drop(&targets[0], "collision.bin", bytes.clone())
        .unwrap();
    let hb = p
        .offer_file_drop(&targets[1], "neighbor.bin", vec![7])
        .unwrap();
    assert!(
        p.offer_file_drop(&targets[0], "second.bin", vec![])
            .is_err()
    );
    let mut ra = accepted(&a);
    let rb = accepted(&b);
    let mut idle = b.open_incoming_file_transfer(rb).unwrap();
    let mut active = a.open_incoming_file_transfer(ra).unwrap();
    assert!(b.open_incoming_file_transfer(ra).is_err());
    assert_eq!(
        b.query_file_drop(
            wire::QueryFileDrop {
                drop_id: rb.drop_id
            },
            &RequestMetadata::default()
        )
        .unwrap()
        .state,
        FileDropState::Transferring
    );
    assert!(
        a.query_file_drop(
            wire::QueryFileDrop {
                drop_id: rb.drop_id
            },
            &RequestMetadata::default()
        )
        .is_err()
    );
    active.grant(1024, 1).unwrap();
    let IncomingFileTransferEvent::Data {
        offset,
        bytes: prefix,
    } = active.read_event().unwrap()
    else {
        panic!("first credited record")
    };
    assert_eq!(offset, 0);
    assert_eq!(prefix, &bytes[..1008]);
    active.close_handle()().unwrap();
    assert!(a.open_incoming_file_transfer(ra).is_err());
    advance(&a, &mut ra, 1008);
    let mut tail = a.open_incoming_file_transfer(ra).unwrap();
    assert_eq!(
        tail.read_event().unwrap(),
        IncomingFileTransferEvent::Data {
            offset: 1008,
            bytes: bytes[1008..].to_owned()
        }
    );
    let IncomingFileTransferEvent::Finished(finish) = tail.read_event().unwrap() else {
        panic!("finish after resumed bytes")
    };
    assert_eq!(finish.sha256, <[u8; 32]>::from(Sha256::digest(&bytes)));
    p.cancel_file_drop(&hb);
    assert!(idle.read_event().is_err());
    assert_eq!(
        p.file_drop_result(&hb).unwrap(),
        Some((FileResultCode::Cancelled, String::new()))
    );
    // Receiver committed locally, but its result was lost. Replay only the finish at the durable offset.
    tail.close_handle()().unwrap();
    advance(&a, &mut ra, 1500);
    let mut replay = a.open_incoming_file_transfer(ra).unwrap();
    let IncomingFileTransferEvent::Finished(last) = replay.read_event().unwrap() else {
        panic!("replayed finish")
    };
    assert_eq!(last.sha256, finish.sha256);
    replay
        .send_result(&wire::FileResult {
            transfer_id: 9,
            transfer_generation: ra.transfer_generation,
            result: FileResultCode::AlreadyCommitted,
            committed_length: 1500,
            final_name: "collision (1).bin".into(),
            committed_path: None,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = a
            .query_file_drop(
                wire::QueryFileDrop {
                    drop_id: ra.drop_id,
                },
                &RequestMetadata::default(),
            )
            .unwrap();
        if status.state == FileDropState::Committed {
            assert_eq!(status.final_name, "collision (1).bin");
            break;
        }
        assert!(Instant::now() < deadline);
    }
    assert_eq!(
        p.file_drop_result(&ha).unwrap(),
        Some((FileResultCode::AlreadyCommitted, "collision (1).bin".into()))
    );
    p.enable_file_drop_relay(false);
    assert!(p.file_drop_bindings().is_empty());
    assert!(p.offer_file_drop(&targets[0], "stale", vec![]).is_err());
    p.enable_file_drop_relay(true);
    let new = a
        .set_file_drop_binding(&binding, &RequestMetadata::default())
        .unwrap();
    assert_ne!(new.grant_generation.get(), targets[0].grant_generation);
    assert!(p.offer_file_drop(&targets[0], "stale", vec![]).is_err());
}

#[test]
fn surface_replacement_and_target_resize_retire_only_matching_grants() {
    let p = VirtualVivid::start_configured_eventless(
        SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
        PresenterConfig::terminal(MediaConfig::default()),
    )
    .unwrap();
    p.enable_file_drop_relay(true);
    let mut a = connect(&p, 41);
    let mut b = connect(&p, 42);
    let wide = bind(&a);
    let mut surfaces = Vec::new();
    for s in [&mut a, &mut b] {
        let surface = s
            .create_surface(
                super::super::tests::surface(s.info().root_context_id, 1),
                &RequestMetadata::default(),
            )
            .unwrap();
        let exact = wire::FileDropBinding {
            surface_id: 1,
            surface_generation: surface.generation(),
            ..wide.clone()
        };
        s.set_file_drop_binding(&exact, &RequestMetadata::default())
            .unwrap();
        surfaces.push(surface);
    }
    let targets = p.file_drop_bindings();
    let offers: Vec<_> = targets
        .iter()
        .filter(|b| b.surface != 0)
        .map(|b| p.offer_file_drop(b, "test.bin", vec![1]).unwrap())
        .collect();
    let mut new_geometry = super::super::tests::surface(a.info().root_context_id, 1);
    new_geometry.logical_width += 1;
    a.update_surface(&surfaces[0], new_geometry, &RequestMetadata::default())
        .unwrap();
    assert_eq!(
        p.file_drop_result(&offers[0]).unwrap(),
        Some((FileResultCode::Cancelled, String::new()))
    );
    assert_eq!(p.file_drop_result(&offers[1]).unwrap(), None);
    let remaining = p.file_drop_bindings();
    assert_eq!(remaining.len(), 2);
    assert!(remaining.iter().any(|d| d.pane == 41 && d.surface == 0));
    p.update_metrics(41, 90, 24, (8, 16));
    let survivor = p.file_drop_bindings();
    assert_eq!(survivor.len(), 1);
    assert_eq!((survivor[0].pane, survivor[0].surface), (42, 1));
    let mut other_instance = survivor[0].clone();
    other_instance.presenter[0] ^= 1;
    assert!(
        p.offer_file_drop(&other_instance, "stale.bin", vec![1])
            .is_err()
    );
}

#[test]
fn accepted_grant_survives_destination_rotation_and_abandoned_offer_expires() {
    let p = VirtualVivid::start_configured_eventless(
        SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
        PresenterConfig::terminal(MediaConfig::default()),
    )
    .unwrap();
    p.enable_file_drop_relay(true);
    let producer = connect(&p, 23);
    let mut req = bind(&producer);
    let old = p.file_drop_bindings().pop().unwrap();
    let active = p.offer_file_drop(&old, "accepted.bin", vec![9]).unwrap();
    let transfer = accepted(&producer);
    let mut parked = producer.open_incoming_file_transfer(transfer).unwrap();
    req.producer_epoch = req.producer_epoch.advance().unwrap();
    req.destination = Some(wire::FileDropDestination::DesktopFolder);
    req.acceptance_timeout_us = wire::MIN_FILE_DROP_DEADLINE_US;
    producer
        .set_file_drop_binding(&req, &RequestMetadata::default())
        .unwrap();
    assert!(p.offer_file_drop(&old, "stale", Vec::new()).is_err());
    let new = p.file_drop_bindings().pop().unwrap();
    let pending = p.offer_file_drop(&new, "pending.bin", vec![1]).unwrap();
    assert_eq!(p.file_drop_result(&active).unwrap(), None);
    // Only the independent maintenance worker runs while both producer and gateway wait.
    loop {
        if let SessionEvent::FileDropCancelled(cancelled) = producer
            .wait_event(Duration::from_secs(2))
            .unwrap()
            .expect("timeout cancellation")
        {
            assert_eq!(cancelled.binding.drop_id, pending.id);
            break;
        }
    }
    assert_eq!(
        p.file_drop_result(&pending).unwrap(),
        Some((FileResultCode::Cancelled, String::new()))
    );
    parked.grant(1024, 1).unwrap();
    assert_eq!(
        parked.read_event().unwrap(),
        IncomingFileTransferEvent::Data {
            offset: 0,
            bytes: vec![9]
        }
    );
    assert!(matches!(
        parked.read_event().unwrap(),
        IncomingFileTransferEvent::Finished(_)
    ));
    parked
        .send_result(&wire::FileResult {
            transfer_id: 9,
            transfer_generation: transfer.transfer_generation,
            result: FileResultCode::Committed,
            committed_length: 1,
            final_name: "accepted.bin".into(),
            committed_path: None,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while p.file_drop_result(&active).unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[test]
fn withdrawing_stops_new_offers_and_explicit_revocation_leaves_the_other_owner_intact() {
    let p = VirtualVivid::start_configured_eventless(
        SocketListener::bind("tcp:127.0.0.1:0").unwrap(),
        PresenterConfig::terminal(MediaConfig::default()),
    )
    .unwrap();
    p.enable_file_drop_relay(true);
    let a = connect_with_withdraw(&p, 41, true);
    let b = connect(&p, 42);
    assert!(a.supports(registry::FILE_DROP_WITHDRAW));
    assert!(!b.supports(registry::FILE_DROP_WITHDRAW));
    let mut guard = crate::FileDropBindingGuard::new();
    bind_with_guard(&a, &mut guard);
    let peer_route = bind(&b);
    let targets = p.file_drop_bindings();
    assert_eq!(targets[0].context, targets[1].context);
    let meta = RequestMetadata::default();
    let active = p.offer_file_drop(&targets[0], "a.bin", vec![3]).unwrap();
    let neighbor = p.offer_file_drop(&targets[1], "b.bin", vec![7]).unwrap();
    let ar = accepted(&a);
    let br = accepted(&b);
    assert_eq!(ar.transfer_id, br.transfer_id);
    let mut lane = a.open_incoming_file_transfer(ar).unwrap();
    let mut peer_lane = b.open_incoming_file_transfer(br).unwrap();
    let route = bind_with_guard(&a, &mut guard);
    let second_grant = p.file_drop_bindings().remove(0);
    let pending = p
        .offer_file_drop(&second_grant, "pending.bin", vec![1])
        .unwrap();
    let late = receive_offer(&a);
    assert_eq!(late.binding.drop_id, pending.id);
    let disabled = guard.withdraw().unwrap();
    let refused = wire::FileDropBinding {
        context_id: peer_route.context_id,
        ..disabled.clone()
    };
    assert_eq!(
        b.withdraw_file_drop_binding(&refused, &meta)
            .unwrap_err()
            .kind(),
        io::ErrorKind::Unsupported
    );
    let error = b
        .request(
            messages::WITHDRAW_FILE_DROP_BINDING,
            refused.surface_id,
            refused.payload().unwrap(),
            &meta,
            None,
            None,
        )
        .unwrap_err();
    assert_eq!(
        error
            .get_ref()
            .unwrap()
            .downcast_ref::<crate::PresenterError>()
            .unwrap()
            .code,
        messages::ERROR_UNSUPPORTED_PROFILE
    );
    let withdrawn = a.withdraw_file_drop_binding(&disabled, &meta).unwrap();
    assert_eq!(withdrawn.state, wire::FileDropBindingState::Disabled);
    assert_eq!(
        a.file_drop_receiver()
            .withdraw_file_drop_binding(&disabled, &meta)
            .unwrap(),
        withdrawn
    );
    assert!(a.set_file_drop_binding(&disabled, &meta).is_err());
    assert!(a.set_file_drop_binding(&route, &meta).is_err());
    assert_eq!(p.file_drop_bindings(), vec![targets[1].clone()]);
    assert!(
        p.offer_file_drop(&second_grant, "again.bin", vec![0])
            .is_err()
    );
    let cancelled = Some((FileResultCode::Cancelled, String::new()));
    assert_eq!(p.file_drop_result(&pending).unwrap(), cancelled);
    assert!(
        a.accept_file_drop(
            wire::AcceptFileDrop {
                binding: late.binding,
                transfer_id: 19,
                transfer_generation: FileTransferGeneration::ONE,
                maximum_record_body: 1024,
                initial_maximum_records: 0,
                initial_maximum_body_bytes: 0,
            },
            &meta
        )
        .is_err()
    );
    assert_eq!(p.file_drop_result(&active).unwrap(), None);
    lane.grant(1024, 1).unwrap();
    assert_eq!(
        lane.read_event().unwrap(),
        IncomingFileTransferEvent::Data {
            offset: 0,
            bytes: vec![3]
        }
    );
    guard.handle_bound(withdrawn).unwrap();
    assert!(guard.withdraw().is_err());
    let revoke = guard.disable().unwrap();
    let revoked = a.set_file_drop_binding(&revoke, &meta).unwrap();
    guard.handle_bound(revoked).unwrap();
    assert!(guard.disable().is_err());
    assert_eq!(p.file_drop_result(&active).unwrap(), cancelled);
    assert_eq!(p.file_drop_result(&neighbor).unwrap(), None);
    peer_lane.grant(1024, 1).unwrap();
    assert_eq!(
        peer_lane.read_event().unwrap(),
        IncomingFileTransferEvent::Data {
            offset: 0,
            bytes: vec![7]
        }
    );
    assert!(matches!(
        peer_lane.read_event().unwrap(),
        IncomingFileTransferEvent::Finished(_)
    ));
    peer_lane
        .send_result(&wire::FileResult {
            transfer_id: br.transfer_id,
            transfer_generation: br.transfer_generation,
            result: FileResultCode::Committed,
            committed_length: 1,
            final_name: "b.bin".into(),
            committed_path: None,
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(result) = p.file_drop_result(&neighbor).unwrap() {
            assert_eq!(result, (FileResultCode::Committed, "b.bin".into()));
            break;
        }
        assert!(Instant::now() < deadline, "peer did not commit");
        std::thread::yield_now();
    }
}
