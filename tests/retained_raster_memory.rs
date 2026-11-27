//! Heap high-water measurements on real SDK producers, capture and projection.
#![cfg(feature = "presenter")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::HashSet;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use vivid_protocol::cbor::Value;
use vivid_protocol::messages::LaneClass;
use vivid_sdk::presenter::{CaptureContent, MediaConfig, MediaEvent, SocketListener, VirtualVivid};
use vivid_sdk::{
    Fit, ProducerAuthentication, ProducerConfig, RasterDeltaOperation, RequestMetadata,
    SLOT_RASTER, SceneNode, Session, SurfaceBuilder, TrackBuilder, TrackChannel, TrackMode,
};

const SIDE: u32 = 1024;
const CANVAS: usize = SIDE as usize * SIDE as usize * 4;

#[global_allocator]
static ALLOCATOR: Counting = Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static HIGH: AtomicUsize = AtomicUsize::new(0);
static ALLOCATED: AtomicUsize = AtomicUsize::new(0);
struct Counting;

fn added(size: usize) {
    let current = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    ALLOCATED.fetch_add(size, Ordering::Relaxed);
    HIGH.fetch_max(current, Ordering::Relaxed);
}
// SAFETY: sizes, pointers and alignments are forwarded unchanged to System. The counters
// perform no allocation; failed allocations do not add live bytes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller supplies a valid layout.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            added(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Ordering::Relaxed);
        // SAFETY: the pointer and allocation layout are the original System pair.
        unsafe {
            System.dealloc(p, l);
        }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        // SAFETY: this is the caller's valid System allocation and new size.
        let new = unsafe { System.realloc(p, l, n) };
        if !new.is_null() {
            LIVE.fetch_sub(l.size(), Ordering::Relaxed);
            added(n);
        }
        new
    }
}

struct Sample {
    live: usize,
    allocated: usize,
}
impl Sample {
    fn start() -> Self {
        let live = LIVE.load(Ordering::Relaxed);
        HIGH.store(live, Ordering::Relaxed);
        Self {
            live,
            allocated: ALLOCATED.load(Ordering::Relaxed),
        }
    }
    fn report(self, stage: &str) {
        let live = LIVE.load(Ordering::Relaxed);
        let peak = HIGH.load(Ordering::Relaxed);
        let allocated = ALLOCATED.load(Ordering::Relaxed);
        eprintln!(
            "{stage} baseline={} live={} peak={} allocated={}",
            self.live,
            live,
            peak,
            allocated - self.allocated
        );
    }
}

struct Owner {
    session: Session,
    track: vivid_sdk::Track,
    channel: TrackChannel,
    fill: Vec<u8>,
}
fn owner(p: &VirtualVivid, pane: u64, expect_capacity: bool) -> io::Result<Owner> {
    p.update_metrics(pane, 80, 24, (8, 16));
    let endpoint = p.endpoint();
    let mut session = Session::connect(ProducerConfig {
        endpoint_control: Some(endpoint.clone()),
        endpoint_interactive: Some(endpoint.clone()),
        endpoint_realtime: Some(endpoint.clone()),
        endpoint_bulk: Some(endpoint),
        authentication: ProducerAuthentication::root_hex(&p.issue_pane_capability(pane)?)?,
        ..ProducerConfig::default()
    })?;
    let mut def = SurfaceBuilder::new(&session, SIDE.into(), SIDE.into())?.build()?;
    def.surface_id = 9;
    let surface = session.create_surface(def, &RequestMetadata::default())?;
    let track = TrackBuilder::new(&surface, SLOT_RASTER, TrackMode::Live, LaneClass::Bulk)
        .raster(SIDE, SIDE)?
        .max_rate_millihertz(15_000)
        .raster_deltas(2, cfg!(feature = "native-media"))
        .max_encoded_bps(600_000_000)
        .build(&session.info().resource_contract, 11)?;
    let mut probe = track.clone();
    probe.track_id = 0;
    assert_eq!(session.probe_track(&probe)?.supported, expect_capacity);
    let track = session.create_track(track, &RequestMetadata::default())?;
    let channel = session.open_track_channel(&track)?;
    session.create_node(
        &SceneNode {
            owning_context_id: surface.context_id(),
            node_id: 21,
            surface_context_id: surface.context_id(),
            surface_id: 9,
            geometry: vec![
                (0, Value::Unsigned(1)),
                (1, Value::Unsigned(0)),
                (2, Value::Unsigned(0)),
                (3, Value::Unsigned(80_u64 << 32)),
                (4, Value::Unsigned(24_u64 << 32)),
                (5, Value::Unsigned(1)),
            ],
            fit: Fit::Contain,
            linear_sampling: true,
            z_index: 0,
            visible: true,
            opacity: u16::MAX,
            clip: None,
        },
        &RequestMetadata::default(),
    )?;
    Ok(Owner {
        session,
        track,
        channel,
        fill: vec![u8::try_from(pane).unwrap(); CANVAS],
    })
}

fn observe(p: &VirtualVivid, pane: u64) -> Arc<[u8]> {
    let capture = p.capture_pane(pane, 0);
    let CaptureContent::Raster(canvas) = &capture.layers[0].content else {
        panic!("missing raster");
    };
    let projection = p.projection_snapshot(&HashSet::from([pane]));
    let projected = projection.sources[0].retained_raster.as_ref().unwrap();
    assert!(Arc::ptr_eq(&canvas.pixels, &projected.pixels));
    assert_eq!(canvas.pixels.len(), CANVAS);
    Arc::clone(&canvas.pixels)
}

