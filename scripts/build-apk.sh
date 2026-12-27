#!/usr/bin/env bash
# Builds the signed Alpine packages tick-<ver>-r0.apk and tickd-<ver>-r0.apk, per architecture,
# from the static tarballs of scripts/build-musl.sh, and optionally a signed apk repository.
# Nothing is compiled: abuild (in alpine:3) packs the prebuilt binaries, so aarch64 packages
# can be made on an x86_64 machine and the other way round.
#
#   scripts/build-musl.sh && APK_KEY=/secure/tick.rsa scripts/build-apk.sh
#
# Environment:
#   PKGS        directory with tick-<ver>-<arch>-linux-musl.tar.gz (default <repo>/target/dist)
#   OUT         output: <OUT>/<arch>/*.apk, plus APKINDEX.tar.gz with REPO=1
#               (default <repo>/target/apk)
#   APK_KEY     RSA private key (PEM) that signs the packages and the index. apk trusts a
#               key by its file name in /etc/apk/keys, so the public half is published as
#               <APK_KEY_NAME>.pub (written to <OUT>/<APK_KEY_NAME>.pub).
#               Unset with TEST_KEY=1: a throwaway key named tick-test-NOT-FOR-PRODUCTION.rsa
#   APK_KEY_NAME the key's name (default tick.rsa; tick-test-NOT-FOR-PRODUCTION.rsa for TEST_KEY)
#   REPO        1: also index each architecture (APKINDEX.tar.gz, signed)
#   TICK_URL    the packages' url field
set -euo pipefail

src=$(cd "$(dirname "$0")/.." && pwd)
PKGS=${PKGS:-$src/target/dist}
OUT=${OUT:-$src/target/apk}
version=$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && $1=="version"{gsub(/"/,"",$3);print $3;exit}' "$src/Cargo.toml")
die() { echo "build-apk: $*" >&2; exit 1; }

# Alpine versions: 0.2.0-rc.1 or 0.2.0-rc1 -> 0.2.0_rc1 (sorts before 0.2.0, as in Cargo).
apkver=$(sed -E 's/-(alpha|beta|pre|rc)\.?([0-9]*)$/_\1\2/' <<<"$version")
[[ $apkver =~ ^[0-9]+(\.[0-9]+)*(_(alpha|beta|pre|rc)[0-9]*)?$ ]] ||
	die "version $version has no Alpine form (got $apkver)"

shopt -s nullglob
tars=("$PKGS"/tick-"$version"-*-linux-musl.tar.gz)
shopt -u nullglob
((${#tars[@]})) || die "no tick-$version-*-linux-musl.tar.gz in $PKGS (run scripts/build-musl.sh)"

work=$(mktemp -d "${TMPDIR:-/tmp}/tick-apk.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/keys" "$work/in"
if [[ -n ${APK_KEY:-} ]]; then
	cp "$APK_KEY" "$work/keys/key.rsa"
	keyname=${APK_KEY_NAME:-tick.rsa}
elif [[ ${TEST_KEY:-} == 1 ]]; then
	keyname=${APK_KEY_NAME:-tick-test-NOT-FOR-PRODUCTION.rsa}
	test_key="$(dirname "$OUT")/$keyname"
	if [[ ! -s $test_key ]]; then
		echo "build-apk: generating a throwaway test key ($test_key)"
		openssl genrsa -out "$test_key" 4096 2>/dev/null || die "openssl genrsa failed"
		chmod 600 "$test_key"
	fi
	cp "$test_key" "$work/keys/key.rsa"
else
	die "APK_KEY is required (or TEST_KEY=1 for a throwaway key)"
fi
[[ $keyname == *.rsa ]] || die "APK_KEY_NAME must end in .rsa (apk looks the key up as NAME.pub)"
cp "${tars[@]}" "$work/in/"
cp -R "$src/packaging/alpine" "$work/alpine"
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)

docker run --rm -v "$work:/w" -v "$OUT:/out" -e APKVER="$apkver" -e VERSION="$version" \
	-e KEYNAME="$keyname" -e REPO="${REPO:-0}" -e TICK_URL="${TICK_URL:-}" \
	-e HOST_UID="$(id -u)" -e HOST_GID="$(id -g)" alpine:3 sh -ec '
	apk add -q abuild fakeroot openssl >/dev/null
	adduser -D builder && addgroup builder abuild
	mkdir -p /home/builder/.abuild
	cp /w/keys/key.rsa "/home/builder/.abuild/$KEYNAME"
	openssl rsa -in /w/keys/key.rsa -pubout -out "/home/builder/.abuild/$KEYNAME.pub" 2>/dev/null
	cp "/home/builder/.abuild/$KEYNAME.pub" /etc/apk/keys/
	echo "PACKAGER_PRIVKEY=/home/builder/.abuild/$KEYNAME" > /home/builder/.abuild/abuild.conf
	echo "PACKAGER=\"tick maintainers <packages@tick.invalid>\"" >> /home/builder/.abuild/abuild.conf
	chown -R builder /home/builder/.abuild
	for t in /w/in/*.tar.gz; do
		arch=$(basename "$t" .tar.gz); arch=${arch#tick-$VERSION-}; arch=${arch%-linux-musl}
		b=/home/builder/$arch; rm -rf "$b"; mkdir -p "$b/dist"
		cp /w/alpine/* "$b/"
		tar -xzf "$t" -C "$b/dist" --strip-components=1
		chown -R builder "$b"
		su builder -c "cd $b && CHOST=$arch-alpine-linux-musl TICK_APKVER=$APKVER TICK_URL=\"$TICK_URL\" \
			abuild -d -P /home/builder/packages" >/dev/null 2>/w/abuild-$arch.log ||
			{ cat /w/abuild-$arch.log >&2; exit 1; }
		mkdir -p "/out/$arch"
		cp /home/builder/packages/*/$arch/*.apk "/out/$arch/"
		if [ "$REPO" = 1 ]; then
			cd "/out/$arch"
			apk index -q --no-warnings -o APKINDEX.tar.gz --rewrite-arch "$arch" *.apk
			su builder -c "abuild-sign -k /home/builder/.abuild/$KEYNAME /out/$arch/APKINDEX.tar.gz" >/dev/null
			cd /
		fi
		echo "build-apk: $arch: $(cd /out/$arch && ls *.apk | tr "\n" " ")"
	done
	cp "/home/builder/.abuild/$KEYNAME.pub" /out/
	chown -R "$HOST_UID:$HOST_GID" /out'
echo "build-apk: signed with $keyname; packages in $OUT"
