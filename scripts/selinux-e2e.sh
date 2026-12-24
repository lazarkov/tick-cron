#!/usr/bin/env bash
# End-to-end check that tick runs cron jobs in the same SELinux contexts as cronie.
#
# Run as root on an SELinux host in enforcing mode (targeted policy): RHEL/Rocky/Alma 9 or
# Fedora, with cronie, policycoreutils-python-utils (semanage) and systemd. Nothing here works
# in a container: it needs a real policy, systemd and two cron daemons taking turns. A local VM
# is enough, e.g. on an Apple silicon Mac:
#
#   qemu-img create -f qcow2 -F qcow2 -b Rocky-9-GenericCloud-Base.latest.aarch64.qcow2 disk.qcow2 40G
#   qemu-system-aarch64 -M virt,highmem=on -accel hvf -cpu host -m 4096 -smp 4 \
#     -drive if=pflash,format=raw,readonly=on,file=$(brew --prefix qemu)/share/qemu/edk2-aarch64-code.fd \
#     -drive if=pflash,format=raw,file=vars.fd -drive if=virtio,format=qcow2,file=disk.qcow2 \
#     -drive if=virtio,format=raw,file=seed.iso \
#     -netdev user,id=n0,hostfwd=tcp:127.0.0.1:52685-:22 -device virtio-net-pci,netdev=n0 -nographic
#   (seed.iso: a cloud-init NoCloud seed with an SSH key, volume name "cidata")
#
# then in the VM, as root, with the source copied in:
#
#   dnf -y install gcc pam-devel libselinux-devel cronie policycoreutils-python-utils
#   cargo build --release -p tick-cli --features tick-cli/pam,tick-cli/selinux
#   scripts/selinux-e2e.sh                       # TICK_BIN=target/release/tick
#   scripts/selinux-e2e.sh --rpm                 # the installed RPM's tick.service instead
#
# What it does (about seven minutes: every phase waits for a minute boundary):
#
# 1. Users: alice (unconfined_u, the default mapping), bob (semanage login: user_u), carol
#    (staff_u), and root. Each gets a user crontab installed with cronie's crontab -u, and
#    /etc/cron.d/tick-e2e has one line for root and one for bob. Every job writes its user and
#    `id -Z` to /var/tmp/tick-e2e/out.
# 2. cronie runs one minute, then tick (in crond_t: started from a copy of TICK_BIN labelled
#    crond_exec_t, through systemd-run, or the RPM's tick.service) the same minute's jobs; the
#    contexts must be identical, job for job.
# 3. bob's crontab is relabelled tmp_t (chcon): enforcing, cronie skips it and tick refuses
#    bob's run with "not an entrypoint"; the other jobs run.
# 4. setenforce 0 with that label: both run bob's job anyway (no context set, as cronie) and
#    tick logs a warning.
#
# It restores what it changed (enforcing, labels, crontabs, the cron.d file, crond's state,
# the temporary file-context rule); the three users and their login mappings are kept.
set -euo pipefail

die() { echo "selinux-e2e: $*" >&2; exit 1; }
[[ $(id -u) == 0 ]] || die "run as root"
[[ $(getenforce) == Enforcing ]] || die "SELinux must be enforcing (getenforce: $(getenforce))"
command -v semanage >/dev/null || die "needs semanage (policycoreutils-python-utils)"
[[ -x /usr/sbin/crond ]] || die "needs cronie (/usr/sbin/crond) to compare with"

repo=$(cd "$(dirname "$0")/.." && pwd)
rpm=no
[[ ${1:-} == --rpm ]] && rpm=yes
out=/var/tmp/tick-e2e
work=/var/lib/tick-e2e
results=$out/results
unit=tick-e2e
crond_was=$(systemctl is-active crond || true)
tickd_was=$(systemctl is-active tick || true)
lib=/usr/local/lib/tick-e2e
journal=$work/journal.db

if [[ $rpm == yes ]]; then
	[[ -x /usr/lib/tick/tick-crond ]] || die "--rpm: /usr/lib/tick/tick-crond is not installed"
	tick=/usr/bin/tick
	journal=/var/lib/tick/journal.db
else
	tick=${TICK_BIN:-$repo/target/release/tick}
	[[ -x $tick ]] || die "no tick binary at $tick (set TICK_BIN)"
	ldd "$tick" | grep -q libselinux || die "$tick was built without the selinux feature"
fi

cleanup() {
	set +e
	setenforce 1
	systemctl stop "$unit" crond tick >/dev/null 2>&1
	systemctl reset-failed "$unit" >/dev/null 2>&1
	for u in root alice bob carol; do crontab -u "$u" -r >/dev/null 2>&1; done
	rm -f /etc/cron.d/tick-e2e
	if [[ $rpm == no ]]; then
		semanage fcontext -d "$lib/tick-crond" >/dev/null 2>&1
		rm -rf "$lib"
	fi
	[[ $crond_was == active ]] && systemctl start crond
	[[ $tickd_was == active ]] && systemctl start tick
}
trap cleanup EXIT

systemctl stop crond tick >/dev/null 2>&1 || true
for u in alice bob carol; do
	id "$u" >/dev/null 2>&1 || useradd -m "$u"
