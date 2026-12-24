#!/usr/bin/env bash
# Builds the Debian packages tick_<ver>_<arch>.deb and tickd_<ver>_<arch>.deb.
#
# The release binaries are compiled inside the rust:1-bookworm image (so they link against
# bookworm's glibc) and the packages are assembled there with dpkg-deb; nothing but Docker is
# needed on the host. The architecture is the Docker engine's (arm64 on Apple silicon, amd64
# on most servers) unless DEB_ARCH names another one: then cargo cross-compiles inside the
# native container (gcc-<triple> and libc6-dev-<arch>-cross from apt), which is many times
# faster than emulation. DEB_PLATFORM=linux/amd64 still builds under emulation instead.
#
#   scripts/build-deb.sh                  # -> $OUT (default <repo>/target/dist)
#   OUT=/tmp/dist scripts/build-deb.sh
#   DEB_ARCH=amd64 scripts/build-deb.sh   # amd64 packages from an arm64 machine (or arm64 from amd64)
#
# Environment:
#   OUT            output directory for the .deb files (default: <repo>/target/dist)
#   TARGET_DIR     host directory for cargo's target dir, reused between builds
#                  (default: <repo>/target/deb-<platform>)
#   CARGO_REGISTRY host directory for cargo's registry cache (default: a Docker volume)
#   DEB_ARCH       Debian architecture to build for: amd64 or arm64 (default: the container's);
#                  a foreign one is cross-compiled. The probe and the man pages run the foreign
#                  binaries through the engine's binfmt emulation (Docker Desktop has it)
#   DEB_PLATFORM   docker --platform (default: the engine's)
#   RUST_IMAGE     build image (default rust:1-bookworm)
#   CARGO_FLAGS    extra cargo build flags (default --locked)
#   TICK_FEATURES  tick-cli cargo features for /usr/bin/tick (default "pam": user jobs go
#                  through PAM service "cron", like Debian's cron; needs libpam0g-dev, which
#                  the build installs). TICK_FEATURES= builds without PAM, and the package then
#                  ships no PAM file and does not depend on libpam0g
#   MAINTAINER     the packages' Maintainer field (set a real address for anything you publish)
#
# Inside the container the same script runs with --in-container.
set -euo pipefail

if [[ ${1:-} != --in-container ]]; then
	repo=$(cd "$(dirname "$0")/.." && pwd)
	platform=${DEB_PLATFORM:-}
	out=${OUT:-$repo/target/dist}
	tgt=${TARGET_DIR:-$repo/target/deb-${platform:-native}${DEB_ARCH:+-$DEB_ARCH}}
	mkdir -p "$out" "$tgt"
	out=$(cd "$out" && pwd)
	tgt=$(cd "$tgt" && pwd)
	reg=(-v tick-cargo-registry:/usr/local/cargo/registry)
	if [[ -n ${CARGO_REGISTRY:-} ]]; then
		mkdir -p "$CARGO_REGISTRY"
		reg=(-v "$(cd "$CARGO_REGISTRY" && pwd):/usr/local/cargo/registry")
	fi
	plat=()
	[[ -n $platform ]] && plat=(--platform "$platform")
	exec docker run --rm ${plat[@]+"${plat[@]}"} \
		-v "$repo:/src:ro" -v "$tgt:/tgt" -v "$out:/out" "${reg[@]}" \
		-e CARGO_TARGET_DIR=/tgt -e CARGO_FLAGS="${CARGO_FLAGS:---locked}" \
		-e MAINTAINER="${MAINTAINER:-Tick Maintainers <maintainers@example.org>}" \
		-e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" -e DEB_ARCH="${DEB_ARCH:-}" \
		-e TICK_FEATURES="${TICK_FEATURES-pam}" \
		-w /src "${RUST_IMAGE:-rust:1-bookworm}" bash /src/scripts/build-deb.sh --in-container
fi

