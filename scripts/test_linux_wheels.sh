#!/usr/bin/env bash
# Run in a fresh PyPA image, with the unpacked release under /packed.
set -euo pipefail
mode=${1:?expected download or verify}
policy=${2:?expected a Linux wheel policy}
arch=$(uname -m)
shopt -s nullglob
archives=(/packed/vivid_sdk-*.whl)
if [[ ${#archives[@]} != 3 ]]; then
    echo "Expected three SDK wheels for $policy on $arch" >&2
    exit 1
fi
for tags in cp39-abi3 cp314-cp314t cp315-cp315t; do
    matches=(/packed/vivid_sdk-*-"$tags"-"$policy"_"$arch".whl)
    if [[ ${#matches[@]} != 1 ]]; then
        echo "Expected one $tags wheel for $policy on $arch" >&2
        exit 1
    fi
done
if [[ "$mode" == verify ]]; then
    other_dir=${3:?expected the wheel directory for the other libc}
    case "$policy" in
        manylinux_2_34) other_policy=musllinux_1_2 ;;
        musllinux_1_2) other_policy=manylinux_2_34 ;;
        *) echo "Unknown Linux wheel policy: $policy" >&2; exit 2 ;;
    esac
    foreign=("$other_dir"/vivid_sdk-*-"$other_policy"_"$arch".whl)
    if [[ ${#foreign[@]} != 3 ]]; then
        echo "Expected three $other_policy wheels for $arch" >&2
        exit 1
    fi
fi
for abi in cp39-cp39 cp310-cp310 cp311-cp311 cp312-cp312 cp313-cp313 \
           cp314-cp314 cp315-cp315 cp314-cp314t cp315-cp315t; do
    python=/opt/python/$abi/bin/python
    case "$mode" in
        download)
            "$python" -I -m pip download --only-binary=:all: \
                --dest "/test-wheels/$abi" 'pytest>=7.4'
            ;;
        verify)
            # Only the chosen interpreter is on PATH in the offline consumer.
            PATH="/opt/python/$abi/bin" "$python" -I /packed/test_wheel_install.py \
                /packed --test-wheels "/test-wheels/$abi" --other-platform-wheels "$other_dir"
            ;;
        *) echo "Unknown consumer mode: $mode" >&2; exit 2 ;;
    esac
done
