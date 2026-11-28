from __future__ import annotations

import asyncio
import hashlib
import json
import zlib
from pathlib import Path

import pytest

import vivid_sdk as vivid
from vivid_sdk import aio


def raster_config() -> vivid.RasterTrackConfig:
    return vivid.RasterTrackConfig(width=2, height=2)


def test_session_profiles_and_redacted_repr() -> None:
    secret = "11" * 32
    session = vivid.connect(dry_run=True, root_secret=secret)
    try:
        info = vivid.session_info(session)
        assert info.session_id == 1
        assert info.root_context_id == 1
        assert info.target_profile == vivid.PROFILE_TERMINAL_SURFACE
        assert vivid.supports(session, vivid.PROFILE_CORE)
        assert vivid.supports(session, vivid.PROFILE_LIVE_MEDIA)
        assert secret not in repr(session)
        assert "ROOT_SECRET" not in repr(session)
    finally:
        vivid.close(session)
    assert session.closed


def test_file_drop_withdrawal_requires_its_profile_and_complete_identity() -> None:
    from vivid_sdk import file_drop

    profiles = [vivid.PROFILE_FILE_DROP]
    legacy = vivid.connect(dry_run=True, optional_profiles=profiles)
    try:
        with pytest.raises(vivid.VividError, match="was not negotiated"):
            file_drop.withdraw_binding(legacy, producer_epoch=(1 << 53) + 1, context_id=1, surface_id=0, surface_generation=0)
    finally:
        vivid.close(legacy)
    profiles.append(vivid.PROFILE_FILE_DROP_WITHDRAW)
    session = vivid.connect(dry_run=True, optional_profiles=profiles)
    try:
        file_drop.withdraw_binding(session, producer_epoch=(1 << 53) + 1, context_id=1, surface_id=0, surface_generation=0)
        with pytest.raises((ValueError, OSError)):
            file_drop.withdraw_binding(session, producer_epoch=2, context_id=0, surface_id=0, surface_generation=0)
    finally:
        vivid.close(session)


def test_surface_track_channel_and_ordered_eos() -> None:
    session = vivid.connect(dry_run=True)
    try:
        surface = vivid.create_surface(
            session,
            vivid.SurfaceConfig(
                logical_width=2,
                logical_height=2,
                role=vivid.ROLE_FIGURE,
                title="pixels",
            ),
        )
        vivid.place_terminal_surface(
            session,
            surface,
            width=2 << 32,
            height=1 << 32,
        )
        track = vivid.create_track(session, surface, raster_config())
        channel = vivid.open_track_channel(session, track)
        assert surface.context_id == track.context_id
        assert surface.id == track.surface_id
        assert channel.track_id == track.id
        assert channel.generation == track.channel_generation == 1
        waited = vivid.wait_track(
            session,
            track,
            condition=vivid.WAIT_CHANNEL_ACCEPTED,
            timeout_us=1_000_000,
        )
        assert waited.track_id == track.id
        assert waited.channel_generation == channel.generation
        media_sequence = vivid.send_raster(
            channel,
            bytes([255, 0, 0, 255] * 4),
            frame_id=1,
        )
        eos_sequence = vivid.channel_eos(channel)
        assert eos_sequence > media_sequence
        with pytest.raises(ValueError, match="CHANNEL_EOS"):
            vivid.send_raster(channel, bytes([0, 0, 0, 255] * 4), frame_id=2)
        vivid.close_channel(channel)
        assert channel.closed
    finally:
        vivid.close(session)


def test_track_replacement_keeps_surface_generation() -> None:
    session = vivid.connect(dry_run=True)
    try:
        surface = vivid.create_surface(
            session, vivid.SurfaceConfig(logical_width=2, logical_height=2)
        )
        generation = surface.generation
        first = vivid.create_track(session, surface, raster_config())
        second = vivid.create_track(session, surface, raster_config())
        vivid.destroy_track(session, first)
        assert surface.generation == generation
        assert second.surface_id == surface.id

        vivid.update_surface(
            session,
            surface,
            vivid.SurfaceConfig(logical_width=3, logical_height=2),
        )
        assert surface.generation == generation + 1
    finally:
        vivid.close(session)


