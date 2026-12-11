#!/bin/sh
# Static Linux storage programs (musl), x86_64 and aarch64, as the tarballs
# storage.yaml and the Home Assistant add-on take, into target/linux. In
# rust:1-bookworm, from the repository at /src:
#
#     docker run --rm -v "$PWD:/src" -w /src rust:1-bookworm sh packaging/docker/build-tarballs.sh
#
# TARGETS="x86_64" for one architecture.
set -e
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends musl-tools gcc-aarch64-linux-gnu libc6-dev-arm64-cross >/dev/null
rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl
git config --global --add safe.directory /src
export CARGO_TARGET_DIR=/src/target/linux-build
export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-gnu-gcc
export CC_aarch64_unknown_linux_musl=aarch64-linux-gnu-gcc
for T in ${TARGETS:-x86_64 aarch64}; do
    cargo build --release --locked -p vork-storage-node -p vork-web -p vork-extract -p vork-fuse -p vork-classify --target $T-unknown-linux-musl
    D=/src/target/linux/vork-storage-$T; rm -rf $D; mkdir -p $D
    for b in vorkd vork-storage vork-storage-run vork-web vork-extractd vork-mount vork-classify; do cp $CARGO_TARGET_DIR/$T-unknown-linux-musl/release/$b $D/; done
    tar czf /src/target/linux/vork-storage-linux-$T.tar.gz -C $D .
done
ls -l /src/target/linux
