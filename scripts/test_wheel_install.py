"""Check native pip selection from a directory containing the release wheels for one platform."""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import subprocess
import sys
import sysconfig
import tempfile
import zipfile
from pathlib import Path


def main(
    wheels: Path, test_wheels: Path | None = None, other_platform: Path | None = None
) -> None:
    machine = platform.machine().lower()
    runner_arch = os.environ.get("RUNNER_ARCH")
    machines = {"X64": {"amd64", "x86_64"}, "ARM64": {"arm64", "aarch64"}}
    if runner_arch and machine not in machines.get(runner_arch, set()):
        raise RuntimeError(f"{runner_arch} runner is using a {machine} interpreter")

    (stable,) = wheels.glob("vivid_sdk-*-cp39-abi3-*.whl")
    free_wheels = sorted(wheels.glob("vivid_sdk-*-cp3*-cp3*t-*.whl"))
    if not free_wheels:
        raise ValueError(
            "expected a free-threaded wheel alongside the stable-ABI wheel"
        )
    candidates = [stable, *free_wheels]
    version = stable.name.split("-")[1]
    if any(wheel.name.split("-")[1] != version for wheel in free_wheels):
        raise ValueError("all wheels must contain the same SDK version")
    find_links = ["--find-links", str(wheels)]
    if other_platform is not None:
        if other_platform == wheels:
            raise ValueError("the two platform directories must be distinct")
        foreign = sorted(other_platform.glob("vivid_sdk-*.whl"))
        # Each platform must supply the same distribution, version and ABI variants.
        if sorted(w.name.rsplit("-", 1)[0] for w in candidates) != sorted(
            w.name.rsplit("-", 1)[0] for w in foreign
        ):
            raise ValueError("other platform does not have the matching release wheels")
        candidates.extend(foreign)
        find_links.extend(["--find-links", str(other_platform)])
    expected = stable
    if sysconfig.get_config_var("Py_GIL_DISABLED"):
        tag = f"cp{sys.version_info.major}{sys.version_info.minor}"
        matching = [wheel for wheel in free_wheels if f"-{tag}-{tag}t-" in wheel.name]
        if len(matching) != 1:
            raise ValueError(f"expected one free-threaded wheel for {tag}")
        expected = matching[0]
    smoke = Path(__file__).with_name("packed_smoke.py").resolve()
    with tempfile.TemporaryDirectory() as temp:
        consumer = Path(temp) / "consumer"
        subprocess.run(
            [sys.executable, "-I", "-m", "venv", consumer], cwd=temp, check=True
        )
        python = consumer / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
        pip: list[str | Path] = [
            python,
            "-I",
            "-m",
            "pip",
            "--isolated",
            "--disable-pip-version-check",
            "install",
            "--no-index",
            "--no-cache-dir",
            "--only-binary=:all:",
        ]
        for other in candidates:
            if other == expected:
                continue
            refused = subprocess.run(
                [*pip, "--no-deps", other],
                cwd=temp,
                capture_output=True,
                text=True,
                check=False,
            )
            if refused.returncode == 0 or "not a supported wheel" not in refused.stderr:
                raise RuntimeError(
                    f"Expected pip to refuse {other.name}: {refused.stderr}"
                )

        # Hash-pin the expected archive while letting pip select by name across the release sets.
        # This also works with ensurepip versions predating pip install --report.
        digest = hashlib.sha256(expected.read_bytes()).hexdigest()
        requirements = Path(temp) / "requirements.txt"
        requirements.write_text(
            f"vivid-sdk=={version} --hash=sha256:{digest}\n", encoding="ascii"
        )
        subprocess.run(
            [
                *pip,
                "--no-deps",
                *find_links,
                "--require-hashes",
                "-r",
                requirements,
            ],
            cwd=temp,
            check=True,
        )
        native_path = Path(
            subprocess.check_output(
                [
                    python,
                    "-I",
                    "-c",
                    "from vivid_sdk import _native; print(_native.__file__)",
                ],
                cwd=temp,
                text=True,
            ).strip()
        ).resolve()
        native_path.relative_to(consumer.resolve())
        with zipfile.ZipFile(expected) as archive:
            member = "vivid_sdk/" + native_path.name
            if native_path.read_bytes() != archive.read(member):
                raise ValueError(f"installed extension differs from {expected.name}")
        subprocess.run([python, "-I", smoke], cwd=temp, check=True)
        if test_wheels is not None:
            subprocess.run(
                [*pip, "--find-links", test_wheels, "pytest>=7.4"],
                cwd=temp,
                check=True,
            )
            subprocess.run(
                [
                    python,
                    "-I",
                    "-m",
                    "pytest",
                    "-q",
                    "-p",
                    "no:cacheprovider",
                    wheels / "python-tests",
                ],
                cwd=temp,
                check=True,
            )
        print(
            f"{machine} CPython {sys.version.split()[0]} passed {expected.name} sha256={digest}"
        )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wheels", type=Path)
    parser.add_argument(
        "--other-platform-wheels",
        type=Path,
        help="include a second platform's release set and require pip to refuse each archive",
    )
    parser.add_argument(
        "--test-wheels",
        type=Path,
        help="offline pytest dependencies for the python-tests suite beside the SDK wheels",
    )
    args = parser.parse_args()
    main(
        args.wheels.resolve(),
        args.test_wheels.resolve() if args.test_wheels else None,
        args.other_platform_wheels.resolve() if args.other_platform_wheels else None,
    )
