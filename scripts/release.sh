#!/usr/bin/env bash
# Turns built packages into a release site: signed apt and dnf repositories, release tarballs
# with signed checksums, a Homebrew formula and an installer, as one static directory tree
# that any static host (object storage, a CDN, nginx, GitHub Pages) can serve unchanged.
#
#   scripts/build-deb.sh && DEB_ARCH=amd64 scripts/build-deb.sh     # -> target/dist
#   scripts/build-rpm.sh && RPM_ARCH=x86_64 scripts/build-rpm.sh    # -> target/dist
#   scripts/build-musl.sh                     # optional: static tarball, Alpine packages
#   BASE_URL=https://pkg.example.com/tick GPG_KEY=/secure/tick-signing.asc scripts/release.sh
#
# Output ($OUT, default <repo>/target/site), every path relative to BASE_URL:
#
#   install.sh                          curl -fsSL $BASE_URL/install.sh | sh
#   tick.asc, tick-archive-keyring.gpg  the signing key (armored; binary, for apt's Signed-By)
#   apt/                                deb $BASE_URL/apt stable main (amd64, arm64)
#   rpm/tick.repo, rpm/el9/<arch>/      dnf repository, signed packages and metadata
#   apk/<arch>/, apk/<key>.rsa.pub      Alpine repository (when there are musl tarballs and
#                                       an APK_KEY): signed packages and APKINDEX
#   releases/v<ver>/                    tarballs per platform, SHA256SUMS, SHA256SUMS.asc
#   homebrew/tick.rb                    formula for a tap (see docs/install.md)
#
# Environment:
#   BASE_URL   the URL the site will be served from (required; file:///path works for tests
#              and air-gapped mirrors)
#   GPG_KEY    armored private signing key (RSA, sign-capable). Unset with TEST_KEY=1: a
#              throwaway key is generated next to $OUT and its public half says
#              "NOT FOR PRODUCTION"; never publish a site signed with it
#   GPG_PASSPHRASE_FILE  file with the key's passphrase, if it has one
#   APK_KEY    RSA private key (PEM) for the Alpine repository (see scripts/build-apk.sh).
#              With TEST_KEY=1 and no APK_KEY, a throwaway one; without either the site has
#              no apk repository (the static tarballs are still released)
#   PKGS       directory with the .deb and .rpm files (default <repo>/target/dist)
#   OUT        output directory (default <repo>/target/site); replaced if it exists
#   MACOS      1 (default on macOS): build and include the macOS tarball with the host's cargo;
#              tick-<ver>-<arch>-apple-darwin.tar.gz files in $PKGS are used instead if present
#   SUITE      apt suite (default stable)
#
# Only Docker is needed on the host (and cargo for the macOS tarball). Nothing is uploaded.
set -euo pipefail

