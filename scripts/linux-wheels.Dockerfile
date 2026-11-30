# Native packages must link against the selected PyPA image's libc.
ARG RUST_IMAGE=rust:1.95-bookworm
ARG PYTHON_IMAGE=quay.io/pypa/manylinux_2_34_x86_64:latest
FROM ${RUST_IMAGE} AS rust
FROM ${PYTHON_IMAGE} AS toolchain
COPY --from=rust /usr/local/rustup/toolchains/ /opt/rust/
RUN set -eu; set -- /opt/rust/*/bin; test "$#" -eq 1; ln -s "$1" /opt/rust-bin
ENV PATH="/opt/rust-bin:${PATH}"

FROM toolchain AS rock-toolchain
RUN if command -v apk >/dev/null; then \
        apk add --no-cache ca-certificates curl git unzip zip; \
    else \
        dnf install -y ca-certificates curl git unzip zip && dnf clean all; \
    fi

FROM toolchain
RUN /opt/python/cp314-cp314/bin/pip install --disable-pip-version-check 'maturin>=1.9.4,<2'
ENV PATH="/opt/python/cp314-cp314/bin:${PATH}"
