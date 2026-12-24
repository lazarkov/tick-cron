# tickd.spec: the Tick control plane for RHEL 9 / Rocky / Alma / Fedora. Built by
# scripts/build-rpm.sh from an already compiled binary (tick_version, tick_bin, tick_src).
%global debug_package %{nil}
%global __os_install_post %{nil}

Name:           tickd
Version:        %{tick_version}
Release:        1%{?dist}
Summary:        Control plane for Tick agents: alerts on failed, missed and late cron jobs
License:        Apache-2.0
BuildRequires:  systemd-rpm-macros
%{?systemd_requires}

%description
tickd ingests runs and heartbeats from tick agents, knows every job's expected
schedule, and alerts (generic webhook, Slack) on failed, missed and too-long
runs. It keeps run history and an audit log in SQLite (bundled).

tickd.service runs it as a dynamic user with a strict sandbox; it is installed
disabled.

%prep
%build

%install
install -D -m 0755 %{tick_bin}/tickd %{buildroot}%{_bindir}/tickd
install -D -m 0644 %{tick_src}/packaging/systemd/tickd.service %{buildroot}%{_unitdir}/tickd.service
# Mode 0600: it holds TICKD_ADMIN_TOKEN.
install -D -m 0600 %{tick_src}/packaging/systemd/tickd.default %{buildroot}%{_sysconfdir}/default/tickd
install -D -m 0644 %{tick_src}/docs/install.md %{buildroot}%{_docdir}/tickd/install.md
install -D -m 0644 %{tick_src}/LICENSE %{buildroot}%{_defaultlicensedir}/tickd/LICENSE
%if 0%{?tick_man:1}
[ -f %{tick_man}/tickd.8 ] && install -D -m 0644 %{tick_man}/tickd.8 %{buildroot}%{_mandir}/man8/tickd.8
%endif

%post
%systemd_post tickd.service

%preun
%systemd_preun tickd.service

%postun
%systemd_postun_with_restart tickd.service

%files
%license %{_defaultlicensedir}/tickd/LICENSE
%doc %{_docdir}/tickd
%{_bindir}/tickd
%{_unitdir}/tickd.service
%config(noreplace) %attr(0600,root,root) %{_sysconfdir}/default/tickd
%if 0%{?tick_man:1}
%{_mandir}/man8/tickd.8*
%endif

%changelog
* %{tick_date} %{tick_packager} - %{tick_version}-1
- Built from the Tick workspace.
