"""Exercise both roles after installing a wheel in an empty virtual environment."""

import sys
import sysconfig

from vivid_sdk import PaneSession, presenter

host = presenter.start("tcp:127.0.0.1:0")
try:
    presenter.update_metrics(host, pane=1, columns=80, rows=24)
    pane = PaneSession.from_env(
        endpoint_control=presenter.endpoint(host),
        root_secret=presenter.issue_pane_capability(host, 1),
    )
    try:
        pixels = bytes([23, 45, 67, 255])
        pane.show_rgba(1, 1, pixels)
        assert presenter.wait_for_media(host, pane=1, timeout=5.0)
        frame = presenter.capture_pane(host, pane=1).layers[0].content
        assert isinstance(frame, presenter.RasterFrame) and frame.rgba == pixels
    finally:
        pane.close()
finally:
    presenter.close(host)

if sysconfig.get_config_var("Py_GIL_DISABLED"):
    assert not sys._is_gil_enabled(), "Loading the SDK enabled the GIL"
