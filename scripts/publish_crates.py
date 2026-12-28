#!/usr/bin/env python3
"""Stage the crates.io form of vivid_sdk and its companion crates, then publish them.

The desktop GUI features depend on private forks (GPUI, Smithay and wayland-rs) whose
names belong to other projects on crates.io, so the published crates omit those features. The patched Parley is published as `vivid_parley`; its library
name stays `parley`.

Without `--publish` this is a dry run: every staged crate is packaged and compiled, but
nothing is uploaded. Crate versions already on crates.io are resolved from there.
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parent.parent
REPOSITORY = "https://github.com/vivido-dev/vivid_sdk"
PROTOCOL = "vivid_protocol"
SOURCES = {
    PROTOCOL: ROOT.parent / "vivid_protocol",
    "vivid_local_control": ROOT / "local-control",
    "vivid_video": ROOT / "video",
    "vivid_audio": ROOT / "audio",
    "vivid_audio_output": ROOT / "audio-output",
    "vivid_gpu_share": ROOT / "gpu-share",
    "vivid_vello_backend": ROOT / "vendor/vello-backend",
    "vivid_parley": ROOT / "vendor/parley",
    "vivid_sdk": ROOT,
}
RENAMED = {"parley": "vivid_parley"}
# Private forks; every feature that needs one is omitted.
UNPUBLISHABLE = {
    "gpui", "gpui_platform", "smithay", "wayland-backend", "wayland-client", "wayland-protocols",
}
OMITTED_FEATURE_PREFIX = "gui"
OMITTED_FILES = ("src/gui_", "tests/gui_", "examples/rust/gui_")
# Cargo generates these names itself and rejects packages that already contain them.
RESERVED_FILES = {".cargo_vcs_info.json", "Cargo.toml.orig", "Cargo.toml", "Cargo.lock"}
DEPENDENCY_TABLES = ("dependencies", "dev-dependencies", "build-dependencies")


def toml(value):
    """Encode a parsed manifest value as inline TOML."""
    if isinstance(value, dict):
        return "{" + ", ".join(f"{json.dumps(k)} = {toml(v)}" for k, v in value.items()) + "}"
    if isinstance(value, list):
        return "[" + ", ".join(map(toml, value)) + "]"
    return json.dumps(value, ensure_ascii=False)


def write_manifest(path, manifest):
    path.write_text("".join(f"{json.dumps(k)} = {toml(v)}\n" for k, v in manifest.items()))


def is_published(name, version):
    url = f"https://index.crates.io/{name[:2]}/{name[2:4]}/{name}"
    request = urllib.request.Request(url, headers={"User-Agent": "crate-publish-script"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return any(json.loads(line)["vers"] == version for line in response)
    except urllib.error.HTTPError as error:
        if error.code == 404:
            return False
        raise


def dependency_tables(manifest):
    for scope in [manifest, *manifest.get("target", {}).values()]:
        for table in DEPENDENCY_TABLES:
            if table in scope:
                yield scope[table]


def omit_private_features(manifest):
    """Remove private forks, the features needing them, and dependencies only those used."""
    for table in dependency_tables(manifest):
        for name in UNPUBLISHABLE & table.keys():
            del table[name]

    features = manifest["features"]
    before = {entry for entries in features.values() for entry in entries}
    removed = set()
    while True:
        blocked = {
            name for name, entries in features.items()
            if any(
                entry in removed
                or entry.removeprefix("dep:").split("/")[0].rstrip("?") in UNPUBLISHABLE
                for entry in entries
            )
        }
        if not blocked:
            break
        removed |= blocked
        for name in blocked:
            del features[name]
    unexpected = [name for name in removed if not name.startswith(OMITTED_FEATURE_PREFIX)]
    if unexpected:
        sys.exit(f"These features now need a private fork: {', '.join(sorted(unexpected))}")

    # An optional dependency that no feature names would become a public feature of its own.
    after = {entry for entries in features.values() for entry in entries}
    orphaned = {entry.removeprefix("dep:") for entry in before - after if entry.startswith("dep:")}
    for table in dependency_tables(manifest):
        for name in orphaned & table.keys():
            if isinstance(table[name], dict) and table[name].get("optional"):
                del table[name]

    for kind in {"bench", "example"} & manifest.keys():
        manifest[kind] = [
            target for target in manifest[kind]
            if not removed.intersection(target.get("required-features", []))
        ]
    # The shared sources still mention the omitted features in `cfg` attributes.
    names = ", ".join(json.dumps(name) for name in sorted(removed))
    lints = manifest.setdefault("lints", {}).setdefault("rust", {})
    lints["unexpected_cfgs"] = {"level": "warn", "check-cfg": [f"cfg(feature, values({names}))"]}
    return removed


def stage_crate(name, manifest, staged, stage):
    source = SOURCES[name]
    omitted_directories = set()
    if name == "vivid_sdk":
        workspace = manifest["workspace"]
        omitted_directories = {"vendor", *workspace["members"], *workspace["exclude"]}
    manifest.pop("workspace", None)
    if name in {"vivid_sdk", "vivid_gpu_share"}:
        removed = omit_private_features(manifest)
        print(f"{name} omits: {', '.join(sorted(removed))}")

    package = manifest["package"]
    package.pop("publish", None)
    if name == "vivid_parley":
        package["name"] = name
        package["description"] = "Parley 0.12 with Vivid's font fallback correction"
        package["repository"] = REPOSITORY
        package["exclude"] = [*package.get("exclude", []), "/test-fonts"]

    for table in dependency_tables(manifest):
        for key, dependency in list(table.items()):
            if not isinstance(dependency, dict) or "path" not in dependency:
                continue
            if "version" not in dependency:
                if table is not manifest.get("dev-dependencies") and not any(
                    table is scope.get("dev-dependencies")
                    for scope in manifest.get("target", {}).values()
                ):
                    sys.exit(f"{name}: path dependency `{key}` has no version")
                # Cargo drops path-only development dependencies from packages as well.
                del table[key]
                continue
            target = RENAMED.get(key, key)
            if target not in SOURCES:
                sys.exit(f"{name}: path dependency `{key}` is not a published crate")
            if target != key:
                dependency["package"] = target
            if target in staged:
                dependency["path"] = f"../{target}"
            else:
                del dependency["path"]

    destination = stage / name
    listing = subprocess.run(
        ["git", "ls-files", "-z"], cwd=source, check=True, capture_output=True, text=True
    ).stdout
    for relative in filter(None, listing.split("\0")):
        if relative in RESERVED_FILES or relative.split("/")[0] in omitted_directories:
            continue
        if name == "vivid_sdk" and relative.startswith(OMITTED_FILES):
            continue
        if (source / relative).is_file():
            target = destination / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source / relative, target)
    write_manifest(destination / "Cargo.toml", manifest)


def require_clean(source):
    status = subprocess.run(
        ["git", "status", "--porcelain", "--untracked-files=no"],
        cwd=source, check=True, capture_output=True, text=True,
    ).stdout
    if status:
        sys.exit(f"Commit or stash changes in {source} before publishing:\n{status}")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--publish", action="store_true", help="upload to crates.io")
    parser.add_argument("--stage", type=Path, help="keep the staged workspace in this new directory")
    args = parser.parse_args()

    manifests = {n: tomllib.loads((p / "Cargo.toml").read_text()) for n, p in SOURCES.items()}
    staged = []
    for name, manifest in manifests.items():
        version = manifest["package"]["version"]
        if is_published(name, version):
            print(f"{name} {version} is already on crates.io")
        else:
            print(f"{name} {version} will be {'published' if args.publish else 'checked'}")
            staged.append(name)
    if not staged:
        return
    if args.publish:
        if PROTOCOL in staged:
            sys.exit(f"Publish {PROTOCOL} from its own repository first")
        require_clean(ROOT)

    with tempfile.TemporaryDirectory(prefix="vivid-crates-") as temporary:
        stage = args.stage.resolve() if args.stage else Path(temporary) / "stage"
        stage.mkdir(parents=True)
        for name in staged:
            stage_crate(name, manifests[name], staged, stage)
        write_manifest(stage / "Cargo.toml", {"workspace": {"members": staged, "resolver": "3"}})
        # Start from the versions the SDK is tested with; Cargo prunes what is unused.
        shutil.copy2(ROOT / "Cargo.lock", stage / "Cargo.lock")
        command = ["cargo", "publish", "--workspace", "--all-features"]
        if not args.publish:
            command.append("--dry-run")
        environment = {**os.environ, "CARGO_TARGET_DIR": str(stage / "target")}
        sys.stdout.flush()
        sys.exit(subprocess.run(command, cwd=stage, env=environment).returncode)


if __name__ == "__main__":
    main()
