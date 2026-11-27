//! Print this SDK's canonical conformance report.
//!
//! Every binding runs the same scenarios and prints the same report, so the comparison is
//! between languages rather than between expectations: a value that drifts in one of them shows
//! up as a diff rather than as a subtly different wire value at runtime.
//!
//! Run with:
//!
//! ```sh
//! cargo run --example conformance --features presenter
//! ```

#[path = "../../conformance/live.rs"]
mod live;

use std::collections::BTreeMap;
use std::time::Duration;

use vivid_protocol::messages::LaneClass;
use vivid_sdk::presenter::{
    CaptureContent, MediaConfig, PresenterListener, SocketListener, VirtualVivid,
};
use vivid_sdk::{
    ConstantValue, GENERIC_CONTENT, MILESTONE_OUTPUT_READY, ProducerAuthentication, ProducerConfig,
    RequestMetadata, SLOT_RASTER, Session, SlotBinding, SurfaceBuilder, SurfaceRole, TrackBuilder,
    TrackMode, TrackWaitCondition, constant_table,
};

/// The frame every binding presents and reads back.
const PIXELS: [u8; 16] = [
    255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
];
const PANE: u64 = 1;

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--live") {
        println!("{}", live::run().expect("live lease and transfer scenario"));
        return;
    }
    let mut report: BTreeMap<&str, String> = BTreeMap::new();
    report.insert("constants", constants());
    report.insert("raster", raster());
    report.insert("validation", validation());
    report.insert(
        "input",
        input().expect("desktop input scenario").to_string(),
    );
    report.insert(
        "playback",
        playback().expect("timed playback scenario").to_string(),
    );
    let body = report
        .iter()
        .map(|(key, value)| format!("  {key:?}: {value}"))
        .collect::<Vec<_>>()
        .join(",\n");
    println!("{{\n{body}\n}}");
}

/// Every constant the SDK exposes, as name to value, in a stable order.
fn constants() -> String {
    let entries = constant_table()
        .iter()
        .map(|(name, value)| {
            let rendered = match value {
                ConstantValue::Text(text) => format!("{text:?}"),
                ConstantValue::Number(number) => number.to_string(),
            };
            format!("{name:?}: {rendered}")
        })
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{entries}}}")
}

/// Present one frame and read it back, reporting what the presenter retained.
fn raster() -> String {
    let listener = SocketListener::bind("tcp:127.0.0.1:0").expect("bind a loopback presenter");
    let endpoint = listener.endpoint();
    let presenter = VirtualVivid::start(listener, MediaConfig::default()).expect("start");
    let capability = presenter.issue_pane_capability(PANE).expect("capability");
    presenter.update_metrics(PANE, 80, 24, (8, 16));

    let mut session = Session::connect(ProducerConfig {
        endpoint_control: Some(endpoint),
        authentication: ProducerAuthentication::root_hex(&capability).expect("root auth"),
        ..ProducerConfig::default()
    })
    .expect("connect");

    let surface = session
        .create_surface(
            SurfaceBuilder::new(&session, 2, 2)
                .expect("surface builder")
                .titled(SurfaceRole::Figure, "conformance")
                .semantic(
                    GENERIC_CONTENT,
                    vivid_sdk::CoordinateModel::DesktopLogicalPixels,
                )
                .build()
                .expect("surface"),
            &RequestMetadata::default(),
        )
        .expect("create surface");

    let contract = session.info().resource_contract.clone();
    let configuration = TrackBuilder::detached(
        surface.context_id(),
        surface.id(),
        SLOT_RASTER,
        TrackMode::Live,
        LaneClass::Bulk,
    )
    .raster(2, 2)
    .expect("raster builder")
    .build(&contract, session.allocate_id().expect("track id"))
    .expect("track configuration");
    let track = session
        .create_track(configuration, &RequestMetadata::default())
        .expect("create track");

    // Place the node before sending: activation composites the node, and a surface with no
    // node has nothing a presenter could present.
    session
        .place_terminal_surface(
            &surface,
            1,
            0,
            0,
            2_i64 << 32,
            2_i64 << 32,
            vivid_sdk::TEXT_LAYER_BETWEEN_BACKGROUND_AND_GLYPH,
        )
        .expect("place the node");

    let channel = session.open_track_channel(&track).expect("channel");
    channel
        .send_raster(0, 1, &PIXELS, false)
        .expect("send the frame");
    session
        .wait_track(
            &track,
            TrackWaitCondition::MilestoneSet,
            Some(MILESTONE_OUTPUT_READY),
            30_000_000,
        )
        .expect("output ready");
    session
        .activate_tracks(
            &surface,
            &[SlotBinding {
                slot: SLOT_RASTER,
                track_id: track.id(),
                expected_channel_generation: track.channel_generation(),
                required_milestone: MILESTONE_OUTPUT_READY,
            }],
            &RequestMetadata::default(),
        )
        .expect("activate");

    let retained = presenter.wait_for_retained_media(PANE, Duration::from_secs(5));
    let capture = presenter.capture_pane(PANE, 0);
    let (kind, pixels) = match capture.layers.first().map(|layer| &layer.content) {
        Some(CaptureContent::Raster(raster)) => ("raster", raster.pixels.to_vec()),
        Some(CaptureContent::EncodedImage(_)) => ("encodedImage", Vec::new()),
        None => ("none", Vec::new()),
    };

    let _ = channel.eos();
    session.close().expect("goodbye");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !presenter.capture_pane(PANE, 0).layers.is_empty() && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(10));
    }
    let after = presenter.capture_pane(PANE, 0).layers.len();

    format!(
        "{{\"afterClose\":{after},\"retained\":{retained},\"layers\":{},\"skipped\":{},\"contentKind\":{kind:?},\"pixels\":[{}]}}",
        capture.layers.len(),
        capture.skipped.len(),
        pixels
            .iter()
            .map(|byte| byte.to_string())
            .collect::<Vec<_>>()
            .join(",")
    )
}