def test_encoded_image_track_is_immutable_and_one_shot() -> None:
    # A well-formed IHDR: the prober validates the container rather than trusting a declared
    # length, so a bare signature with trailing bytes is correctly refused.
    encoded = (
        b"\x89PNG\r\n\x1a\n"
        + b"\0\0\0\rIHDR"
        + (1).to_bytes(4, "big")
        + (1).to_bytes(4, "big")
        + b"\x08\x06\0\0\0"
    )
    session = vivid.connect(dry_run=True)
    try:
        surface = vivid.create_surface(
            session, vivid.SurfaceConfig(logical_width=1, logical_height=1)
        )
        track = vivid.create_track(
            session,
            surface,
            vivid.ImageTrackConfig(
                encoded=encoded,
                sha256=hashlib.sha256(encoded).digest(),
            ),
        )
        channel = vivid.open_track_channel(session, track)
        vivid.send_image(channel, encoded)
        with pytest.raises(ValueError, match="exactly one"):
            vivid.send_image(channel, encoded)
    finally:
        vivid.close(session)


def png_chunk(kind: bytes, data: bytes) -> bytes:
    return len(data).to_bytes(4, "big") + kind + data + zlib.crc32(kind + data).to_bytes(4, "big")


def one_pixel_png() -> bytes:
    header = (1).to_bytes(4, "big") + (1).to_bytes(4, "big") + bytes([8, 6, 0, 0, 0])
    compressed = zlib.compress(b"\x00\xff\x00\x00\xff")
    return (
        b"\x89PNG\r\n\x1a\n"
        + png_chunk(b"IHDR", header)
        + png_chunk(b"IDAT", compressed)
        + png_chunk(b"IEND", b"")
    )


def test_display_image_activates_and_returns_live_handles(tmp_path: Path) -> None:
    path = tmp_path / "pixel.png"
    path.write_bytes(one_pixel_png())
    presentation = vivid.display_image(path, dry_run=True)
    try:
        assert not presentation.session.closed
        assert not presentation.channel.closed
        assert presentation.track.surface_id == presentation.surface.id
        assert presentation.track.context_id == presentation.surface.context_id
    finally:
        presentation.close()
    assert presentation.session.closed


def test_trace_contains_metadata_without_record_bodies(tmp_path: Path) -> None:
    session = vivid.connect(trace_dir=tmp_path)
    surface = vivid.create_surface(
        session, vivid.SurfaceConfig(logical_width=2, logical_height=2)
    )
    track = vivid.create_track(session, surface, raster_config())
    channel = vivid.open_track_channel(session, track)
    vivid.send_raster(channel, bytes([0, 0, 0, 255] * 4))
    marker = vivid.anchor_marker(session, anchor_id=7)
    vivid.close(session)

    vivid.close_channel(channel)
    control = [json.loads(line) for line in (tmp_path / "control.ndjson").read_text().splitlines()]
    track_files = tuple(tmp_path.glob("track-*.ndjson"))
    assert control[0]["record_type"] == 1
    assert all(record["version"] == 1 and "body" not in record for record in control)
    assert len(track_files) == 1
    track_records = [json.loads(line) for line in track_files[0].read_text().splitlines()]
    assert track_records[0]["record_type"] == 0x8000
    assert any(record["record_type"] == 0x8003 for record in track_records)
    assert all("body" not in record for record in track_records)
    assert "VIVID;3;A;" in marker
    assert ";0000000000000001;0000000000000007;" in marker


def test_async_facade_preserves_owner_handles() -> None:
    async def scenario() -> None:
        session = await aio.connect(dry_run=True)
        try:
            surface = await aio.create_surface(
                session, vivid.SurfaceConfig(logical_width=1, logical_height=1)
            )
            track = await aio.create_track(
                session, surface, vivid.RasterTrackConfig(width=1, height=1)
            )
            channel = await aio.open_track_channel(session, track)
            waited = await aio.wait_track(
                session,
                track,
                condition=vivid.WAIT_CHANNEL_ACCEPTED,
                timeout_us=1_000_000,
            )
            assert waited.track_id == track.id
            await aio.send_raster(channel, b"\x00\x00\x00\xff")
            await aio.channel_eos(channel)
            assert channel.surface_id == surface.id
        finally:
            await aio.close(session)

    asyncio.run(scenario())


def test_invalid_profile_order_rejected_by_native_boundary() -> None:
    with pytest.raises(ValueError, match="sorted"):
        vivid._native.connect(
            dry_run=True,
            required_profiles=(
                vivid.PROFILE_CORE,
                vivid.PROFILE_TERMINAL_SURFACE,
            ),
        )


def test_public_connect_removes_required_profiles_from_optional_set() -> None:
    session = vivid.connect(
        dry_run=True,
        required_profiles=(
            vivid.PROFILE_CORE,
            vivid.PROFILE_LIVE_MEDIA,
            vivid.PROFILE_TERMINAL_SURFACE,
        ),
    )
    vivid.close(session)


