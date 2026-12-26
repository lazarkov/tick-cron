#!/usr/bin/env bash
# Builds the RPM packages tick-<ver>-1.el9.<arch>.rpm and tickd-<ver>-1.el9.<arch>.rpm.
#
# Everything happens inside a rockylinux:9 container, so the binaries link against RHEL 9's
# glibc (2.34) and run on RHEL/Rocky/Alma 9, Fedora and anything newer: Rust comes from
# rustup (cached in a Docker volume), the packages from rpmbuild with packaging/rpm/*.spec.
# Nothing but Docker is needed on the host. The packages are for the container's architecture
# (the Docker engine's) unless RPM_ARCH names another one: then cargo cross-compiles inside the
# native container, with clang and lld from the distribution and a sysroot of the foreign
# architecture's glibc, pam and gcc runtime packages (dnf download --forcearch, unpacked with
# rpm2cpio, never installed), which is many times faster than emulating the whole build with
# RPM_PLATFORM. The binaries link against the same RHEL 9 glibc either way.
#
#   scripts/build-rpm.sh                  # -> $OUT (default <repo>/target/dist)
#   OUT=/tmp/dist scripts/build-rpm.sh
#   RPM_ARCH=x86_64 scripts/build-rpm.sh  # x86_64 packages from an aarch64 machine (or the reverse)
#
# Environment:
#   OUT            output directory for the .rpm files (default: <repo>/target/dist)
#   TARGET_DIR     host directory for cargo's target dir, reused between builds
#                  (default: <repo>/target/rpm-<platform>)
#   RUST_VOLUME    Docker volume for rustup and cargo's registry (default tick-rpm-rust)
#   RPM_ARCH       architecture to build for: x86_64 or aarch64 (default: the container's); a
#                  foreign one is cross-compiled (see above)
#   RPM_PLATFORM   docker --platform (default: the engine's); linux/amd64 on an arm64 engine
#                  also builds x86_64 packages, through emulation (slow, see docs/install.md)
#   RPM_IMAGE      build image (default rockylinux:9)
#   RUST_TOOLCHAIN rustup toolchain (default stable)
#   CARGO_FLAGS    extra cargo build flags (default --locked)
#   TICK_FEATURES  tick-cli cargo features (default "pam,selinux"). pam: user jobs go through
#                  PAM, service "crond" when only cronie's /etc/pam.d/crond exists, like cronie
#                  (needs pam-devel, which the build installs). selinux: jobs run in the
#                  SELinux contexts cronie gives them, and the package ships the policy module
#                  and the crond_t copy of tick that this needs (see packaging/rpm/tick.spec;
#                  needs libselinux-devel and selinux-policy-devel, which the build installs).
#                  TICK_FEATURES= builds with neither: no PAM file, no policy module, and no
#                  dependency on libpam or libselinux
#   PACKAGER       the changelog's name <address> (set a real address for anything you publish)
#
# Inside the container the same script runs with --in-container.
set -euo pipefail

