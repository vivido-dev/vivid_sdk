#!/usr/bin/env bash
# Run from the SDK checkout inside the matching PyPA builder.
set -euo pipefail
policy=${1:?expected manylinux_2_34 or musllinux_1_2}
out=${2:?expected output directory}
arch=$(uname -m)
case "$policy" in
    manylinux_2_34) target="$arch-unknown-linux-gnu" ;;
    musllinux_1_2)
        target="$arch-unknown-linux-musl"
        # A Python extension is loaded into the interpreter's existing musl process.
        export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C target-feature=-crt-static"
        ;;
    *) echo "Unknown wheel policy: $policy" >&2; exit 2 ;;
esac
mkdir -p "$out"
maturin build --locked --release --target "$target" --compatibility "$policy" \
    --out "$out" --interpreter /opt/python/{cp314-cp314,cp314-cp314t,cp315-cp315t}/bin/python
cp scripts/{test_wheel_install,packed_smoke}.py "$out/"
cp scripts/test_linux_wheels.sh "$out/"
mkdir -p "$out/python-tests"
cp python-tests/*.py "$out/python-tests/"
