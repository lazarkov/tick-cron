# tick.spec: the tick agent for RHEL 9 / Rocky / Alma / Fedora. Built by scripts/build-rpm.sh
# from binaries it has already compiled (it passes tick_version, tick_bin, tick_src and,
# when man pages exist, tick_man). Not for building from a source tarball.
#
# RHEL differs from Debian in one way that matters here: cronie's /usr/bin/crontab is setuid
# root and writes /var/spool/cron (0700 root:root); there is no crontab group. tick refuses to
# run setuid, so /usr/bin/tick-crontab is installed without any set-id bit: root can use it
# (tick-crontab -u alice -e), other users keep cronie's crontab. See docs/install.md.
#
# PAM (tick_pam 1, the default build): tick runs user jobs through PAM, service "crond" when
# only that file exists, as cronie does. Without cronie there is no /etc/pam.d/crond and RHEL's
# /etc/pam.d/other denies everything, so every user job would be refused: the package ships
# cronie's stack (/etc/pam.d/crond of cronie-1.5.7-16.el9, byte for byte) in
# /usr/share/tick/pam.d/crond, and %post installs it only when neither /etc/pam.d/crond nor
# /etc/pam.d/cron exists. It is not a file of this package, so cronie installs over it
# without a conflict (identical content: no .rpmorig/.rpmnew).
#
# SELinux (tick_selinux 1, the default build): tick runs each job in the context cronie would
# give it, which the targeted policy defines only from cronie's domain, crond_t. Started from
# /usr/bin/tick (bin_t), systemd runs it in unconfined_service_t and every job would be refused
# while enforcing, so the package ships /usr/lib/tick/tick-crond, a copy of the binary, a policy
# module "tick" that labels it crond_exec_t (cronie's type; no rules), and a tick.service
# drop-in that starts it. /usr/bin/tick stays bin_t: confined users (user_t, staff_t) may not
# execute crond_exec_t, and must still be able to run tick exec/logs/status. %post installs the
# module (semodule, priority 200) and relabels the copy; erase removes the module.
%global debug_package %{nil}
%{!?tick_pam:%global tick_pam 0}
%{!?tick_selinux:%global tick_selinux 0}
%global __os_install_post %{nil}

Name:           tick
Version:        %{tick_version}
Release:        1%{?dist}
Summary:        Crontab-compatible cron with retries, timeouts, logs and alerts
License:        Apache-2.0
BuildRequires:  systemd-rpm-macros
%if %{tick_pam}
# libpam.so.0 itself is required automatically (pam), from the binary's dependencies.
BuildRequires:  pam-devel
Requires(post): coreutils
%endif
%if %{tick_selinux}
# libselinux.so.1 itself is required automatically, from the binary's dependencies.
BuildRequires:  libselinux-devel
BuildRequires:  selinux-policy-devel
Requires(post): policycoreutils
Requires(postun): policycoreutils
%endif
Requires(pre):  shadow-utils
%{?systemd_requires}

%description
tick reads your crontabs unchanged and adds what cron never had: retries,
timeouts, overlap locks, captured output in a local run journal, output
assertions, and "works in my shell but not in cron" diagnosis.

Three ways to adopt it: tick shadow observes cron's logs and reports missed
runs without running anything; tick exec wraps chosen jobs inside the existing
cron; tick run (tick.service) replaces the cron daemon. The units are installed
disabled and crond is never stopped by this package.

Includes tick-uplink, the helper that reports runs to a tickd control plane.

%prep
%build
%if %{tick_selinux}
mkdir -p selinux
cp %{tick_src}/packaging/selinux/tick.te %{tick_src}/packaging/selinux/tick.fc \
	%{tick_src}/packaging/selinux/tick.if selinux/
make -C selinux -f %{_datadir}/selinux/devel/Makefile tick.pp
%endif

%install
install -D -m 0755 %{tick_bin}/tick %{buildroot}%{_bindir}/tick
# tick-crontab is tick started under that name (argv[0]). Never set-id on RHEL, so a link.
ln -s tick %{buildroot}%{_bindir}/tick-crontab
# The helper lives off PATH, where tick as root looks for it (/usr/lib/tick/tick-uplink); the
# /usr/bin link is for tick run by other users, who look beside tick and then on PATH.
install -D -m 0755 %{tick_bin}/tick-uplink %{buildroot}%{_prefix}/lib/tick/tick-uplink
ln -s ../lib/tick/tick-uplink %{buildroot}%{_bindir}/tick-uplink
install -D -m 0644 -t %{buildroot}%{_unitdir} %{tick_src}/packaging/systemd/tick.service \
	%{tick_src}/packaging/systemd/tick-shadow.service %{tick_src}/packaging/systemd/tick-shadow.timer
# The units read /etc/default/tick on every distribution.
install -D -m 0644 %{tick_src}/packaging/systemd/tick.default %{buildroot}%{_sysconfdir}/default/tick
install -d -m 0700 %{buildroot}%{_sharedstatedir}/tick
install -d %{buildroot}%{_docdir}/tick
install -m 0644 %{tick_src}/README.md %{tick_src}/docs/install.md %{tick_src}/docs/migration.md \
	%{tick_src}/docs/rollback.md %{buildroot}%{_docdir}/tick/
%if %{tick_pam}
install -D -m 0644 %{tick_src}/packaging/rpm/pam.crond %{buildroot}%{_datadir}/tick/pam.d/crond
%endif
%if %{tick_selinux}
# A copy, not a link: a hard link shares the inode and so the label of /usr/bin/tick.
install -D -m 0755 %{tick_bin}/tick %{buildroot}%{_prefix}/lib/tick/tick-crond
install -D -m 0644 %{tick_src}/packaging/rpm/tick.service.selinux.conf \
	%{buildroot}%{_unitdir}/tick.service.d/selinux.conf