fn validation() -> String {
    let session = Session::connect(ProducerConfig::offline()).expect("offline session");
    let rejected = |width| {
        TrackBuilder::detached(1, 2, SLOT_RASTER, TrackMode::Live, LaneClass::Bulk)
            .raster(width, 2)
            .and_then(|builder| builder.build(&session.info().resource_contract, 3))
            .and_then(|config| config.validate(false).map_err(std::io::Error::other))
            .is_err()
    };
    serde_json::json!({
        "zeroRasterWidth": rejected(0),
        "oversizedRasterWidth": rejected(8193),
    })
    .to_string()
}

fn input() -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    use vivid_protocol::revision::{InputEpoch, SurfaceGeneration};
    use vivid_sdk::{INPUT_CLASS_KEYBOARD, InputBinding, InputLaneEvent};

    let session = Session::connect(ProducerConfig {
        endpoint_control: Some(std::env::var("VIVID_CONFORMANCE_INPUT_ENDPOINT")?),
        authentication: ProducerAuthentication::root_hex(&std::env::var(
            "VIVID_CONFORMANCE_INPUT_SECRET",
        )?)?,
        ..ProducerConfig::desktop()
    })?;
    let lane = session.open_input_lane(1)?;
    let enabled = lane.set_binding(&InputBinding {
        producer_epoch: InputEpoch::new(1),
        context_id: 1,
        surface_id: 1,
        surface_generation: SurfaceGeneration::new(1),
        requested_classes: INPUT_CLASS_KEYBOARD,
        reason: 0,
        requested_watchdog_us: 2_000_000,
    })?;
    let Some(InputLaneEvent::Reset(reset)) = lane.wait_event(Duration::from_secs(2))? else {
        return Err("expected input reset".into());
    };
    let disabled = lane.set_binding(&InputBinding {
        producer_epoch: InputEpoch::new(2),
        context_id: 0,
        surface_id: 0,
        surface_generation: SurfaceGeneration::ZERO,
        requested_classes: 0,
        reason: 1,
        requested_watchdog_us: 0,
    })?;
    lane.close()?;
    session.close()?;
    let tuple = reset.binding;
    Ok(serde_json::json!({
        "enabled": enabled.state, "classes": enabled.effective_classes,
        "reset": [tuple.producer_epoch.get(), tuple.grant_generation.get(), tuple.context_id,
                  tuple.surface_id, tuple.surface_generation.get(), reset.reason],
        "disabled": disabled.state, "disabledClasses": disabled.effective_classes,
    }))
}

fn playback() -> std::io::Result<serde_json::Value> {
    use vivid_protocol::media::AudioPacket;
    use vivid_protocol::track::KindConfiguration;
    use vivid_sdk::{SLOT_AUDIO, recover_channel};

    let mut session = Session::connect(ProducerConfig::offline())?;
    let surface = session.create_surface(
        SurfaceBuilder::new(&session, 2, 2)?.build()?,
        &RequestMetadata::default(),
    )?;
    let mut config = TrackBuilder::detached(
        surface.context_id(),
        surface.id(),
        SLOT_AUDIO,
        TrackMode::Timed,
        LaneClass::Realtime,
    )
    .audio(48_000, 1)
    .build(&session.info().resource_contract, session.allocate_id()?)?;
    if let KindConfiguration::Audio(audio) = &mut config.kind {
        audio.extradata = b"OpusHead\x01\x01\0\0\x80\xbb\0\0\0\0\0".to_vec();
    }
    let track = session.create_track(config, &RequestMetadata::default())?;
    let channel = session.open_track_channel(&track)?;
    channel.send_audio(AudioPacket {
        epoch: 0,
        packet_id: (1 << 53) + 1,
        pts_us: -20_000,
        dts_us: -20_000,
        duration_us: 20_000,
        trim_start_samples: 0,
        trim_end_samples: 0,
        data: &[0, 0],
    })?;
    let before = session.query_track(&track)?;
    session.play(&track, 0, 20_000, 100_000)?;
    session.pause(&track)?;
    session.flush(&track, 1)?;
    let stale = session.flush(&track, 1).is_err();
    let _sender = recover_channel(&mut session, &track, &[0, 0])?;
    let after = session.query_track(&track)?;
    session.close()?;
    Ok(serde_json::json!({
        "mode": before.mode as u64, "firstId": before.last_media_id.to_string(),
        "firstGeneration": before.channel_generation.get(), "staleEpochRejected": stale,
        "epoch": after.media_epoch, "recoveredGeneration": after.channel_generation.get(),
        "recoveredId": after.last_media_id.to_string()
    }))
}
