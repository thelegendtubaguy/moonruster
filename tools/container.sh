#!/bin/sh
# Builds and tests in one pinned container, which sees this folder (read-only)
# and a cache folder, and has a network only to fetch the locked crates.
#
# usage: tools/container.sh fetch               the crates of Cargo.lock
#        tools/container.sh test [cargo args]   the tests
#        tools/container.sh build               the static arm64 program, in <cache>/dist
#        tools/container.sh run <command>       anything else, without a network
#
# MOONRUSTER_CACHE  the cache folder (default: ~/.cache/moonruster)
# MOONRUSTER_JOBS   how many processors and jobs cargo gets (default: 6)
set -eu

# rust:1.97.1-alpine, Alpine 3.24. Its own target is musl, so a build is static
IMAGE=rust:1.97.1-alpine@sha256:3c38f3f82c2f3d73da3b38e18d279393a04cb43ddded0e35088a8c3324d40900
CACHE=${MOONRUSTER_CACHE:-$HOME/.cache/moonruster}
SRC=$(cd "$(dirname "$0")/.." && pwd)
mkdir -p "$CACHE"

in_container() {
    network=$1
    shift
    docker run --rm --platform linux/arm64 --network "$network" --cpus "${MOONRUSTER_JOBS:-6}" --memory 10g \
        --cap-drop ALL --security-opt no-new-privileges --user "$(id -u):$(id -g)" \
        --tmpfs /tmp:size=2g,exec --shm-size 256m \
        -v "$SRC:/src:ro" -v "$CACHE:/cache" -w /src \
        -e HOME=/tmp -e CARGO_HOME=/cache/cargo -e CARGO_TARGET_DIR=/cache/target \
        -e CARGO_BUILD_JOBS="${MOONRUSTER_JOBS:-6}" -e CARGO_INCREMENTAL=0 \
        "$IMAGE" "$@"
}

case ${1:-} in
    fetch) in_container bridge cargo fetch --locked ;;
    test) shift; in_container none cargo test --locked --offline "$@" ;;
    build)
        in_container none sh -ec '
            cargo build --locked --offline --release
            mkdir -p /cache/dist
            cp /cache/target/release/moonruster /cache/dist/moonruster-linux-aarch64
            cd /cache/dist
            if ldd moonruster-linux-aarch64 2>/dev/null | grep -v ld-musl; then
                echo "the program is not static" >&2
                exit 1
            fi
            ls -l moonruster-linux-aarch64
            sha256sum moonruster-linux-aarch64 | tee moonruster-linux-aarch64.sha256'
        ;;
    run) shift; in_container none "$@" ;;
    *) sed -n '2,12s/^# \{0,1\}//p' "$0"; exit 1 ;;
esac
