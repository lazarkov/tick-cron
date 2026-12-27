#!/usr/bin/env bash
# Builds the static Linux release tarball tick-<ver>-<arch>-linux-musl.tar.gz: tick,
# tick-uplink and tickd linked statically against musl, so they run on any Linux of that
# architecture (Alpine, BusyBox systems, any glibc distribution, scratch containers). It is
# also what scripts/build-apk.sh packages for Alpine.
#
# The binaries are compiled natively inside rust:1-alpine (musl is Alpine's libc), for the
# Docker engine's architecture: x86_64 on most servers, aarch64 on Apple silicon and arm64
# runners. No PAM and no SELinux (Alpine uses neither); everything else is the same build.
#
#   scripts/build-musl.sh                  # -> $OUT (default <repo>/target/dist)
#
# Environment:
#   OUT            output directory (default: <repo>/target/dist)
#   TARGET_DIR     host directory for cargo's target dir (default: <repo>/target/musl)
#   CARGO_REGISTRY host directory for cargo's registry cache (default: a Docker volume)
#   RUST_IMAGE     build image (default rust:1-alpine)
#   CARGO_FLAGS    extra cargo build flags (default --locked)
set -euo pipefail

if [[ ${1:-} != --in-container ]]; then
	repo=$(cd "$(dirname "$0")/.." && pwd)
	out=${OUT:-$repo/target/dist}
	tgt=${TARGET_DIR:-$repo/target/musl}
	mkdir -p "$out" "$tgt"
	out=$(cd "$out" && pwd)
	tgt=$(cd "$tgt" && pwd)
	reg=(-v tick-cargo-registry-musl:/usr/local/cargo/registry)
	if [[ -n ${CARGO_REGISTRY:-} ]]; then
		mkdir -p "$CARGO_REGISTRY"
		reg=(-v "$(cd "$CARGO_REGISTRY" && pwd):/usr/local/cargo/registry")
	fi
	exec docker run --rm -v "$repo:/src:ro" -v "$tgt:/tgt" -v "$out:/out" "${reg[@]}" \
		-e CARGO_TARGET_DIR=/tgt -e CARGO_FLAGS="${CARGO_FLAGS:---locked}" \
		-e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" \
		-w /src "${RUST_IMAGE:-rust:1-alpine}" sh -c 'apk add -q bash musl-dev >/dev/null && exec bash /src/scripts/build-musl.sh --in-container'
fi

# ---- inside rust:1-alpine --------------------------------------------------------------------
src=/src
version=$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && $1=="version"{gsub(/"/,"",$3);print $3;exit}' "$src/Cargo.toml")
[[ -n $version ]] || { echo "build-musl: no version in [workspace.package] of Cargo.toml" >&2; exit 1; }
arch=$(uname -m)
case $arch in
x86_64 | aarch64) ;;
*) echo "build-musl: unsupported architecture $arch" >&2; exit 1 ;;
esac
echo "build-musl: tick $version ($arch-linux-musl), $(rustc --version)"
# shellcheck disable=SC2086
cargo build --release $CARGO_FLAGS -p tick-cli -p tick-uplink -p tickd
bin=$CARGO_TARGET_DIR/release

# Static, or it is not this tarball: a dynamically linked binary would need musl installed.
for b in tick tick-uplink tickd; do
	if grep -q '=>' <<<"$(ldd "$bin/$b" 2>&1)"; then
		echo "build-musl: $b is dynamically linked:" >&2
		ldd "$bin/$b" >&2
		exit 1
	fi
done
"$bin/tick" next -n 1 '0 3 * * *' >/dev/null

name=tick-$version-$arch-linux-musl
work=$(mktemp -d)
d=$work/$name
mkdir -p "$d/bin" "$d/share/doc" "$d/openrc" "$d/systemd"
cp "$bin/tick" "$bin/tick-uplink" "$bin/tickd" "$d/bin/"
cp "$src/README.md" "$src/LICENSE" "$d/"
cp "$src/docs/install.md" "$src/docs/migration.md" "$src/docs/rollback.md" "$d/share/doc/"
cp "$src/packaging/openrc/"* "$d/openrc/"
cp "$src/packaging/systemd/"*.service "$src/packaging/systemd/"*.timer "$d/systemd/"
tar -C "$work" -czf "/out/$name.tar.gz" --owner=0 --group=0 "$name" 2>/dev/null ||
	tar -C "$work" -czf "/out/$name.tar.gz" "$name"
chown "$HOST_UID:$HOST_GID" "/out/$name.tar.gz"
echo "build-musl: /out/$name.tar.gz"
