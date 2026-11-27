"""Run inside an isolated Vivido pane using the installed SDK and inherited endpoint."""

import time

import vivid_sdk as sdk
from vivid_sdk import lease


def main() -> None:
    root = sdk.connect()
    context_id = sdk.session_info(root).root_context_id
    profiles = sorted([sdk.PROFILE_CORE, sdk.PROFILE_LIVE_MEDIA, sdk.PROFILE_TERMINAL_SURFACE])
    grant = lease.create_session_lease(
        root,
        context_id=context_id,
        lease_id=(1 << 53) + 1,
        permitted_profiles=profiles,
        cleanup_policy=lease.CLEANUP_SUSPEND_ON_UNCLEAN_LOSS,
        disconnect_grace_us=12_000_000,
    )
    try:
        grant.activation.prepare(required_profiles=profiles, optional_profiles=[])
        original = grant.activation.connect()
        surface = sdk.create_surface(original, sdk.SurfaceConfig(2, 2))
        track = sdk.create_track(original, surface, sdk.RasterTrackConfig(2, 2))
        before = sdk.session_info(original)
        ticket = lease.prepare_resume(original)
        retired = lease.prepare_resume(original)
        assert ticket.session_id == before.session_id
        assert ticket.lease_id == grant.lease_id == (1 << 53) + 1
        for handle in (ticket, retired):
            handle.prepare(required_profiles=profiles, optional_profiles=[])
        sdk.disconnect(original)
        deadline = time.monotonic() + 3
        while True:
            try:
                resumed = ticket.connect()
                break
            except sdk.VividError:
                if time.monotonic() >= deadline:
                    raise
                time.sleep(0.02)
        after = sdk.session_info(resumed)
        assert after.session_id == before.session_id
        assert after.resume_generation == before.resume_generation + 1
        sdk.adopt_surface(resumed, surface)
        sdk.adopt_track(resumed, track)
        assert sdk.query_track(resumed, track)["track_id"] == track.id
        sdk.query_session(resumed)
        sdk.disconnect(resumed)
        try:
            retired.connect()
        except sdk.VividError:
            pass
        else:
            raise AssertionError("retired credential accepted")
    finally:
        lease.revoke_session_lease(root, context_id, grant.lease_id)
        sdk.close(root)
    print("PASS activation, resume, adoption and retirement")


if __name__ == "__main__":
    main()