fn sends(
    owners: &[Owner],
    p: &VirtualVivid,
    rx: &mpsc::Receiver<MediaEvent>,
    id: u64,
    side: u32,
) -> io::Result<()> {
    std::thread::scope(|s| -> io::Result<()> {
        let handles = owners
            .iter()
            .map(|owner| {
                s.spawn(move || {
                    if id == 1 {
                        owner.channel.send_raster(
                            1,
                            id,
                            &owner.fill,
                            cfg!(feature = "native-media"),
                        )
                    } else {
                        let rgba = &owner.fill[..side as usize * side as usize * 4];
                        owner.channel.send_raster_delta(
                            1,
                            id,
                            id - 1,
                            0,
                            0,
                            &[RasterDeltaOperation::Overwrite {
                                x: 0,
                                y: 0,
                                width: side,
                                height: side,
                                rgba,
                            }],
                            cfg!(feature = "native-media"),
                        )
                    }
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().unwrap()?;
        }
        Ok(())
    })?;
    for _ in owners {
        let e = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        p.complete_bridge_delivery(e.delivery_id, true);
    }
    Ok(())
}

#[test]
fn concurrent_variable_deltas_share_snapshots_and_bound_retained_storage() -> io::Result<()> {
    let (tx, rx) = mpsc::sync_channel(4);
    let p = VirtualVivid::start_with_events(
        SocketListener::bind("tcp:127.0.0.1:0")?,
        MediaConfig {
            aggregate_retained_bytes: 2 * CANVAS as u64,
            ..MediaConfig::default()
        },
        Some(tx),
    )?;
    let mut owners = [owner(&p, 7, true)?, owner(&p, 8, true)?];
    let m = Sample::start();
    sends(&owners, &p, &rx, 1, SIDE)?;
    m.report("two full frames");
    let m = Sample::start();
    let snapshots = [observe(&p, 7), observe(&p, 8)];
    m.report("capture and project");
    assert!(!Arc::ptr_eq(&snapshots[0], &snapshots[1]));
    for owner in &mut owners {
        let next = owner.fill[0] + 10;
        owner.fill.fill(next);
    }
    let m = Sample::start();
    sends(&owners, &p, &rx, 2, 1)?;
    m.report("pinned one-pixel updates");
    let backing = snapshots
        .iter()
        .enumerate()
        .map(|(i, old)| {
            let current = observe(&p, 7 + i as u64);
            assert!(!Arc::ptr_eq(old, &current));
            let original = 7 + u8::try_from(i).unwrap();
            assert_eq!(old[0], original);
            assert_eq!(current[..4], [original + 10; 4]);
            assert_eq!(current[4..8], [original; 4]);
            Arc::as_ptr(&current).cast::<u8>()
        })
        .collect::<Vec<_>>();
    drop(snapshots);
    let m = Sample::start();
    for (idx, side) in [SIDE, 8, 128, 1, 512, 16, SIDE, 32, 256, 4, 64, SIDE]
        .into_iter()
        .enumerate()
    {
        sends(&owners, &p, &rx, 3 + idx as u64, side)?;
    }
    // All 24 updates reused the same two canvases. Only small transport/control
    // allocations may outlive a delivery acknowledgement.
    assert!(LIVE.load(Ordering::Relaxed).abs_diff(m.live) < CANVAS / 8);
    m.report("24 variable delta sends");
    for (i, &address) in backing.iter().enumerate() {
        let current = observe(&p, 7 + i as u64);
        assert_eq!(Arc::as_ptr(&current).cast::<u8>(), address);
        assert!(
            current
                .iter()
                .all(|byte| *byte == 17 + u8::try_from(i).unwrap())
        );
    }
    // A raw full frame also reuses exclusive storage. A pinned peer's full
    // replacement instead keeps the captured generation intact.
    let pinned = observe(&p, 8);
    for (i, owner) in owners.iter_mut().enumerate() {
        owner.fill.fill(27 + u8::try_from(i).unwrap());
        owner.channel.send_raster(1, 15, &owner.fill, false)?;
        let event = rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(io::Error::other)?;
        p.complete_bridge_delivery(event.delivery_id, true);
    }
    assert_eq!(Arc::as_ptr(&observe(&p, 7)).cast::<u8>(), backing[0]);
    assert_eq!(pinned[0], 18);
    assert_eq!(observe(&p, 8)[0], 28);
    drop(pinned);
    let error = owner(&p, 9, false)
        .err()
        .expect("third active raster must exceed the budget");
    assert_eq!(
        error
            .get_ref()
            .and_then(|cause| cause.downcast_ref::<vivid_sdk::PresenterError>())
            .unwrap()
            .code,
        vivid_protocol::messages::ERROR_LIMIT_EXCEEDED,
    );
    owners[0]
        .session
        .destroy_track(&owners[0].track, &RequestMetadata::default())?;
    let replacement = owner(&p, 10, true)?;
    sends(std::slice::from_ref(&replacement), &p, &rx, 1, SIDE)?;
    assert_eq!(observe(&p, 10)[0], 10);
    assert_eq!(observe(&p, 8)[0], 28);
    replacement.session.close()?;
    for owner in owners {
        owner.session.close()?;
    }
    Ok(())
}
