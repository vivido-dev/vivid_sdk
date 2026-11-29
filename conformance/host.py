"""Run one binding in its own Vivido pane and offer a private fixture file."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time


def client(command):
    # The product runs children in a PTY. Keep the structured report in our private directory.
    result = subprocess.run(command, capture_output=True, cwd=Path(__file__).resolve().parent.parent,
                            timeout=30)
    out = Path(os.environ["VIVID_CONFORMANCE_READY"]).parent
    result_path = out / "result.partial"
    result_path.write_bytes(result.stderr[-4096:] if result.returncode else result.stdout)
    result_path.replace(out / ("failure" if result.returncode else "report"))
    return int(bool(result.returncode))


def run(host, command):
    with tempfile.TemporaryDirectory(prefix="vsc-", dir="/tmp" if Path("/tmp").is_dir() else None) as folder:
        folder = Path(folder).resolve()
        ready = folder / "ready"
        source = folder / "sample.txt"
        source.write_bytes(b"x" * 8192)
        env = {name: value for name, value in os.environ.items()
               if not name.startswith(("VIVID_", "VIVIDO_", "VVMUX_", "VVAGENT_", "AGENT_MESH"))}
        if entry := os.environ.get("VIVID_CONFORMANCE_JS_ENTRY"):
            env["VIVID_CONFORMANCE_JS_ENTRY"] = entry
        env.update(XDG_RUNTIME_DIR=str(folder), XDG_STATE_HOME=str(folder), XDG_CONFIG_HOME=str(folder),
                   XDG_DATA_HOME=str(folder), AGENT_MESH_WATCH="off", VIVID_CONFORMANCE_READY=str(ready))
        if sys.platform == "win32":
            env["VIVIDO_RUNTIME_DIR"] = str(folder)
        command[0] = os.path.abspath(shutil.which(command[0]) or command[0])
        with (folder / "startup").open("w") as startup:
            pane = subprocess.Popen([host, "--headless", "--foreground", "--session", "conformance",
                                     "-e", sys.executable, str(Path(__file__).resolve()), "--client", *command],
                                    env=env, stdout=startup, stderr=subprocess.DEVNULL)
        try:
            deadline = time.monotonic() + 25
            match = None
            while not (folder / "failure").exists() and pane.poll() is None and time.monotonic() < deadline:
                if ready.exists():
                    match = re.search(r"^VIVIDO_SOCKET=(.+?); export VIVIDO_SOCKET$",
                                      (folder / "startup").read_text(), re.M)
                    if match:
                        break
                time.sleep(0.02)
            if match:
                # The client deliberately cancels, so drop-file itself reports unsuccessful delivery.
                subprocess.run([host, "msg", "-s", match.group(1), "drop-file", str(source), "--timeout", "6s"],
                               env=env, capture_output=True, timeout=8)
            elif ready.exists() and not (folder / "failure").exists():
                raise RuntimeError("test pane did not publish its automation endpoint")
            while not (folder / "report").exists() and not (folder / "failure").exists() and pane.poll() is None and time.monotonic() < deadline:
                time.sleep(0.02)
            if (folder / "failure").exists():
                raise RuntimeError((folder / "failure").read_text(errors="replace"))
            if not (folder / "report").is_file():
                raise RuntimeError("test pane exited without a report")
            print(json.dumps(json.loads((folder / "report").read_text())))
        finally:
            try:
                pane.wait(timeout=1)
            except subprocess.TimeoutExpired:
                pane.terminate()
                try:
                    pane.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    pane.kill()
                    pane.wait()


if __name__ == "__main__":
    if sys.argv[1] == "--client":
        sys.exit(client(sys.argv[2:]))
    run(sys.argv[1], sys.argv[2:])