# ---- inside rust:1-bookworm ------------------------------------------------------------------
src=/src
version=$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && $1=="version"{gsub(/"/,"",$3);print $3;exit}' "$src/Cargo.toml")
[[ -n $version ]] || { echo "build-deb: no version in [workspace.package] of Cargo.toml" >&2; exit 1; }
debver=${version//-/\~} # 0.2.0-rc1 -> 0.2.0~rc1 sorts before 0.2.0
native=$(dpkg --print-architecture)
arch=${DEB_ARCH:-$native}
case $arch in
amd64) triple=x86_64-unknown-linux-gnu gnu=x86_64-linux-gnu ;;
arm64) triple=aarch64-unknown-linux-gnu gnu=aarch64-linux-gnu ;;
*) echo "build-deb: DEB_ARCH must be amd64 or arm64, not $arch" >&2; exit 1 ;;
esac
rel=release
# tick-cli features: "pam" or "pam,foo" or "pam foo"; cargo takes them as tick-cli/<name>.
features=()
pam=no
for f in ${TICK_FEATURES//,/ }; do
	features+=("tick-cli/$f")
	[[ $f == pam ]] && pam=yes
done
pkgs=()
[[ $pam == yes ]] && pkgs=(libpam0g-dev)
if [[ $arch != "$native" ]]; then
	# Cross toolchain, plus the foreign libc6 so the foreign binaries can run (binfmt) for the
	# crontab probe and the man pages, and so dpkg-shlibdeps finds their libraries.
	echo "build-deb: cross-compiling $native -> $arch ($triple)"
	dpkg --add-architecture "$arch"
	apt-get -qq update >/dev/null
	DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends \
		"gcc-${gnu//_/-}" "libc6-dev-$arch-cross" "libc6:$arch" "libgcc-s1:$arch" ${pkgs[@]+"${pkgs[@]/%/:$arch}"} >/dev/null
	rustup target add "$triple" >/dev/null
	tvar=${triple//-/_}
	export "CARGO_TARGET_${tvar^^}_LINKER=$gnu-gcc" "CC_$tvar=$gnu-gcc" "AR_$tvar=$gnu-ar"
	export CARGO_BUILD_TARGET=$triple DEB_HOST_ARCH=$arch DEB_HOST_MULTIARCH=$gnu
	rel=$triple/release
elif ((${#pkgs[@]})); then
	apt-get -qq update >/dev/null
	DEBIAN_FRONTEND=noninteractive apt-get -qq install -y --no-install-recommends "${pkgs[@]}" >/dev/null
fi
echo "build-deb: tick $debver ($arch), $(rustc --version), features: ${features[*]:-none}"

feat=()
((${#features[@]})) && feat=(--features "$(IFS=,; echo "${features[*]}")")
# shellcheck disable=SC2086
cargo build --release $CARGO_FLAGS -p tick-cli -p tick-uplink -p tickd ${feat[@]+"${feat[@]}"}
bin=$CARGO_TARGET_DIR/$rel
# /usr/bin/tick is linked non-PIE (less private memory per agent; see crates/tick-cli/build.rs).
# The setgid tick-crontab copy is built as a PIE, so it keeps full address randomization. A
# separate target dir: TICK_PIE changes the link, and switching back and forth would relink.
# It is built without TICK_FEATURES: as tick-crontab it only edits crontabs and never runs a
# job, so PAM is dead code there, and keeping libpam (and its pam-session helper mode) out of
# the one set-id executable is the smaller attack surface.
# shellcheck disable=SC2086
TICK_PIE=1 CARGO_TARGET_DIR=$CARGO_TARGET_DIR/pie cargo build --release $CARGO_FLAGS -p tick-cli
pie_tick=$CARGO_TARGET_DIR/pie/$rel/tick

work=$(mktemp -d /tmp/build-deb.XXXXXX)
date_rfc=$(date -R -u -d "@${SOURCE_DATE_EPOCH:-$(stat -c %Y "$src/Cargo.toml")}")

# Does this build implement crontab(1) when started as tick-crontab? Only then may the copy be
# setgid crontab. (Without it, argv[0] is ignored and tick prints its command list.)
probe=$work/probe
mkdir -p "$probe"
cp "$pie_tick" "$probe/tick-crontab"
probe_out=$("$probe/tick-crontab" -l 2>&1 </dev/null || true)
if grep -qE 'unknown command|usage: tick <command>' <<<"$probe_out"; then
	crontab_setgid=no
	echo "build-deb: this tick has no crontab mode yet: /usr/bin/tick-crontab is packaged without setgid" >&2
else
	crontab_setgid=yes
fi

# man pages: the commands' own usage text, wrapped in roff.
roff_escape() { sed -e 's/\\/\\e/g' -e 's/^\./\\\&./' -e "s/^'/\\\\\\&'/"; }
manpage() { # name section title description; usage text on stdin
	local name=$1 sec=$2 title=$3 desc=$4
	printf '.TH %s %s "%s" "%s %s" "%s"\n' "${name^^}" "$sec" "$(date -u -d "$date_rfc" +%Y-%m-%d)" "$name" "$debver" "$title"
	printf '.SH NAME\n%s \\- %s\n' "$name" "$desc"
	printf '.SH DESCRIPTION\n.nf\n'
	roff_escape
	printf '.fi\n'
	printf '.SH FILES\n.nf\n/etc/default/tick\n/var/lib/tick/journal.db\n/usr/share/doc/tick/migration.md\n/usr/share/doc/tick/rollback.md\n.fi\n'
	printf '.SH SEE ALSO\ncrontab(5), cron(8), systemctl(1)\n'
}
tick_usage() {
	"$bin/tick" -h 2>&1 || true
	for c in run exec shadow validate next status logs doctor; do
		printf '\n== tick %s\n\n' "$c"
		"$bin/tick" "$c" -h 2>&1 | sed "s#$HOME#~#g" || true
	done
	cat <<-'EOF'

		== environment

		TICK_JOURNAL     journal database (tick.service sets /var/lib/tick/journal.db)
		TICK_SERVER      tickd URL; TICK_TOKEN_FILE, TICK_TOKEN, TICK_HOST, TICK_SPOOL
		TICK_UPLINK_BIN  path of the tick-uplink helper (default: next to tick, then PATH)
	EOF
}

doc_common() { # pkg docdir
	local pkg=$1 d=$2
	install -d "$d"
	gzip -9n -c >"$d/changelog.gz" <<-EOF # native package: changelog.gz
		$pkg ($debver) unstable; urgency=medium

		  * Built from the Tick workspace, version $version.

		 -- $MAINTAINER  $date_rfc
	EOF
	{
		cat <<-EOF
			Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
			Upstream-Name: tick
			Source: the Tick Cargo workspace

			Files: *
			Copyright: $(date -u -d "$date_rfc" +%Y) Tick contributors
			License: Apache-2.0

			License: Apache-2.0
			 On Debian systems, the full text of the Apache License, Version 2.0 can be
			 found in /usr/share/common-licenses/Apache-2.0.
		EOF
	} >"$d/copyright"
}

control() { # pkg root depends description...
	local pkg=$1 root=$2 deps=$3
	shift 3
	local size
	size=$(du -sk --exclude=DEBIAN "$root" | cut -f1)
	cat >"$root/DEBIAN/control" <<-EOF
		Package: $pkg
		Version: $debver
		Architecture: $arch
		Maintainer: $MAINTAINER
		Installed-Size: $size
		Depends: $deps
		Section: admin
		Priority: optional
		Description: $1
	EOF
	shift
	printf '%s\n' "$@" >>"$root/DEBIAN/control"
}

# The shared-library dependencies of the binaries, as dh_shlibdeps would compute them.
shlibdeps() { # binaries...
	local d=$work/shlibs
	mkdir -p "$d/debian"
	printf 'Source: tick\n\nPackage: tick\nArchitecture: any\n' >"$d/debian/control"
	(cd "$d" && dpkg-shlibdeps -O "$@" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
}

# ---- tick ------------------------------------------------------------------------------------
r=$work/tick
install -d "$r/DEBIAN" "$r/usr/bin" "$r/usr/lib/tick" "$r/lib/systemd/system" "$r/etc/default" \
	"$r/usr/share/man/man1"
install -m 0755 "$bin/tick" "$r/usr/bin/"
# The helper lives off PATH, where tick as root looks for it (uplink_proc.rs helper_path_for:
# $TICK_UPLINK_BIN, beside tick, /usr/lib/tick/tick-uplink). The /usr/bin link is for tick
# started by other users (tick exec in a user crontab), which look beside tick, then on PATH.
install -m 0755 "$bin/tick-uplink" "$r/usr/lib/tick/"
ln -s ../lib/tick/tick-uplink "$r/usr/bin/tick-uplink"
# A copy, not a link: the setgid bit belongs to this file alone, never to /usr/bin/tick.
install -m 0755 "$pie_tick" "$r/usr/bin/tick-crontab"
install -m 0644 "$src/packaging/systemd/tick.service" "$src/packaging/systemd/tick-shadow.service" \
	"$src/packaging/systemd/tick-shadow.timer" "$r/lib/systemd/system/"
# With PAM: Debian bookworm cron's /etc/pam.d/cron, byte for byte (extracted from
# cron_3.0pl1-162; sha256 50a70623...a84). postinst copies it to /etc/pam.d/cron only when that
# file is missing (no cron package). It is not a conffile of tick, so tick and cron never
# conflict over the path, and since the content is identical, dpkg lets a later cron install
# take the file over without a conffile prompt.
if [[ $pam == yes ]]; then
	install -D -m 0644 "$src/packaging/debian/tick/pam.cron" "$r/usr/share/tick/pam.d/cron"
fi
install -m 0644 "$src/packaging/systemd/tick.default" "$r/etc/default/tick"
doc_common tick "$r/usr/share/doc/tick"
install -m 0644 "$src/README.md" "$src/docs/install.md" "$src/docs/migration.md" \
	"$src/docs/rollback.md" "$r/usr/share/doc/tick/"
tick_usage | manpage tick 1 "Tick" "crontab-compatible cron with retries, logs and alerts" |
	gzip -9n >"$r/usr/share/man/man1/tick.1.gz"
# tick-crontab(1) is written by hand (packaging/man); stamp its date and version like the others.
sed '/^\.TH /c\
.TH TICK-CRONTAB 1 "'"$(date -u -d "$date_rfc" +%Y-%m-%d)"'" "tick-crontab '"$debver"'" "Tick"' \
	"$src/packaging/man/tick-crontab.1" | gzip -9n >"$r/usr/share/man/man1/tick-crontab.1.gz"
{
	echo "tick-uplink is started by tick itself (tick run, tick exec, tick shadow --push) when a"
	echo "control-plane server is set with --server or TICK_SERVER. It reads batched reports and"
	echo "the bearer token from tick over a pipe, delivers them to tickd over HTTPS with retries"
	echo "and backoff, and spools what it cannot deliver. It is not meant to be run by hand."
	echo
	echo "tick looks for it next to its own executable, then on PATH, or at \$TICK_UPLINK_BIN."
} | manpage tick-uplink 1 "Tick" "control-plane reporting helper for tick" |
	gzip -9n >"$r/usr/share/man/man1/tick-uplink.1.gz"
install -d "$r/usr/share/lintian/overrides"
cat >"$r/usr/share/lintian/overrides/tick" <<-'EOF'
	# Deliberate: fixed-address link saves ~256 KiB private memory per agent (tick-cli/build.rs).
	# The setgid copy, /usr/bin/tick-crontab, is a PIE.
	tick: hardening-no-pie [usr/bin/tick]
EOF
sed "s/@CRONTAB_SETGID@/$crontab_setgid/" "$src/packaging/debian/tick/postinst" >"$r/DEBIAN/postinst"
install -m 0755 "$src/packaging/debian/tick/prerm" "$src/packaging/debian/tick/postrm" "$r/DEBIAN/"
chmod 0755 "$r/DEBIAN/postinst"
echo /etc/default/tick >"$r/DEBIAN/conffiles"
deps=$(shlibdeps "$r/usr/bin/tick" "$r/usr/bin/tick-crontab" "$r/usr/lib/tick/tick-uplink")
control tick "$r" "${deps:+$deps, }passwd" \
	"crontab-compatible cron with retries, timeouts, logs and alerts" \
	" Tick reads your crontabs unchanged and adds what cron never had: retries," \
	" timeouts, overlap locks, captured output in a local run journal, output" \
	" assertions, and \"works in my shell but not in cron\" diagnosis." \
	" ." \
	" Three ways to adopt it: tick shadow observes cron's logs and reports" \
	" missed runs without running anything; tick exec wraps chosen jobs inside" \
	" the existing cron; tick run (tick.service) replaces the cron daemon. The" \
	" service is installed disabled and cron is never stopped by this package." \
	" ." \
	" Includes tick-uplink, the helper that reports runs to a tickd control plane."

# ---- tickd -----------------------------------------------------------------------------------
d=$work/tickd
install -d "$d/DEBIAN" "$d/usr/bin" "$d/lib/systemd/system" "$d/etc/default" "$d/usr/share/man/man8"
install -m 0755 "$bin/tickd" "$d/usr/bin/"
install -m 0644 "$src/packaging/systemd/tickd.service" "$d/lib/systemd/system/"
install -m 0600 "$src/packaging/systemd/tickd.default" "$d/etc/default/tickd"
install -d "$d/usr/share/lintian/overrides"
cat >"$d/usr/share/lintian/overrides/tickd" <<-'EOF'
	# Deliberate: it holds TICKD_ADMIN_TOKEN.
	tickd: non-standard-file-perm 0600 != 0644 [etc/default/tickd]
EOF
doc_common tickd "$d/usr/share/doc/tickd"
install -m 0644 "$src/docs/install.md" "$d/usr/share/doc/tickd/"
{
	"$bin/tickd" -h 2>&1 || true
	echo
	echo "Every flag can be set through the TICKD_* variable shown; tickd.service reads"
	echo "/etc/default/tickd. GET /healthz answers 200 when the server is up."
} | manpage tickd 8 "Tick" "the Tick control plane" | sed 's#/etc/default/tick$#/etc/default/tickd#; s#/var/lib/tick/journal.db#/var/lib/tickd/tickd.db#; /migration.md\|rollback.md/d' |
	gzip -9n >"$d/usr/share/man/man8/tickd.8.gz"
install -m 0755 "$src/packaging/debian/tickd/postinst" "$src/packaging/debian/tickd/prerm" \
	"$src/packaging/debian/tickd/postrm" "$d/DEBIAN/"
echo /etc/default/tickd >"$d/DEBIAN/conffiles"
deps=$(shlibdeps "$d/usr/bin/tickd")
control tickd "$d" "${deps:-libc6}" \
	"control plane for Tick agents: alerts on failed, missed and late cron jobs" \
	" tickd ingests runs and heartbeats from tick agents, knows every job's expected" \
	" schedule, and alerts (generic webhook, Slack) on failed, missed and too-long" \
	" runs. It keeps run history and an audit log in SQLite (bundled)." \
	" ." \
	" tickd.service runs it as a dynamic user with a strict sandbox; it is installed" \
	" disabled."

for p in "$r" "$d"; do
	(cd "$p" && find . -path ./DEBIAN -prune -o -type f -print | LC_ALL=C sort |
		sed 's#^\./##' | xargs md5sum >DEBIAN/md5sums)
	chmod 0644 "$p/DEBIAN/md5sums" "$p/DEBIAN/control" "$p/DEBIAN/conffiles"
done

for p in tick tickd; do
	f=/out/${p}_${debver}_${arch}.deb
	dpkg-deb --root-owner-group -Zxz --build "$work/$p" "$f" >/dev/null
	chown "${HOST_UID:-0}:${HOST_GID:-0}" "$f" 2>/dev/null || true
	echo "build-deb: $f ($(du -h "$f" | cut -f1))"
	dpkg-deb --info "$f" | sed -n 's/^ \(Depends\|Installed-Size\):/  \1:/p'
done
echo "build-deb: tick-crontab setgid: $crontab_setgid; PAM: $pam"
