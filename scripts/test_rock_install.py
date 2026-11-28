"""Verify a native rock in an empty Lua installation and exercise error recovery and rendering."""

import argparse
import hashlib
import os
import platform
import shutil
import struct
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path


def consumer_path(cwd: Path, lua: str) -> str:
    if sys.platform == "win32":
        # LuaRocks' batch launcher supplies its bundled archive utilities.
        system = Path(os.environ["SystemRoot"])
        directories = [Path(lua).parent, system / "System32", system]
    else:
        tools = cwd / "bin"
        tools.mkdir()
        (tools / "lua").symlink_to(lua)
        # LuaRocks uses system utilities when LuaFileSystem and LuaZip are absent.
        for name in [
            "basename",
            "cat",
            "chmod",
            "cp",
            "dirname",
            "env",
            "find",
            "head",
            "ln",
            "ls",
            "mkdir",
            "mktemp",
            "mv",
            "pwd",
            "readlink",
            "rm",
            "rmdir",
            "sed",
            "sh",
            "sort",
            "stat",
            "sw_vers",
            "test",
            "touch",
            "tr",
            "uname",
            "unzip",
            "whoami",
        ]:
            executable = shutil.which(name, path=os.defpath + ":/usr/sbin")
            if executable:
                (tools / name).symlink_to(executable)
        directories = [tools]
    path = os.pathsep.join(map(str, directories))
    for tool in ("cargo", "rustc", "cc", "clang", "cl", "make"):
        if shutil.which(tool, path=path):
            raise ValueError(f"build tool on the consumer PATH: {tool}")
    return path


def verify_module(path: Path, arch: str) -> None:
    if sys.platform == "linux":
        with path.open("rb") as image:
            header = image.read(20)
        # Both supported targets use little-endian ELF64 shared objects.
        if header[:7] != b"\x7fELF\x02\x01\x01" or header[16:20] != struct.pack(
            "<HH", 3, {"arm64": 183, "x86_64": 62}[arch]
        ):
            raise ValueError(
                f"expected a native {arch} ELF shared object in {path.name}"
            )
    elif sys.platform == "darwin":
        subprocess.run(["lipo", "-verify_arch", arch, path], check=True)
        identity = subprocess.check_output(
            ["otool", "-D", path], text=True
        ).splitlines()
        if identity[1:] != ["@rpath/vivid_sdk.so"]:
            raise ValueError(f"unexpected Mach-O install name: {identity[1:]}")
    else:
        with path.open("rb") as image:
            image.seek(0x3C)
            image.seek(int.from_bytes(image.read(4), "little"))
            signature, machine = struct.unpack("<4sH", image.read(6))
        if (
            signature != b"PE\0\0"
            or machine != {"arm64": 0xAA64, "x86_64": 0x8664}[arch]
        ):
            raise ValueError(f"expected a native {arch} PE image in {path.name}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rock", type=Path)
    parser.add_argument(
        "runtime", choices=["5.1", "5.2", "5.3", "5.4", "5.5", "luajit"]
    )
    parser.add_argument(
        "--arch", choices=["x86_64", "arm64"], help="required runner architecture"
    )
    args = parser.parse_args()
    rock = args.rock.resolve(strict=True)
    if sys.platform not in ("linux", "darwin", "win32"):
        parser.error("this check requires Linux, macOS or Windows")
    machine = platform.machine().lower()
    arch = {"amd64": "x86_64", "aarch64": "arm64"}.get(machine, machine)
    if arch not in ("x86_64", "arm64"):
        parser.error(f"unsupported architecture {arch}")
    if args.arch and arch != args.arch:
        parser.error(f"expected runner architecture {args.arch}, found {arch}")
    if sys.platform == "win32":
        tag = "win32-" + arch
    else:
        system = "macosx" if sys.platform == "darwin" else "linux"
        tag = system + "-" + ("aarch64" if arch == "arm64" else arch)
    if not rock.name.endswith("." + tag + ".rock"):
        parser.error(f"expected a {tag} binary rock")

    lua = shutil.which("lua")
    rocks = shutil.which("luarocks")
    if not lua or not rocks:
        parser.error("put the matching Lua and LuaRocks installation on PATH")
    abi = "5.1" if args.runtime == "luajit" else args.runtime
    filename = "vivid_sdk.dll" if sys.platform == "win32" else "vivid_sdk.so"
    with tempfile.TemporaryDirectory() as directory:
        cwd = Path(directory)
        tree = cwd / "consumer"
        module = tree / "lib" / "lua" / abi / filename
        search = str(module.with_name("?" + module.suffix))
        install_env = {
            key: value
            for key, value in os.environ.items()
            if not key.upper().startswith(("LUA_PATH", "LUA_CPATH", "LUA_INIT"))
        }
        install_env["PATH"] = consumer_path(cwd, lua)
        env = dict(install_env, LUA_PATH="", LUA_CPATH=search)
        probe = 'io.write(jit and "luajit" or _VERSION:sub(5))'
        actual = subprocess.check_output(
            [lua, "-e", probe], cwd=cwd, env=env, text=True
        )
        if actual != args.runtime:
            raise ValueError(f"expected {args.runtime}, found {actual}")
        missing = subprocess.run(
            [lua, "-e", 'require("vivid_sdk")'],
            cwd=cwd,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        if (
            missing.returncode == 0
            or "module 'vivid_sdk' not found" not in missing.stderr
        ):
            raise ValueError(
                f"empty Lua tree did not report the missing SDK: {missing.stderr}"
            )

        subprocess.run(
            [
                rocks,
                *(["--lua-version", abi] if sys.platform == "linux" else []),
                "--tree",
                tree,
                "install",
                "--deps-mode=none",
                rock,
            ],
            cwd=cwd,
            env=install_env,
            check=True,
        )
        with zipfile.ZipFile(rock) as archive:
            if module.read_bytes() != archive.read("lib/" + filename):
                raise ValueError("installed module differs from the packed module")
        verify_module(module, arch)
        # Start each entry point in a fresh interpreter, before the root can register it.
        for name in ("presenter", "overlay", "automation"):
            check = f'local part = require("vivid_sdk.{name}"); assert(part == require("vivid_sdk").{name})'
            subprocess.run([lua, "-e", check], cwd=cwd, env=env, check=True)
        script = shutil.copyfile(
            Path(__file__).with_name("packed-smoke.lua"), cwd / "smoke.lua"
        )
        subprocess.run([lua, script], cwd=cwd, env=env, check=True)
        tests = Path(__file__).resolve().parents[1] / "lua-tests"
        if sys.platform == "win32" and args.runtime == "luajit":
            subprocess.run(
                [lua, tests / "windows_state.lua"], cwd=cwd, env=env, check=True
            )
        subprocess.run(
            [lua, tests / "run.lua"],
            cwd=cwd,
            env=dict(env, VIVID_TEST_PYTHON=sys.executable),
            check=True,
        )
    print(
        f"{rock.name} {hashlib.sha256(rock.read_bytes()).hexdigest()} {actual} RGBA(23,45,67,255)"
    )


if __name__ == "__main__":
    main()
