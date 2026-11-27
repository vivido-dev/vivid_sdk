"""Drive the product-only lease and file receiver through the Python SDK."""

import json
import os
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import vivid_sdk as sdk
from vivid_sdk import file_drop, lease


def run():
    profiles = sorted([sdk.PROFILE_CORE, sdk.PROFILE_LIVE_MEDIA, sdk.PROFILE_TERMINAL_SURFACE])
    root = sdk.connect(required_profiles=sorted([*profiles, sdk.PROFILE_FILE_DROP, sdk.PROFILE_FILE_DROP_WITHDRAW]))
    context = sdk.session_info(root).root_context_id
    grant = lease.create_session_lease(
        root, context_id=context, lease_id=(1 << 53) + 1, permitted_profiles=profiles,
        cleanup_policy=lease.CLEANUP_SUSPEND_ON_UNCLEAN_LOSS, disconnect_grace_us=12_000_000)
    grant.activation.prepare(required_profiles=profiles, optional_profiles=[])
    original = grant.activation.connect()
    surface = sdk.create_surface(original, sdk.SurfaceConfig(2, 2))
    track = sdk.create_track(original, surface, sdk.RasterTrackConfig(2, 2))
    before = sdk.session_info(original)
    ticket = lease.prepare_resume(original)
    retired = lease.prepare_resume(original)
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
    sdk.adopt_surface(resumed, surface)
    sdk.adopt_track(resumed, track)
    after = sdk.session_info(resumed)
    sdk.disconnect(resumed)
    try:
        retired.connect()
        stale = False
    except sdk.VividError:
        stale = True
    lease.revoke_session_lease(root, context, grant.lease_id)
    binding = file_drop.set_binding(root, producer_epoch=1, context_id=context, surface_id=0, surface_generation=0,
        destination=file_drop.DESTINATION_SHELL_CWD, maximum_file_bytes=65536, maximum_record_body=4096)
    Path(os.environ["VIVID_CONFORMANCE_READY"]).touch()
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        offer = sdk.wait_event(root, timeout_us=500000)
        if offer and offer["kind"] == "file_drop_offered":
            break
    else:
        raise RuntimeError("file offer timed out")
    drop = offer["binding"]
    accepted = file_drop.accept(root, drop=drop, transfer_id=17, transfer_generation=1,
        maximum_record_body=4096, initial_maximum_body_bytes=4096, initial_maximum_records=1)
    file_drop.withdraw_binding(root, producer_epoch=2, context_id=context, surface_id=0, surface_generation=0)
    after_withdraw = file_drop.query(root, drop["drop_id"]).state
    transfer = file_drop.open_transfer(root, **drop, transfer_id=17, transfer_generation=1,
        declared_length=offer["declared_length"], maximum_record_body=4096, maximum_body_bytes=4096, maximum_records=1)
    file_drop.set_read_deadline(transfer, 4_000_000)
    first = file_drop.read_transfer_event(transfer)
    assert first.kind == "data" and first.bytes and first.bytes == b"x" * len(first.bytes)
    with ThreadPoolExecutor(max_workers=1) as workers:
        pending = workers.submit(file_drop.read_transfer_event, transfer)
        # One record of credit is exhausted. The interpreter remains available during the read.
        for _ in range(5):
            time.sleep(.01)
            assert not pending.done()
        assert not transfer.closed
        try:
            file_drop.read_transfer_event(transfer)
        except (OSError, sdk.VividError) as error:
            if "pending operation" not in str(error):
                raise
        else:
            raise AssertionError("concurrent transfer read accepted")
        transfer.close()
        try:
            pending.result(timeout=1)
        except (OSError, sdk.VividError):
            pass
        else:
            raise AssertionError("unexpected data after local shutdown")
    file_drop.cancel(root, drop=drop, reason=1)
    status = file_drop.query(root, drop["drop_id"])
    sdk.close(root)
    return {"lease": {"id": str(grant.lease_id), "sameSession": before.session_id == after.session_id,
                      "generations": [before.resume_generation, after.resume_generation], "staleRejected": stale},
            "fileDrop": {"afterWithdraw": after_withdraw, "received": len(first.bytes), "offset": first.offset, "binding": binding.state, "transfer": accepted.transfer_id, "state": status.state,
                         "committedOffset": status.committed_offset}}


print(json.dumps(run()))