src=$(cd "$(dirname "$0")/.." && pwd)
: "${BASE_URL:?BASE_URL is required (where the site will be served from)}"
BASE_URL=${BASE_URL%/}
PKGS=${PKGS:-$src/target/dist}
OUT=${OUT:-$src/target/site}
SUITE=${SUITE:-stable}
MACOS=${MACOS:-$([[ $(uname -s) == Darwin ]] && echo 1 || echo 0)}
version=$(awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && $1=="version"{gsub(/"/,"",$3);print $3;exit}' "$src/Cargo.toml")
debver=${version//-/\~}
die() { echo "release: $*" >&2; exit 1; }

shopt -s nullglob
debs=("$PKGS"/tick_"$debver"_*.deb "$PKGS"/tickd_"$debver"_*.deb)
rpms=("$PKGS"/tick-"$debver"-*.rpm "$PKGS"/tickd-"$debver"-*.rpm)
shopt -u nullglob
((${#debs[@]})) || die "no .deb for $debver in $PKGS (run scripts/build-deb.sh)"
((${#rpms[@]})) || die "no .rpm for $debver in $PKGS (run scripts/build-rpm.sh)"

work=$(mktemp -d "${TMPDIR:-/tmp}/tick-release.XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/keys"

# ---- the signing key ----
if [[ -n ${GPG_KEY:-} ]]; then
	cp "$GPG_KEY" "$work/keys/private.asc"
elif [[ ${TEST_KEY:-} == 1 ]]; then
	test_key="$(dirname "$OUT")/tick-test-signing.key"
	if [[ ! -s $test_key ]]; then
		echo "release: generating a throwaway test key ($test_key)"
		docker run --rm -v "$work/keys:/k" debian:bookworm sh -ec '
			apt-get -qq update >/dev/null && apt-get -qq install -y gnupg >/dev/null
			export GNUPGHOME=$(mktemp -d)
			gpg --batch --pinentry-mode loopback --passphrase "" --quick-gen-key \
				"tick test signing key (NOT FOR PRODUCTION) <packages@tick.invalid>" rsa4096 sign 2y
			gpg --batch --armor --export-secret-keys > /k/private.asc'
		install -m 600 "$work/keys/private.asc" "$test_key"
	else
		cp "$test_key" "$work/keys/private.asc"
	fi
else
	die "GPG_KEY is required (or TEST_KEY=1 for a throwaway key)"
fi
[[ -n ${GPG_PASSPHRASE_FILE:-} ]] && cp "$GPG_PASSPHRASE_FILE" "$work/keys/passphrase"
touch "$work/keys/passphrase"

rm -rf "$OUT"
mkdir -p "$OUT"/{apt/pool/main/t,rpm/el9,releases/v"$version",homebrew} "$work/in"
cp "${debs[@]}" "$OUT/apt/pool/main/t/"
cp "${rpms[@]}" "$work/in/"

# Shared shell for the containers: a GNUPGHOME with the key, and a sign function.
cat > "$work/keys/gpg.sh" <<'EOF'
export GNUPGHOME=$(mktemp -d)
gpg --batch --quiet --import /k/private.asc
FPR=$(gpg --batch --with-colons --list-secret-keys | awk -F: '/^fpr/{print $10; exit}')
GPGOPTS="--batch --yes --pinentry-mode loopback --passphrase-file /k/passphrase --digest-algo SHA512 --local-user $FPR"
EOF

# ---- apt: pool, Packages per architecture, signed Release / InRelease; the public key ----
docker run --rm -v "$work/keys:/k:ro" -v "$OUT:/site" -e SUITE="$SUITE" -e VERSION="$version" \
	debian:bookworm sh -ec '
	apt-get -qq update >/dev/null && apt-get -qq install -y gnupg dpkg-dev apt-utils >/dev/null
	. /k/gpg.sh
	gpg --batch --armor --export "$FPR" > /site/tick.asc
	gpg --batch --export "$FPR" > /site/tick-archive-keyring.gpg
	cd /site/apt
	for a in amd64 arm64; do
		d=dists/$SUITE/main/binary-$a; mkdir -p $d
		dpkg-scanpackages --arch $a --multiversion pool /dev/null 2>/dev/null > $d/Packages
		[ -s $d/Packages ] || { echo "release: no $a packages" >&2; exit 1; }
		gzip -9kn $d/Packages
	done
	apt-ftparchive \
		-o APT::FTPArchive::Release::Origin=tick -o APT::FTPArchive::Release::Label=tick \
		-o APT::FTPArchive::Release::Suite=$SUITE -o APT::FTPArchive::Release::Codename=$SUITE \
		-o APT::FTPArchive::Release::Architectures="amd64 arm64" \
		-o APT::FTPArchive::Release::Components=main \
		-o APT::FTPArchive::Release::Description="tick $VERSION" \
		release dists/$SUITE > dists/$SUITE/Release
	gpg $GPGOPTS --clearsign -o dists/$SUITE/InRelease dists/$SUITE/Release
	gpg $GPGOPTS --armor --detach-sign -o dists/$SUITE/Release.gpg dists/$SUITE/Release
	echo "release: apt signed by $FPR"'

# ---- dnf: signed packages, repodata with a signed repomd.xml, tick.repo ----
docker run --rm -v "$work/keys:/k:ro" -v "$work/in:/in:ro" -v "$OUT:/site" -e BASE_URL="$BASE_URL" \
	rockylinux:9 sh -ec '
	dnf -q -y install gnupg2 rpm-sign createrepo_c >/dev/null
	. /k/gpg.sh
	for f in /in/*.rpm; do
		a=$(rpm -qp --qf "%{ARCH}" "$f" 2>/dev/null); mkdir -p /site/rpm/el9/$a; cp "$f" /site/rpm/el9/$a/
	done
	cat > ~/.rpmmacros <<M
%_gpg_name $FPR
%__gpg_sign_cmd %{__gpg} gpg $GPGOPTS --no-armor --detach-sign -o %{__signature_filename} %{__plaintext_filename}
M
	rpmsign --addsign /site/rpm/el9/*/*.rpm >/dev/null
	gpg --batch --armor --export "$FPR" > /tmp/k.asc && rpm --import /tmp/k.asc
	rpm -K /site/rpm/el9/*/*.rpm | grep -v "digests signatures OK" && { echo "release: rpm signature check failed" >&2; exit 1; }
	for d in /site/rpm/el9/*/; do
		createrepo_c -q "$d"
		gpg $GPGOPTS --armor --detach-sign -o "$d/repodata/repomd.xml.asc" "$d/repodata/repomd.xml"
	done
	cat > /site/rpm/tick.repo <<R
[tick]
name=tick
baseurl=$BASE_URL/rpm/el9/\$basearch
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=$BASE_URL/tick.asc
R
	echo "release: rpm signed by $FPR"'

# ---- tarballs: the Linux binaries from the .debs, macOS from the host's cargo ----
rel="$OUT/releases/v$version"
tarball() { # <dir with bin/ etc.> <platform>
	local name="tick-$version-$2"
	mv "$1" "$work/$name"
	tar -C "$work" -czf "$rel/$name.tar.gz" --owner=0 --group=0 "$name" 2>/dev/null ||
		tar -C "$work" -czf "$rel/$name.tar.gz" "$name"
}
# Static musl tarballs (scripts/build-musl.sh), taken as they are; Alpine packages from them.
shopt -s nullglob
musl=("$PKGS"/tick-"$version"-*-linux-musl.tar.gz)
shopt -u nullglob
((${#musl[@]})) && cp "${musl[@]}" "$rel/"
apk_name='' apk_sha=''
if ((${#musl[@]})) && [[ -n ${APK_KEY:-} || ${TEST_KEY:-} == 1 ]]; then
	# A throwaway key is kept next to the site (like the GPG test key), never inside it.
	apk_key=${APK_KEY:-}
	if [[ -z $apk_key ]]; then
		apk_key="$(dirname "$OUT")/tick-test-NOT-FOR-PRODUCTION.rsa"
		[[ -s $apk_key ]] || (umask 077 && openssl genrsa -out "$apk_key" 4096 2>/dev/null) ||
			die "openssl genrsa failed"
		export APK_KEY_NAME=tick-test-NOT-FOR-PRODUCTION.rsa
	fi
	APK_KEY=$apk_key PKGS=$PKGS OUT=$OUT/apk REPO=1 TICK_URL=$BASE_URL "$src/scripts/build-apk.sh"
	apk_pub=$(cd "$OUT/apk" && ls ./*.rsa.pub)
	apk_pub=${apk_pub#./}
	apk_name=${apk_pub%.pub}
	apk_sha=$(shasum -a 256 "$OUT/apk/$apk_pub" | cut -d' ' -f1)
elif ((${#musl[@]})); then
	echo "release: no APK_KEY: no apk repository (the static tarballs are released)" >&2
fi
for a in amd64:x86_64-linux-gnu arm64:aarch64-linux-gnu; do
	da=${a%%:*}
	t="$work/x-$da"
	mkdir -p "$t"
	docker run --rm -v "$OUT/apt/pool/main/t:/p:ro" -v "$t:/t" debian:bookworm sh -ec "
		for p in /p/tick_${debver}_$da.deb /p/tickd_${debver}_$da.deb; do dpkg-deb -x \$p /x; done
		mkdir -p /t/bin /t/share/man /t/share/doc /t/systemd
		cp /x/usr/bin/tick /x/usr/bin/tickd /x/usr/lib/tick/tick-uplink /t/bin/
		cp -r /x/usr/share/man/* /t/share/man/
		cp /x/usr/share/doc/tick/*.md /t/share/doc/ 2>/dev/null || true
		cp /x/lib/systemd/system/* /x/usr/lib/systemd/system/* /t/systemd/ 2>/dev/null || true
		chown -R $(id -u):$(id -g) /t"
	cp "$src/README.md" "$src/LICENSE"* "$t/" 2>/dev/null || true
	tarball "$t" "${a#*:}"
done
# macOS tarballs built elsewhere (CI's macOS job) are taken as they are.
shopt -s nullglob
for t in "$PKGS"/tick-"$version"-*-apple-darwin.tar.gz; do
	cp "$t" "$rel/"
	MACOS=0
done
shopt -u nullglob
if [[ $MACOS == 1 ]]; then
	command -v cargo >/dev/null || die "MACOS=1 needs cargo"
	mt=${MAC_TARGET_DIR:-$src/target/release-macos}
	CARGO_TARGET_DIR=$mt cargo build -q --release --locked -p tick-cli -p tick-uplink -p tickd
	m="$work/x-mac"
	mkdir -p "$m/bin"
	cp "$mt/release/tick" "$mt/release/tick-uplink" "$mt/release/tickd" "$m/bin/"
	cp "$src/README.md" "$src/LICENSE"* "$m/" 2>/dev/null || true
	tarball "$m" "$(uname -m | sed 's/arm64/aarch64/')-apple-darwin"
fi

# ---- checksums, signed; Homebrew formula; installer ----
(cd "$rel" && shasum -a 256 *.tar.gz > SHA256SUMS)
docker run --rm -v "$work/keys:/k:ro" -v "$rel:/r" debian:bookworm sh -ec '
	apt-get -qq update >/dev/null && apt-get -qq install -y gnupg >/dev/null
	. /k/gpg.sh
	gpg $GPGOPTS --armor --detach-sign -o /r/SHA256SUMS.asc /r/SHA256SUMS'

sum() { awk -v f="tick-$version-$1.tar.gz" '$2==f{print $1}' "$rel/SHA256SUMS"; }
formula_platform() { # <platform> <on_*> <arch test>
	local s
	s=$(sum "$1")
	[[ -n $s ]] || return 0
	printf '  %s do\n    if %s\n      url "%s/releases/v%s/tick-%s-%s.tar.gz"\n      sha256 "%s"\n    end\n  end\n' \
		"$2" "$3" "$BASE_URL" "$version" "$version" "$1" "$s"
}
{
	cat <<EOF
# Homebrew formula for tick $version, generated by scripts/release.sh. Publish it in a tap
# repository (homebrew-tick/Formula/tick.rb), then: brew install <owner>/tick/tick
class tick < Formula
  desc "Crontab-compatible cron with retries, timeouts, run history and alerts"
  homepage "$BASE_URL"
  version "$version"
  license "$(awk -F'"' '/^license/{print $2; exit}' "$src/Cargo.toml")"

EOF
	formula_platform aarch64-apple-darwin on_macos "Hardware::CPU.arm?"
	formula_platform x86_64-apple-darwin on_macos "Hardware::CPU.intel?"
	formula_platform aarch64-linux-gnu on_linux "Hardware::CPU.arm?"
	formula_platform x86_64-linux-gnu on_linux "Hardware::CPU.intel?"
	cat <<'EOF'

  def install
    bin.install "bin/tick", "bin/tick-uplink", "bin/tickd"
    man.install Dir["share/man/*"] if File.directory?("share/man")
  end

  test do
    assert_match "next", shell_output("#{bin}/tick next -n 1 '0 3 * * *'")
  end
end
EOF
} > "$OUT/homebrew/tick.rb"

key_sha=$(shasum -a 256 "$OUT/tick-archive-keyring.gpg" | cut -d' ' -f1)
asc_sha=$(shasum -a 256 "$OUT/tick.asc" | cut -d' ' -f1)
sed -e "s|@BASE_URL@|$BASE_URL|g" -e "s|@VERSION@|$version|g" \
	-e "s|@KEYRING_SHA256@|$key_sha|g" -e "s|@ASC_SHA256@|$asc_sha|g" \
	-e "s|@APK_KEY_NAME@|$apk_name|g" -e "s|@APK_KEY_SHA256@|$apk_sha|g" \
	"$src/packaging/install.sh" > "$OUT/install.sh"
chmod 644 "$OUT/install.sh"

# The tickd web UI demo (recorded sample data), served at <site>/demo/.
[ -f "$src/docs/demo/index.html" ] && mkdir -p "$OUT/demo" && cp "$src/docs/demo/index.html" "$OUT/demo/"

# The containers above write as root (on Linux hosts the files then belong to root): give the
# site to the caller, readable by everyone, as a web server or `apt` (as _apt) reads it.
docker run --rm -v "$OUT:/site" debian:bookworm sh -c "chown -R $(id -u):$(id -g) /site && chmod -R a+rX,go-w /site"

leaked=$(find "$OUT" -type f \( -name '*.rsa' -o -name '*.key' -o -name 'private*' \))
if [[ -n $leaked ]]; then
	die "a private key is inside the site ($OUT); not publishing that"
fi

echo "release: tick $version site in $OUT for $BASE_URL"
(cd "$OUT" && find . -type f | sort | sed 's|^\./|  |')
