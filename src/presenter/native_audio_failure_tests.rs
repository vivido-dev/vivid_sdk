//! Output failure remains observable while a native audio ring is saturated.

// Rust guideline compliant 2026-10-07
use super::super::native_sync_tests::av;
use super::*;

fn scope(presenter: &VirtualVivid, peer: &av::Peer) -> Admission {
    let key = TrackKey {
        surface: SurfaceKey {
            session: peer.session.info().session_id,
            context: 1,
            surface: 1,
        },
        track: 1,
    };
    let state = lock(&presenter.state);
    let track = &state.tracks[&key];
    Admission::capture(
        &state,
        key,
        track.state.channel_generation,
        track.channel_writer.as_ref().unwrap(),
    )
    .unwrap()
}

#[test]
fn a_wide_device_charges_only_its_difference_and_leaves_another_owner_alone() {
    let (presenter, mut host) = av::fixture();
    let wide = av::Peer::new(&presenter, 0);
    let peer = av::Peer::new(&presenter, 16);
    drop(host.prepare(1, 1.).unwrap());
    let (wide, peer) = (scope(&presenter, &wide), scope(&presenter, &peer));
    let mut state = lock(&presenter.state);
    let used = |state: &State| -> usize {
        state
            .native_charges
            .iter()
            .filter(|(_, token)| token.strong_count() != 0)
            .map(|(bytes, _)| *bytes)
            .sum()
    };
    let before = used(&state);
    admit_ring(&mut state, &wide, STANDARD_RING_SAMPLES).unwrap();
    assert_eq!(used(&state), before);
    // Sixteen channels at 48 kHz need twice the standard two seconds.
    let ring = 2 * STANDARD_RING_SAMPLES;
    admit_ring(&mut state, &wide, ring).unwrap();
    let grown = before + sample_bytes(STANDARD_RING_SAMPLES).unwrap();
    assert_eq!(used(&state), grown);
    // A replacement worker on the same or a smaller device reuses the room.
    admit_ring(&mut state, &wide, ring).unwrap();
    admit_ring(&mut state, &wide, STANDARD_RING_SAMPLES).unwrap();
    assert_eq!(used(&state), grown);
    state.config.media.aggregate_retained_bytes = grown as u64;
    assert!(admit_ring(&mut state, &peer, ring).is_err());
    assert_eq!(used(&state), grown);
    assert!(state.tracks[&peer.key].audio_reservation.is_some());
    assert!(state.tracks[&wide.key].audio_reservation.is_some());
}

#[test]
fn stopped_full_ring_does_not_wait_for_space_before_reporting_failure() {
    let (presenter, _host) = av::fixture();
    let peer = av::Peer::new(&presenter, 0);
    let scope = scope(&presenter, &peer);
    let output = Output::test_output();
    let channel = output.channel(1).unwrap();
    let capacity = output.ring_capacity_samples() as usize;
    assert_eq!(channel.try_push(&vec![0.25; capacity]).unwrap(), capacity);
    assert_eq!(output.buffered_samples(), capacity as u64);
    output.stop();
    let control = Control::default();
    let shared = Arc::downgrade(&presenter.state);
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::scope(|threads| {
        threads.spawn(|| {
            let mut staging = Staging {
                shared: &shared,
                scope: &scope,
                control: &control,
                output: &output,
                channel: &channel,
                timeline: timeline::Timeline::default(),
                timed: true,
            };
            sender.send(staging.enqueue(&[0.25, 0.25], true)).unwrap();
        });
        let observed = receiver.recv_timeout(Duration::from_secs(1));
        // Release the worker even when the regression returns to waiting for
        // impossible ring space. Scope exit joins it even if the assertion fails.
        control.stop();
        assert!(
            matches!(observed, Ok(Err(_))),
            "failure was not observed: {observed:?}"
        );
    });
}