def test_pane_session_replaces_media_and_clears_idempotently() -> None:
    png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" + (2).to_bytes(4, "big") + (
        1
    ).to_bytes(4, "big") + b"\x08\x06\0\0\0"
    pane = vivid.PaneSession.from_env(dry_run=True)
    try:
        pane.show_encoded_image(png, title="encoded")
        pane.show_rgba(1, 1, b"\x01\x02\x03\x04", title="raster")
        pane.clear()
        pane.clear()
        assert repr(pane) == "PaneSession(has_presentation=False)"
    finally:
        pane.close()


def test_pane_session_repr_does_not_expose_authentication() -> None:
    secret = "42" * 32
    pane = vivid.PaneSession.from_env(dry_run=True, root_secret=secret)
    try:
        debug = repr(pane)
        assert secret not in debug
        assert "secret" not in debug.lower()
        assert "endpoint" not in debug.lower()
    finally:
        pane.close()


def test_pane_session_rejects_invalid_replacement_without_clearing() -> None:
    pane = vivid.PaneSession.from_env(dry_run=True)
    try:
        pane.show_rgba(1, 1, b"\0\0\0\xff")
        with pytest.raises(ValueError, match="dimensions"):
            pane.show_rgba(0, 1, b"")
        assert repr(pane) == "PaneSession(has_presentation=True)"
    finally:
        pane.close()


def test_lease_secret_never_reaches_a_repr() -> None:
    """A lease's activation secret is its whole capability.

    Dataclasses include every field in their repr by default, so the leak this guards against is
    a single missing `repr=False`: one traceback or log line away from handing the capability to
    whoever reads it.
    """
    from vivid_sdk import lease

    session = vivid.connect(dry_run=True)
    try:
        ready = lease.create_session_lease(
            session,
            context_id=1,
            lease_id=2,
            permitted_profiles=[vivid.PROFILE_CORE, vivid.PROFILE_TERMINAL_SURFACE],
        )
        assert ready.activation.lease_id == ready.lease_id
        assert ready.activation.context_id == ready.context_id
        assert not hasattr(ready, "activation_secret_hex")
        assert "activation=" not in repr(ready)
        assert "secret" not in repr(ready).lower()
    finally:
        vivid.close(session)


def test_track_claims_come_from_the_rust_builder() -> None:
    """The bindings no longer compute resource claims, so these are the SDK's numbers.

    A 2x2 raster frame is 72 bytes of packet header plus 16 bytes of pixels; the builder derives
    the in-flight and retained-pixel claims from that rather than a number written in Python.
    """
    session = vivid.connect(dry_run=True)
    try:
        surface = vivid.create_surface(
            session,
            vivid.SurfaceConfig(logical_width=2, logical_height=2, role=vivid.ROLE_FIGURE),
        )
        config = vivid.RasterTrackConfig(width=2, height=2).native(session, surface)
        assert config["maximum_record_body"] == 72 + 2 * 2 * 4
        assert config["maximum_inflight_body_bytes"] == 2 * (72 + 2 * 2 * 4)
        assert config["retained_pixel_charge"] == 2 * 2
    finally:
        vivid.close(session)


def test_pane_session_delegates_to_the_sdk_state_machine() -> None:
    """The pane wrapper adds connect options and a repr, not a second state machine.

    Its presentation flag comes from `vivid_sdk::PaneSession`, so a replacement that fails
    leaves the previous presentation standing exactly as the Rust side leaves it.
    """
    pane = vivid.PaneSession.from_env(dry_run=True)
    try:
        assert pane.closed is False
        pane.show_rgba(1, 1, b"\0\0\0\xff")
        assert "has_presentation=True" in repr(pane)
        with pytest.raises(ValueError, match="dimensions"):
            pane.show_rgba(0, 1, b"")
        assert "has_presentation=True" in repr(pane)
        pane.clear()
        assert "has_presentation=False" in repr(pane)
    finally:
        pane.close()


def test_surface_config_preserves_scale_and_descriptor() -> None:
    session = vivid.connect(dry_run=True)
    try:
        config = vivid.SurfaceConfig(
            logical_width=20, logical_height=10,
            scale_numerator=3, scale_denominator=2, rotation=90,
            semantic_content_revision=7, semantic_availability=1, locator_hint="figure-7",
        )
        raw = config.native(session)
        for name in ["scale_numerator", "scale_denominator", "rotation",
                     "semantic_content_revision", "semantic_availability", "locator_hint"]:
            assert raw[name] == getattr(config, name)
        with pytest.raises(ValueError):
            vivid.SurfaceConfig(logical_width=2, logical_height=2, scale_denominator=0).native(session)
    finally:
        vivid.close(session)