done
semanage login -l | grep -q '^bob ' || semanage login -a -s user_u bob
semanage login -l | grep -q '^carol ' || semanage login -a -s staff_u carol
mkdir -p "$out/out" "$results" "$work"
chmod 1777 "$out/out"
for u in root alice bob carol; do
	echo "* * * * * echo \"\$(id -un) \$(id -Z)\" > $out/out/user.\$(id -un)" | crontab -u "$u" -
done
cat >/etc/cron.d/tick-e2e <<EOF
* * * * * root echo "\$(id -un) \$(id -Z)" > $out/out/system.root
* * * * * bob echo "\$(id -un) \$(id -Z)" > $out/out/system.bob
EOF
chmod 0644 /etc/cron.d/tick-e2e
restorecon /etc/cron.d/tick-e2e /var/spool/cron/*

if [[ $rpm == no ]]; then
	# The daemon copy, labelled as the RPM's policy module labels /usr/lib/tick/tick-crond.
	install -D -m 0755 "$tick" "$lib/tick-crond"
	semanage fcontext -a -t crond_exec_t "$lib/tick-crond" 2>/dev/null ||
		semanage fcontext -m -t crond_exec_t "$lib/tick-crond"
	restorecon -F "$lib/tick-crond"
fi

# Waits for the next minute boundary with the daemon `$1` (cronie|tick) running, then files
# the jobs' outputs under $results/<phase>.
minute() {
	local who=$1 phase=$2
	rm -f "$out"/out/*
	sleep $(((60 - 10#$(date +%S) + 50) % 60))
	case $who in
	cronie) systemctl start crond ;;
	tick)
		rm -f "$journal" "$journal"-*
		if [[ $rpm == yes ]]; then
			systemctl start tick
		else
			systemd-run --quiet --unit="$unit" -p Type=simple -E TICK_JOURNAL="$journal" \
				"$lib/tick-crond" run --lock-dir "$work/locks"
		fi
		;;
	esac
	sleep 2
	local dom
	dom=$(ps -eo label,comm | awk -v c="$([[ $who == cronie ]] && echo crond || echo tick-crond)" '$2 == c || $2 == "tick" {print $1; exit}')
	echo "selinux-e2e: $phase: $who runs in $dom"
	sleep $((60 - 10#$(date +%S) + 6))
	if [[ $who == cronie ]]; then
		systemctl stop crond
		journalctl -u crond --since -90s --no-pager -o cat >"$results/$phase.log" 2>&1 || true
	else
		systemctl stop "$([[ $rpm == yes ]] && echo tick || echo "$unit")"
		journalctl -u "$([[ $rpm == yes ]] && echo tick || echo "$unit")" --since -90s --no-pager \
			-o cat >"$results/$phase.log" 2>&1 || true
		TICK_JOURNAL=$journal "$tick" logs >>"$results/$phase.log" 2>&1 || true
		systemctl reset-failed "$unit" >/dev/null 2>&1 || true
	fi
	mkdir -p "$results/$phase"
	rm -f "$results/$phase"/*
	cp "$out"/out/* "$results/$phase/" 2>/dev/null || true
}

ctx() { cat "$results/$1/$2" 2>/dev/null | cut -d' ' -f2 || true; }
fail=0
check() { # check <description> <condition...>
	local what=$1
	shift
	if "$@"; then echo "ok    $what"; else echo "FAIL  $what"; fail=1; fi
}

minute cronie cronie
minute tick tick
echo
printf '%-14s %-56s %s\n' job cronie tick
for j in user.root user.alice user.bob user.carol system.root system.bob; do
	c=$(ctx cronie "$j") t=$(ctx tick "$j")
	printf '%-14s %-56s %s\n' "$j" "${c:-(did not run)}" "${t:-(did not run)}"
	check "$j: same context" test -n "$c" -a "$c" == "$t"
done

echo
echo "selinux-e2e: bob's crontab relabelled tmp_t (enforcing)"
chcon -t tmp_t /var/spool/cron/bob
minute cronie cronie-badlabel
minute tick tick-badlabel
check "cronie skips bob's crontab" test ! -e "$results/cronie-badlabel/user.bob"
check "cronie runs the others" test -e "$results/cronie-badlabel/user.alice"
check "tick refuses bob's run" test ! -e "$results/tick-badlabel/user.bob"
check "tick says why" grep -q "not an entrypoint" "$results/tick-badlabel.log"
check "tick runs the others" test -e "$results/tick-badlabel/user.alice"
grep -m1 "Unauthorized SELinux context" "$results/cronie-badlabel.log" | sed 's/^/  cronie: /' || true
grep -m1 "not an entrypoint" "$results/tick-badlabel.log" | sed 's/^/  tick:   /' || true

echo
echo "selinux-e2e: the same, permissive (setenforce 0)"
setenforce 0
minute cronie cronie-permissive
minute tick tick-permissive
setenforce 1
check "cronie runs bob's job" test -e "$results/cronie-permissive/user.bob"
check "tick runs bob's job" test -e "$results/tick-permissive/user.bob"
check "same context" test "$(ctx cronie-permissive user.bob)" == "$(ctx tick-permissive user.bob)"
check "tick logs a warning" grep -q "permissive: running it anyway" "$results/tick-permissive.log"
echo "  bob's job, permissive: cronie $(ctx cronie-permissive user.bob), tick $(ctx tick-permissive user.bob)"
restorecon /var/spool/cron/bob

echo
[[ $fail == 0 ]] && echo "selinux-e2e: PASS (logs in $results)" || echo "selinux-e2e: FAIL (logs in $results)"
exit $fail
