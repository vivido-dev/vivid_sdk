"""Print this SDK's canonical conformance report.

Runs the same scenarios every binding runs and prints the same report, so the comparison is
between languages rather than between expectations.
"""

from __future__ import annotations

import json
import os
import sys
import time
from concurrent.futures import ThreadPoolExecutor

import vivid_sdk as vivid
from vivid_sdk import input as vi, pipeline, presenter as vp

PIXELS = bytes([255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255])
PANE = 1


def constants() -> dict[str, object]:
    return {
        name: getattr(vivid, name)
        for name, text, number in vivid._native.constant_table()
    }


def raster() -> dict[str, object]:
    running = vp.start("tcp:127.0.0.1:0")
    try:
        capability = vp.issue_pane_capability(running, PANE)
        vp.update_metrics(running, PANE, columns=80, rows=24, cell_width=8, cell_height=16)
        pane = vivid.PaneSession(
            vivid.connect(
                endpoint_control=vp.endpoint(running),
                root_secret=capability,
                target_profile=vivid.PROFILE_TERMINAL_SURFACE,
            )
        )
        try:
            pane.show_rgba(2, 2, PIXELS)
            retained = vp.wait_for_media(running, PANE, 5000)
            capture = vp.capture_pane(running, PANE)
            layer = capture.layers[0] if capture.layers else None
            # The content union is a raster or an encoded still; the report names which and
            # carries the pixels so the comparison is over bytes, not over a summary of them.
            if layer is None:
                kind, pixels = "none", []
            elif isinstance(layer.content, vp.RasterFrame):
                kind, pixels = "raster", list(layer.content.rgba)
            else:
                kind, pixels = "encodedImage", []
            result = {
                "retained": retained,
                "layers": len(capture.layers),
                "skipped": len(capture.skipped),
                "contentKind": kind,
                "pixels": pixels,
            }
        finally:
            pane.close()
        deadline = time.monotonic() + 3
        while True:
            result["afterClose"] = len(vp.capture_pane(running, PANE).layers)
            if result["afterClose"] == 0 or time.monotonic() >= deadline:
                return result
            time.sleep(0.01)
    finally:
        vp.close(running)


def validation() -> dict[str, bool]:
    session = vivid.connect(dry_run=True)
    try:
        surface = vivid.create_surface(session, vivid.SurfaceConfig(logical_width=2, logical_height=2))
        result = {}
        for name, width in [("zeroRasterWidth", 0), ("oversizedRasterWidth", 8193)]:
            try:
                vivid.create_track(session, surface, vivid.RasterTrackConfig(width=width, height=2))
                result[name] = False
            except (ValueError, vivid.VividError):
                result[name] = True
        return result
    finally:
        vivid.close(session)


def input_reset() -> dict[str, object]:
    session = vivid.connect(desktop=True, endpoint_control=os.environ["VIVID_CONFORMANCE_INPUT_ENDPOINT"],
                            root_secret=os.environ["VIVID_CONFORMANCE_INPUT_SECRET"])
    try:
        lane = vi.open_lane(session)
        try:
            enabled = vi.set_binding(lane, producer_epoch=1, context_id=1, surface_id=1, surface_generation=1,
                                     requested_classes=vivid.INPUT_CLASS_KEYBOARD, reason=0, requested_watchdog_us=2000000)
            reset = vi.lane_wait_event(lane, timeout_us=2000000)
            assert reset is not None and reset.kind == "reset"
            disabled = vi.set_binding(lane, producer_epoch=2, context_id=0, surface_id=0, surface_generation=0,
                                      requested_classes=0, reason=1, requested_watchdog_us=0)
            vi.set_binding(lane, producer_epoch=3, context_id=1, surface_id=1, surface_generation=1,
                           requested_classes=vivid.INPUT_CLASS_KEYBOARD, reason=0, requested_watchdog_us=2000000)
            with ThreadPoolExecutor(max_workers=1) as workers:
                parked = workers.submit(vi.lane_wait_event, lane, timeout_us=4_500_000)
                for _ in range(5):
                    time.sleep(.01)
                    assert not parked.done()
                start = time.monotonic()
                vi.close_lane(lane)
                closed = parked.result(timeout=1)
                assert closed and closed.kind == "lane_closed" and time.monotonic() - start < 2.5
            return {"enabled": enabled.state, "classes": enabled.effective_classes,
                    "reset": [reset.producer_epoch, reset.grant_generation, reset.context_id, reset.surface_id,
                              reset.surface_generation, reset.reason],
                    "disabled": disabled.state, "disabledClasses": disabled.effective_classes}
        finally:
            if not lane.closed:
                vi.close_lane(lane)
    finally:
        vivid.close(session)


def playback() -> dict[str, object]:
    session = vivid.connect(dry_run=True)
    try:
        surface = vivid.create_surface(session, vivid.SurfaceConfig(logical_width=2, logical_height=2))
        track = vivid.create_track(session, surface, vivid.AudioTrackConfig(sample_rate=48000, channels=1,
            mode=vivid.TRACK_MODE_TIMED, extradata=bytes.fromhex("4f707573486561640101000080bb0000000000")))
        channel = vivid.open_track_channel(session, track)
        vivid.send_audio(channel, bytes(2), packet_id=(1 << 53) + 1, pts_us=-20000, dts_us=-20000, duration_us=20000)
        before = vivid.query_track(session, track)
        vivid.play(session, track, minimum_buffer_us=20000, maximum_latency_us=100000)
        vivid.pause(session, track)
        vivid.flush(session, track, 1)
        try:
            vivid.flush(session, track, 1)
            stale = False
        except (ValueError, vivid.VividError):
            stale = True
        pipeline.recover_channel(session, track, bytes(2))
        after = vivid.query_track(session, track)
        return {"mode": before["mode"], "firstId": str(before["last_media_id"]),
                "firstGeneration": before["channel_generation"], "staleEpochRejected": stale,
                "epoch": after["media_epoch"], "recoveredGeneration": after["channel_generation"],
                "recoveredId": str(after["last_media_id"])}
    finally:
        vivid.close(session)


def main() -> None:
    print(json.dumps({"constants": constants(), "raster": raster(), "validation": validation(), "input": input_reset(), "playback": playback()}, sort_keys=True, indent=2))


if __name__ == "__main__":
    sys.exit(main())