if [[ ${1:-} != --in-container ]]; then
	repo=$(cd "$(dirname "$0")/.." && pwd)
	platform=${RPM_PLATFORM:-}
	out=${OUT:-$repo/target/dist}
	tgt=${TARGET_DIR:-$repo/target/rpm-${platform:-native}${RPM_ARCH:+-$RPM_ARCH}}
	mkdir -p "$out" "$tgt"
	out=$(cd "$out" && pwd)
	tgt=$(cd "$tgt" && pwd)
	plat=()
	[[ -n $platform ]] && plat=(--platform "$platform")
	vol=${RUST_VOLUME:-tick-rpm-rust}
	[[ -n $platform ]] && vol=$vol-${platform//\//-}
	exec docker run --rm ${plat[@]+"${plat[@]}"} \
		-v "$repo:/src:ro" -v "$tgt:/tgt" -v "$out:/out" -v "$vol:/opt/rust" \
		-e RUSTUP_HOME=/opt/rust/rustup -e CARGO_HOME=/opt/rust/cargo \
		-e CARGO_TARGET_DIR=/tgt -e CARGO_FLAGS="${CARGO_FLAGS:---locked}" \
		-e RUST_TOOLCHAIN="${RUST_TOOLCHAIN:-stable}" -e TICK_FEATURES="${TICK_FEATURES-pam,selinux}" \
		-e PACKAGER="${PACKAGER:-tick Maintainers <maintainers@example.org>}" \
		-e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" -e RPM_ARCH="${RPM_ARCH:-}" \
		-w /src "${RPM_IMAGE:-rockylinux:9}" bash /src/scripts/build-rpm.sh --in-container
fi

# ---- inside rockylinux:9 ---------------------------------------------------------------------
src=/src
version=$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && $1=="version"{gsub(/"/,"",$3);print $3;exit}' "$src/Cargo.toml")
[[ -n $version ]] || { echo "build-rpm: no version in [workspace.package] of Cargo.toml" >&2; exit 1; }
rpmver=${version//-/\~} # 0.2.0-rc1 -> 0.2.0~rc1 sorts before 0.2.0

# tick-cli features: "pam" or "pam,selinux" or "pam selinux"; cargo takes them as tick-cli/<name>.
features=()
pam=no
selinux=no
for f in ${TICK_FEATURES//,/ }; do
	features+=("tick-cli/$f")
	[[ $f == pam ]] && pam=yes
	[[ $f == selinux ]] && selinux=yes
done
feat=()
((${#features[@]})) && feat=(--features "$(IFS=,; echo "${features[*]}")")
pkgs=()
[[ $pam == yes ]] && pkgs=(pam-devel)
# selinux-policy-devel builds the policy module (in rpmbuild's %build).
[[ $selinux == yes ]] && pkgs+=(libselinux-devel selinux-policy-devel)
native=$(uname -m)
arch=${RPM_ARCH:-$native}
case $arch in
x86_64 | aarch64) ;;
*) echo "build-rpm: RPM_ARCH must be x86_64 or aarch64, not $arch" >&2; exit 1 ;;
esac
cross=no
[[ $arch != "$native" ]] && cross=yes && pkgs+=(clang lld llvm cpio dnf-plugins-core)

dnf -q -y install gcc rpm-build systemd-rpm-macros ${pkgs[@]+"${pkgs[@]}"} >/dev/null
export PATH=$CARGO_HOME/bin:$PATH
if ! command -v rustup >/dev/null; then
	curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
		sh -s -- -y -q --profile minimal --default-toolchain none --no-modify-path
fi
rustup -q toolchain install "$RUST_TOOLCHAIN" --profile minimal >/dev/null
rustup -q default "$RUST_TOOLCHAIN"
work=$(mktemp -d /tmp/build-rpm.XXXXXX)
rel=release
rpmtarget=()
if [[ $cross == yes ]]; then
	# The foreign half of a native build: glibc (crt files, libc.so and its linker script),
	# kernel headers, libxcrypt (glibc-devel's crypt.h), pam (libpam.so) and gcc's runtime
	# (crtbegin*.o, libgcc.a, libgcc_s.so). Only gcc's /usr/lib/gcc is unpacked.
	triple=$arch-unknown-linux-gnu
	echo "build-rpm: cross-compiling $native -> $arch ($triple)"
	sys=$work/sysroot
	mkdir -p "$work/rpms" "$sys/usr/lib64" "$sys/usr/lib"
	# usrmerge: libc.so's linker script names /lib64/libc.so.6 and, on aarch64, the loader
	# as /lib/ld-linux-aarch64.so.1 (which glibc installs as /usr/lib/ld-linux-aarch64.so.1).
	ln -s usr/lib64 "$sys/lib64"
	ln -s usr/lib "$sys/lib"
	sysrpms=(glibc glibc-devel kernel-headers libxcrypt libxcrypt-devel libgcc gcc)
	[[ $arch == x86_64 ]] && sysrpms+=(glibc-headers) # a separate package on x86_64 only
	[[ $pam == yes ]] && sysrpms+=(pam pam-devel)
	# libselinux.so and what libselinux.so.1 links (pcre2).
	[[ $selinux == yes ]] && sysrpms+=(libselinux libselinux-devel pcre2)
	dnf -q download --forcearch="$arch" --arch="$arch" --destdir="$work/rpms" "${sysrpms[@]}" >/dev/null
	for f in "$work"/rpms/*.rpm; do
		pat=()
		[[ $(rpm -qp --qf '%{NAME}' "$f" 2>/dev/null) == gcc ]] && pat=('./usr/lib/gcc/*')
		(cd "$sys" && rpm2cpio "$f" | cpio -idm --quiet ${pat[@]+"${pat[@]}"})
	done
	cc=$work/$arch-cc
	printf '#!/bin/sh\nexec clang --target=%s-linux-gnu --sysroot=%s -fuse-ld=lld "$@"\n' "$arch" "$sys" >"$cc"
	chmod +x "$cc"
	rustup -q target add "$triple" >/dev/null
	tvar=${triple//-/_}
	export "CARGO_TARGET_${tvar^^}_LINKER=$cc" "CC_$tvar=$cc" "AR_$tvar=llvm-ar"
	export CARGO_BUILD_TARGET=$triple
	rel=$triple/release
	rpmtarget=(--target "$arch")
fi
echo "build-rpm: tick $rpmver ($arch), $(rustc --version), features: ${features[*]:-none}"

# /usr/bin/tick is linked non-PIE (see crates/tick-cli/build.rs). Unlike Debian, nothing here
# is set-id (tick-crontab is a plain link to tick), so no separate PIE build is needed.
# shellcheck disable=SC2086
cargo build --release $CARGO_FLAGS -p tick-cli -p tick-uplink -p tickd ${feat[@]+"${feat[@]}"}
bin=$CARGO_TARGET_DIR/$rel

epoch=${SOURCE_DATE_EPOCH:-$(stat -c %Y "$src/Cargo.toml")}
defs=(--define "_topdir $work" --define "tick_version $rpmver" --define "tick_bin $bin"
	--define "tick_src $src" --define "tick_date $(date -u -d "@$epoch" '+%a %b %d %Y')"
	--define "tick_packager $PACKAGER" --define "_buildhost tick-build"
	--define "use_source_date_epoch_as_buildtime 1" --define "tick_pam $([[ $pam == yes ]] && echo 1 || echo 0)"
	--define "tick_selinux $([[ $selinux == yes ]] && echo 1 || echo 0)")
export SOURCE_DATE_EPOCH=$epoch

# Man pages, if the tree has them (packaging/man/<name>.<section>).
man=()
[[ -f $src/packaging/man/tick.1 ]] && man=(--define "tick_man $src/packaging/man")
rpmbuild -bb --quiet ${rpmtarget[@]+"${rpmtarget[@]}"} "${defs[@]}" ${man[@]+"${man[@]}"} "$src/packaging/rpm/tick.spec"
man=()
[[ -f $src/packaging/man/tickd.8 ]] && man=(--define "tick_man $src/packaging/man")
rpmbuild -bb --quiet ${rpmtarget[@]+"${rpmtarget[@]}"} "${defs[@]}" ${man[@]+"${man[@]}"} "$src/packaging/rpm/tickd.spec"

for f in "$work"/RPMS/*/*.rpm; do
	install -m 0644 "$f" /out/
	g=/out/$(basename "$f")
	chown "${HOST_UID:-0}:${HOST_GID:-0}" "$g" 2>/dev/null || true
	echo "build-rpm: $g ($(du -h "$g" | cut -f1))"
	rpm -qp --requires "$g" | grep -v '^rpmlib(' | sed 's/^/  requires: /'
done
if dnf -q -y install rpmlint >/dev/null 2>&1 ||
	{ dnf -q -y install epel-release >/dev/null 2>&1 && dnf -q -y install rpmlint >/dev/null 2>&1; }; then
	echo "build-rpm: rpmlint"
	rpmlint -f "$src/packaging/rpm/tick.rpmlintrc" "$work"/RPMS/*/*.rpm || true
fi
