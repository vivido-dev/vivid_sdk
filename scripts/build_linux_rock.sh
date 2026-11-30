#!/usr/bin/env bash
# Run from a writable SDK checkout with the sibling protocol checkout available.
set -euo pipefail
policy=${1:?expected manylinux_2_34 or musllinux_1_2}
version=${2:?expected Lua version or luajit}
hererocks=${3:?expected path to hererocks.py}
out=${4:?expected output directory}

case "$policy" in
    manylinux_2_34) ;;
    musllinux_1_2)
        # The addon is loaded into the interpreter's existing musl process.
        export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C target-feature=-crt-static"
        ;;
    *) echo "Unknown Linux package policy: $policy" >&2; exit 2 ;;
esac
case "$(uname -m)" in
    aarch64) arch=arm64 ;;
    x86_64) arch=x86_64 ;;
    *) echo "Unsupported Linux machine: $(uname -m)" >&2; exit 2 ;;
esac

runtime=$(mktemp -d)
trap 'rm -rf "$runtime"' EXIT
if [[ "$version" == luajit ]]; then
    variant=(-j '@c6ffc141a8762b41703f9287d63d93622a13dd8f')
    abi=luajit
    # LuaJIT's external unwind must cross Rust frames when a Lua caller catches
    # an extension error. Keep its unwinder shared with the native module.
    export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-Wl,--no-as-needed,-lgcc_s,--as-needed"
else
    variant=(-l "$version")
    abi=${version%.*}
fi
python3 "$hererocks" "$runtime" "${variant[@]}" -r 3.13.0 --no-readline
export PATH="$runtime/bin:$PATH"

# Use the same build backend on both libc families without mirror selection.
backend=luarocks-build-rust-mlua-0.2.7-1.src.rock
curl -fsSL --retry 3 "https://luarocks.org/$backend" -o "$runtime/$backend"
printf '%s  %s\n' 9187a70d6eac6b55fbef6e295f3f191f4a3d435188f2ed9551be7348b409944d "$runtime/$backend" | sha256sum --check
luarocks --tree "$runtime" install --deps-mode=one "$runtime/$backend"
luarocks --tree "$runtime" make --deps-mode=one vivid-sdk-scm-1.rockspec
mkdir -p "$out"
(cd "$out" && luarocks --tree "$runtime" pack vivid-sdk scm-1)
python3 scripts/test_rock_install.py "$out"/vivid-sdk-scm-1.linux-*.rock "$abi" --arch "$arch"