install -D -m 0644 selinux/tick.pp %{buildroot}%{_datadir}/selinux/packages/tick/tick.pp
%endif
install -D -m 0644 %{tick_src}/LICENSE %{buildroot}%{_defaultlicensedir}/tick/LICENSE
%if 0%{?tick_man:1}
for p in tick tick-crontab tick-uplink; do
	[ -f %{tick_man}/$p.1 ] && install -D -m 0644 %{tick_man}/$p.1 %{buildroot}%{_mandir}/man1/$p.1
done
%endif

%pre
# The unprivileged user tick (as root) runs the tick-uplink helper as: no login shell, no
# home directory. Kept on erase, like other system users (its uid may own files).
getent group tick-uplink >/dev/null || groupadd -r tick-uplink
getent passwd tick-uplink >/dev/null ||
	useradd -r -g tick-uplink -M -d /nonexistent -s /sbin/nologin -c "tick uplink helper" tick-uplink
exit 0

%post
# Without cronie nothing has created the user-crontab spool or /etc/cron.d; make them as
# cronie would. Existing ones are left exactly as they are, and both stay after erase: they
# hold the admin's and the users' crontabs.
[ -d /var/spool/cron ] || install -d -m 0700 -o root -g root /var/spool/cron
[ -d /etc/cron.d ] || install -d -m 0755 -o root -g root /etc/cron.d
%if %{tick_pam}
# Without cronie, cronie's PAM stack (see the top of this file). Only if no cron PAM service
# exists and tick never installed it before (an admin who deleted it keeps it deleted); the
# marker holds its checksum, so erase removes it only when unchanged and not cronie's.
if [ ! -e /etc/pam.d/crond ] && [ ! -e /etc/pam.d/cron ] && [ ! -e %{_sharedstatedir}/tick/pam.d-crond.sha256 ]; then
	install -m 0644 -o root -g root %{_datadir}/tick/pam.d/crond /etc/pam.d/crond
	sha256sum /etc/pam.d/crond | cut -d' ' -f1 >%{_sharedstatedir}/tick/pam.d-crond.sha256
fi
%endif
%if %{tick_selinux}
# The policy module labelling /usr/lib/tick/tick-crond crond_exec_t (see the top of this file).
# semodule also stores it when SELinux is disabled, so enabling SELinux later just works.
if semodule -X 200 -i %{_datadir}/selinux/packages/tick/tick.pp; then
	restorecon -F %{_prefix}/lib/tick/tick-crond || :
else
	echo "tick: could not install the SELinux module tick; tick.service will not run in crond_t" >&2
fi
%endif
# Applies the presets, which on RHEL leave unknown units disabled.
%systemd_post tick.service tick-shadow.timer

%preun
if [ "$1" -eq 0 ] && [ -d /run/systemd/system ] && systemctl is-active --quiet tick.service 2>/dev/null; then
	echo "tick: tick.service was running your crontabs and is being stopped." >&2
	echo "tick: no cron daemon is running now; to go back to cronie:" >&2
	echo "tick:   systemctl enable --now crond" >&2
fi
%systemd_preun tick.service tick-shadow.timer tick-shadow.service

%postun
%systemd_postun_with_restart tick.service tick-shadow.timer
%if %{tick_selinux}
if [ "$1" -eq 0 ]; then
	semodule -X 200 -r tick >/dev/null 2>&1 || :
fi
%endif
%if %{tick_pam}
# Erase: /etc/pam.d/crond, if %post installed it, it is unchanged, and cronie does not own it.
m=%{_sharedstatedir}/tick/pam.d-crond.sha256
if [ "$1" -eq 0 ] && [ -f "$m" ]; then
	if [ -f /etc/pam.d/crond ] && ! rpm -qf /etc/pam.d/crond >/dev/null 2>&1 &&
		[ "$(sha256sum /etc/pam.d/crond | cut -d' ' -f1)" = "$(cat "$m")" ]; then
		rm -f /etc/pam.d/crond
	fi
	rm -f "$m"
fi
%endif

%files
%license %{_defaultlicensedir}/tick/LICENSE
%doc %{_docdir}/tick
%{_bindir}/tick
%{_bindir}/tick-crontab
%{_bindir}/tick-uplink
%dir %{_prefix}/lib/tick
%{_prefix}/lib/tick/tick-uplink
%if %{tick_selinux}
%{_prefix}/lib/tick/tick-crond
%dir %{_unitdir}/tick.service.d
%{_unitdir}/tick.service.d/selinux.conf
%dir %{_datadir}/selinux/packages/tick
%{_datadir}/selinux/packages/tick/tick.pp
%endif
%if %{tick_pam}
%dir %{_datadir}/tick
%dir %{_datadir}/tick/pam.d
%{_datadir}/tick/pam.d/crond
%endif
%{_unitdir}/tick.service
%{_unitdir}/tick-shadow.service
%{_unitdir}/tick-shadow.timer
%config(noreplace) %{_sysconfdir}/default/tick
%dir %attr(0700,root,root) %{_sharedstatedir}/tick
%if 0%{?tick_man:1}
%{_mandir}/man1/tick*.1*
%endif

%changelog
* %{tick_date} %{tick_packager} - %{tick_version}-1
- Built from the tick workspace.
