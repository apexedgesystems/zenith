# ==============================================================================
# Zenith dev image -- Rust + Node for build, test, lint, coverage, bench
#
# The Makefile runs its test, lint, fmt-check, coverage and bench targets
# in this image (docker compose run --rm -T dev ...); for a shell in it:
#   docker compose run --rm dev
# ==============================================================================

# Node.js comes from the image the frontend stage of ../Dockerfile
# builds on, by the same tag and index digest: the node that runs the
# tests is the node that builds the shipped bundle. Dependabot proposes
# the update of this line and of that stage separately; keep the two
# digests equal.
FROM node:26-bookworm-slim@sha256:91800df00693b328158b9ed5ed77eb28d63afdba500fed37789eed57dc17e214 AS node

# Pinned toolchain: local `make lint` must mean exactly what CI means.
# A floating tag skews by pull date -- CI builds fresh while local
# images sit cached, so the same Dockerfile yields different clippy
# versions. The tag and its index digest are one pin (dependabot
# proposes updates: a new tag, or a rebuilt tag's digest); keep it in
# step with the backend stage in ../Dockerfile.
FROM rust:1.100-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d

# node, and npm with the two commands that start it (both images are
# Debian bookworm, so the binary finds the libraries it was built for)
COPY --from=node /usr/local/bin/node /usr/local/bin/node
COPY --from=node /usr/local/lib/node_modules /usr/local/lib/node_modules
RUN ln -s ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm && \
    ln -s ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx && \
    node --version && npm --version

# Rust components: clippy and rustfmt for lint and the format check, and
# llvm-tools-preview for coverage (the llvm-profdata and llvm-cov of this
# toolchain, which cargo-llvm-cov drives)
RUN rustup component add clippy rustfmt llvm-tools-preview

# cargo-llvm-cov, the coverage driver (make coverage-backend): the
# project's release binary for this machine, checked against the sha256
# recorded here before it is unpacked. The version and both digests are
# bumped together by hand (dependabot reads no ARG).
ARG CARGO_LLVM_COV_VERSION=0.9.1
ARG CARGO_LLVM_COV_SHA256_X86_64=b3f68e625481fed9b16444174f3fa5ebcdbde4a1878803a35eabe2dcefcdc41a
ARG CARGO_LLVM_COV_SHA256_AARCH64=abf5f13c1520f8756d2192bfaaeadb0208f5b7eaa8cadc15bf847befa42b7360
RUN arch="$(uname -m)" && \
    case "$arch" in \
        x86_64) sha256="$CARGO_LLVM_COV_SHA256_X86_64" ;; \
        aarch64) sha256="$CARGO_LLVM_COV_SHA256_AARCH64" ;; \
        *) echo "cargo-llvm-cov: no digest recorded for $arch" >&2; exit 1 ;; \
    esac && \
    tarball="cargo-llvm-cov-$arch-unknown-linux-gnu.tar.gz" && \
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 --connect-timeout 30 \
        -o "/tmp/$tarball" \
        "https://github.com/taiki-e/cargo-llvm-cov/releases/download/v$CARGO_LLVM_COV_VERSION/$tarball" && \
    printf '%s  %s\n' "$sha256" "/tmp/$tarball" > /tmp/cargo-llvm-cov.sha256 && \
    sha256sum -c /tmp/cargo-llvm-cov.sha256 && \
    tar -xzf "/tmp/$tarball" -C /usr/local/cargo/bin --no-same-owner cargo-llvm-cov && \
    rm "/tmp/$tarball" /tmp/cargo-llvm-cov.sha256 && \
    cargo llvm-cov --version

WORKDIR /build
CMD ["bash"]
