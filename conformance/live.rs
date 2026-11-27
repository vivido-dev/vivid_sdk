//! Qualify the Rust producer against an isolated headless Vivido pane.
use std::io;
use std::time::{Duration, Instant};

use vivid_protocol::file_drop::{
    AcceptFileDrop, CancelFileDrop, FileDropDestination, QueryFileDrop,
};
use vivid_protocol::revision::{FileTransferGeneration, SurfaceGeneration};
use vivid_sdk::{
    CORE_CONTROL, CleanupPolicy, FILE_DROP, FILE_DROP_WITHDRAW, FileDropBindingGuard, LIVE_MEDIA,
    LaneClass, LeaseConnection, ProducerConfig, RequestMetadata, SLOT_RASTER, Session,
    SessionEvent, SessionLeaseBuilder, SurfaceBuilder, TERMINAL_SURFACE, TrackBuilder, TrackMode,
};

pub(super) fn run() -> io::Result<serde_json::Value> {
    let mut profiles = vec![
        CORE_CONTROL.to_owned(),
        LIVE_MEDIA.to_owned(),
        TERMINAL_SURFACE.to_owned(),
    ];
    profiles.sort();
    let mut required = profiles.clone();
    required.extend([FILE_DROP.to_owned(), FILE_DROP_WITHDRAW.to_owned()]);
    required.sort();
    let mut root = Session::connect(ProducerConfig {
        required_profiles: required,
        optional_profiles: vec![],
        ..ProducerConfig::default()
    })?;
    let meta = RequestMetadata::default();
    let context = root.info().root_context_id;
    let (definition, secret) = SessionLeaseBuilder::new(context, (1 << 53) + 1)
        .permitted_profiles(profiles.clone())
        .cleanup_policy(CleanupPolicy::SuspendOnUncleanLoss)
        .disconnect_grace_us(12_000_000)
        .contract(root.info().resource_contract.clone())
        .build()?;
    let grant = root.create_session_lease(&definition, &meta)?;
    let prepare = |handle: &mut LeaseConnection| {
        handle.prepare(
            ProducerConfig {
                required_profiles: profiles.clone(),
                optional_profiles: vec![],
                ..ProducerConfig::default()
            },
            Duration::from_secs(5),
        )
    };
    let mut activation = LeaseConnection::activation(context, secret)?;
    prepare(&mut activation)?;
    let mut original = activation.connect()?;
    let surface = original.create_surface(SurfaceBuilder::new(&original, 2, 2)?.build()?, &meta)?;
    let config = TrackBuilder::detached(
        surface.context_id(),
        surface.id(),
        SLOT_RASTER,
        TrackMode::Live,
        LaneClass::Bulk,
    )
    .raster(2, 2)?
    .build(&original.info().resource_contract, original.allocate_id()?)?;
    let track = original.create_track(config, &meta)?;
    let before = original.info().clone();
    let mut ticket = LeaseConnection::resume(&original)?;
    let mut retired = LeaseConnection::resume(&original)?;
    prepare(&mut ticket)?;
    prepare(&mut retired)?;
    drop(original);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut resumed = loop {
        match ticket.connect() {
            Ok(session) => break session,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error),
        }
    };
    resumed.adopt_surface(&surface)?;
    resumed.adopt_track(&track)?;
    let after = resumed.info().clone();
    drop(resumed);
    let stale = retired.connect().is_err();
    root.revoke_session_lease(context, grant.lease_id, &meta)?;
    let binding = FileDropBindingGuard::default().enable(
        context,
        0,
        SurfaceGeneration::ZERO,
        FileDropDestination::ShellCwd,
        65536,
        8,
        4,
        4096,
        20_000_000,
        5_000_000,
    )?;
    let binding = root.set_file_drop_binding(&binding, &meta)?;
    std::fs::write(
        std::env::var_os("VIVID_CONFORMANCE_READY")
            .ok_or_else(|| io::Error::other("missing ready path"))?,
        [],
    )?;
    let deadline = Instant::now() + Duration::from_secs(8);
    let offer = loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(|| io::Error::other("file offer timed out"))?;
        if let Some(SessionEvent::FileDropOffered(offer)) = root.wait_event(remaining)? {
            break offer;
        }
    };
    let accepted = root.accept_file_drop(
        AcceptFileDrop {
            binding: offer.binding,
            transfer_id: 17,
            transfer_generation: FileTransferGeneration::new(1),
            maximum_record_body: 4096,
            initial_maximum_body_bytes: 4096,
            initial_maximum_records: 1,
        },
        &meta,
    )?;
    let tuple = offer.binding;
    root.withdraw_file_drop_binding(
        &vivid_sdk::disabled_file_drop_binding(
            tuple.producer_epoch.advance()?,
            context,
            0,
            SurfaceGeneration::ZERO,
        ),
        &meta,
    )?;
    let after_withdraw = root.query_file_drop(
        QueryFileDrop {
            drop_id: tuple.drop_id,
        },
        &meta,
    )?;
    let mut transfer =
        root.open_incoming_file_transfer(vivid_sdk::IncomingFileTransferRequest {
            producer_epoch: tuple.producer_epoch,
            grant_generation: tuple.grant_generation,
            context_id: tuple.context_id,
            surface_id: tuple.surface_id,
            surface_generation: tuple.surface_generation,
            drop_id: tuple.drop_id,
            transfer_id: 17,
            transfer_generation: FileTransferGeneration::new(1),
            resume_offset: 0,
            declared_length: offer.declared_length,
            maximum_record_body: 4096,
            maximum_body_bytes: 4096,
            maximum_records: 1,
        })?;
    transfer.set_read_deadline(Some(Duration::from_secs(4)))?;
    let vivid_sdk::IncomingFileTransferEvent::Data { offset, bytes } = transfer.read_event()?
    else {
        return Err(io::Error::other("expected file data"));
    };
    if !bytes.iter().all(|byte| *byte == b'x') {
        return Err(io::Error::other("wrong file data"));
    }
    transfer.close_handle()()?;
    drop(transfer);
    root.cancel_file_drop(
        CancelFileDrop {
            binding: offer.binding,
            reason: 1,
        },
        &meta,
    )?;
    let status = root.query_file_drop(
        QueryFileDrop {
            drop_id: offer.binding.drop_id,
        },
        &meta,
    )?;
    root.close()?;
    Ok(serde_json::json!({
        "lease":{"id":grant.lease_id.to_string(),"sameSession":before.session_id==after.session_id,
          "generations":[before.resume_generation,after.resume_generation],"staleRejected":stale},
        "fileDrop":{"afterWithdraw":after_withdraw.state as u64,"received":bytes.len(),"offset":offset,"binding":binding.state as u64,"transfer":accepted.transfer_id,"state":status.state as u64,
          "committedOffset":status.committed_offset}
    }))
}