def test_desktop_surface_keeps_topology_and_keyboard_capability() -> None:
    session = vivid.connect(dry_run=True, desktop=True)
    try:
        output = vivid.OutputConfig(7, -20, 0, 20, 10, primary=True)
        parameters = vivid.DesktopParameters(-20, 0, (output,), 3, vivid.INPUT_CLASS_KEYBOARD)
        config = vivid.SurfaceConfig(20, 10, semantic_profile=vivid.SURFACE_DESKTOP,
                                     role=vivid.ROLE_DESKTOP, desktop_parameters=parameters)
        assert config.native(session)["desktop_parameters"] == parameters.native()
        vivid.create_surface(session, config)
    finally:
        vivid.close(session)


def test_audio_channels_do_not_wrap() -> None:
    session = vivid.connect(dry_run=True)
    try:
        surface = vivid.create_surface(session, vivid.SurfaceConfig(logical_width=2, logical_height=2))
        with pytest.raises(OverflowError):
            vivid.create_track(session, surface, vivid.AudioTrackConfig(sample_rate=48000, channels=257))
    finally:
        vivid.close(session)


def test_submodule_constants_match_protocol_table() -> None:
    from vivid_sdk import file_drop, lease, pipeline
    assert pipeline.MIC_PACKET_BYTES == 1920
    for module in (file_drop, lease, pipeline):
        for name, value in vars(module).items():
            if name.isupper() and name in vivid._CONSTANTS:
                assert value == vivid._constant_number(name)


def test_close_interrupts_parked_waits_while_the_interpreter_runs() -> None:
    from vivid_sdk import presenter

    async def run() -> None:
        session = vivid.connect(dry_run=True)
        surface = vivid.create_surface(session, vivid.SurfaceConfig(2, 2))
        track = vivid.create_track(session, surface, raster_config())
        channel = vivid.open_track_channel(session, track)
        host = presenter.start("tcp:127.0.0.1:0")
        assert await aio.wait_event(session, timeout_us=5000) is None
        assert [event async for event in aio.events(session, timeout_us=5000)] == []
        assert [event async for event in aio.channel_events(channel, timeout_us=5000)] == []
        loop = asyncio.get_running_loop()
        channel_wait = loop.run_in_executor(None, lambda: vivid.channel_wait_event(channel, timeout_us=4_500_000))
        media_wait = loop.run_in_executor(None, lambda: presenter.wait_for_media(host, 7, 4.5))
        session_wait = asyncio.create_task(aio.wait_event(session, timeout_us=4_500_000))
        start = loop.time()
        for _ in range(5):
            await asyncio.sleep(.015)
            assert not channel_wait.done() and not session_wait.done() and not media_wait.done()
        await asyncio.gather(aio.close(session), loop.run_in_executor(None, vivid.close_channel, channel),
                             loop.run_in_executor(None, presenter.close, host))
        assert await asyncio.gather(session_wait, channel_wait, media_wait) == [None, None, False]
        assert loop.time() - start < 2.5
        assert [event async for event in aio.events(session, timeout_us=5000)] == []
        assert [event async for event in aio.channel_events(channel, timeout_us=5000)] == []
        with pytest.raises(vivid.ClosedHandleError):
            vivid.wait_event(session, timeout_us=5000)
        with pytest.raises(vivid.ClosedHandleError):
            vivid.channel_wait_event(channel, timeout_us=5000)

    asyncio.run(run())


def test_peer_shutdown_reports_one_terminal_event_after_an_idle_wait() -> None:
    from vivid_sdk import presenter

    host = presenter.start("tcp:127.0.0.1:0")
    capability = presenter.issue_pane_capability(host, 8)
    presenter.update_metrics(host, 8, columns=80, rows=24, cell_width=8, cell_height=16)
    session = vivid.connect(endpoint_control=presenter.endpoint(host), root_secret=capability)
    try:
        assert vivid.wait_event(session, timeout_us=10000) is None
        presenter.revoke_pane(host, 8)
        event = vivid.wait_event(session, timeout_us=2_000_000)
        assert event is not None and event["kind"] == "connection_closed"
        assert vivid.wait_event(session, timeout_us=10000) is None
    finally:
        vivid.disconnect(session)
        presenter.close(host)
