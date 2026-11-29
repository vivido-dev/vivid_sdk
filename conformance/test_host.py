"""Tests for the private Vivido conformance pane launcher."""

import contextlib
import io
from pathlib import Path
import unittest
from unittest.mock import Mock, patch

import host


class PaneStartupTests(unittest.TestCase):
    def test_producer_can_be_ready_before_the_endpoint_is_published(self):
        def launch(command, *, env, stdout, stderr):
            ready = Path(env["VIVID_CONFORMANCE_READY"])
            ready.touch()
            startup = Path(stdout.name)
            pane = Mock()

            def poll():
                if pane.poll.call_count == 2:
                    startup.write_text("VIVIDO_SOCKET=fixture; export VIVIDO_SOCKET\n")
                return None

            pane.poll.side_effect = poll
            return pane

        def drop(command, *, env, capture_output, timeout):
            self.assertEqual(command[1:5], ["msg", "-s", "fixture", "drop-file"])
            ready = Path(env["VIVID_CONFORMANCE_READY"])
            ready.with_name("report").write_text('{"passed": true}')

        output = io.StringIO()
        with (
            patch.object(host.subprocess, "Popen", side_effect=launch),
            patch.object(host.subprocess, "run", side_effect=drop) as drop_file,
            contextlib.redirect_stdout(output),
        ):
            host.run("vivido", ["producer"])
        drop_file.assert_called_once()
        self.assertEqual(output.getvalue(), '{"passed": true}\n')


if __name__ == "__main__":
    unittest.main()
