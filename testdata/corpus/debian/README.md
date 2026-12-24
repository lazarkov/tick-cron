# Debian bookworm cron corpus

Real cron files shipped by Debian 12 (bookworm) packages, collected on 2026-12-24 from the
`debian:bookworm` Docker image's default mirror (bookworm, bookworm-updates,
bookworm-security; main). Packages were found with `apt-file search -x
'^/etc/cron\.(d/|hourly/|daily/|weekly/|monthly/|crontab$)'`, fetched with `apt-get
download` and unpacked with `dpkg-deb -x`; only the cron files were kept, unmodified.

Layout: `<package>/<file>` is `/etc/cron.d/<file>` (a system crontab with a user
column); `<package>/crontab` is `/etc/crontab` (from cron-daemon-common);
`<package>/cron.{hourly,daily,weekly,monthly}/<name>` are run-parts scripts (shell, not
crontabs). Every cron.d file of every bookworm package that ships one is included (92
files from 91 packages), plus cron-daemon-common's `.placeholder` dotfile in
/etc/cron.d (which cron ignores), /etc/crontab, and 37 run-parts scripts (some from 18
further common packages).

Checked by `crates/tick-crontab/tests/debian_corpus.rs`.

The files are covered by their packages' licenses (see /usr/share/doc/<package>/copyright
in each package).

| package | version | files |
|---------|---------|-------|
| acct | 6.6.4-5+b1 | cron.daily/acct cron.monthly/acct |
| amavisd-new | 1:2.13.0-3+deb12u1 | amavisd-new |
| anacron | 2.3-36 | anacron cron.daily/0anacron cron.monthly/0anacron cron.weekly/0anacron |
| apache2 | 2.4.72-1~deb12u1 | cron.daily/apache2 |
| apt-cacher | 1.7.29 | apt-cacher |
| apt-listbugs | 0.1.40 | cron.daily/apt-listbugs |
| apt-mirror | 0.5.4-2 | apt-mirror |
| apt-show-versions | 0.22.13+nmu1 | cron.daily/apt-show-versions |
| apt | 2.6.2 | cron.daily/apt-compat |
| aptitude | 0.8.13-5 | cron.daily/aptitude |
| atop | 2.8.1-1+deb12u1 | atop |
| awstats | 7.8-3+deb12u2 | awstats |
| backupninja | 1.2.2-1 | backupninja |
| barman | 3.4.0-1 | barman |
| battery-stats | 0.5.6-2+b2 | battery-stats |
| boxbackup-client | 0.13~~git20221201.g166b3fa-1 | boxbackup-client |
| buildd | 0.85.0 | buildd |
| burp | 3.1.4-1 | burp |
| cacti | 1.2.24+ds1-1+deb12u5 | cacti |
| cedar-backup3 | 3.7.4-1 | cedar-backup3 |
| certbot | 2.1.0-4 | certbot |
| checksecurity | 2.0.16+nmu3 | cron.daily/checksecurity cron.weekly/checksecurity |
| chkrootkit | 0.57-2+b9 | cron.daily/chkrootkit |
| clamav-unofficial-sigs | 3.7.2-2.1 | clamav-unofficial-sigs |
| cricket | 1.0.5-22 | cricket cron.daily/cricket |
| cron-apt | 0.13.0.1 | cron-apt |
| cron-daemon-common | 3.0pl1-162 | .placeholder crontab |
| csync2 | 2.0-42-g83b3644-2 | csync2 |
| debarchiver | 0.11.7 | debarchiver |
| debian-edu-config | 2.12.46~deb12u1 | cron.daily/debian-edu-config cron.hourly/debian-edu-config debian-edu-config |
| debsums | 3.0.2.1 | cron.daily/debsums cron.monthly/debsums cron.weekly/debsums |
| desktop-autoloader | 0.0.4-2 | desktop-autoloader |
| dirvish | 1.2.1-2.1 | dirvish |
| dkim-rotate | 0.4 | dkim-rotate |
| dlocate | 1.12 | cron.daily/dlocate |
| dma | 0.13-1+b1 | dma |
| dokuwiki | 0.0.20220731.a-2 | cron.daily/dokuwiki |
| dphys-config | 20130301~current-6 | dphys-config |
| dpkg | 1.21.23 | cron.daily/dpkg |
| e2fsprogs | 1.47.0-2+b2 | e2scrub_all |
| emboss-explorer | 2.2.0-11 | emboss-explorer |
| etckeeper | 1.18.20-1 | cron.daily/etckeeper |
| exim4-base | 4.96-15+deb12u12 | cron.daily/exim4-base |
| fcheck | 2.7.59-25 | fcheck |
| fetch-crl | 3.0.22-2 | fetch-crl |
| filetraq | 0.3+nmu1 | filetraq |
| fwanalog | 0.6.9-10 | fwanalog |
| ganeti | 3.0.2-3 | ganeti |
| gsm-utils | 1.10+20120414.gita5e5ae9a-2+b1 | gsm-utils |
| gup | 0.5.17 | gup |
| hearse | 1.5+debian1-2 | cron.daily/hearse hearse |
| homer-api | 5.0.6+dfsg2-3.2 | homer |
| ikiwiki-hosting-web | 0.20220716-2+deb12u1 | cron.daily/ikiwiki-hosting-web ikiwiki-hosting-web |
| inn | 1:1.7.2q-47 | inn |
| inn2 | 2.7.1-1+deb12u1 | inn2 |
| iog | 1.03-6 | iog |
| john | 1.9.0-2 | john |
| ldap-git-backup | 1.0.8-1.1 | ldap-git-backup |
| ldap2zone | 0.2-12+b1 | ldap2zone |
| leafnode | 1.12.0-2 | cron.daily/leafnode leafnode |
| liblemonldap-ng-handler-perl | 2.16.1+ds-deb12u11 | liblemonldap-ng-handler-perl |
| liblemonldap-ng-portal-perl | 2.16.1+ds-deb12u11 | liblemonldap-ng-portal-perl |
| lightsquid | 1.8-7 | lightsquid |
| lockout | 0.2.3-7 | lockout |
| logcheck | 1.4.2+deb12u1 | logcheck |
| logrotate | 3.21.0-1 | cron.daily/logrotate |
| lyskom-server | 2.1.2-16+b2 | lyskom-server |
| mailman3-web | 0+20200530-2.1 | mailman3-web |
| mailman3 | 3.3.8-2~deb12u2 | mailman3 |
| man-db | 2.11.2-2 | cron.daily/man-db cron.weekly/man-db |
| mdadm | 4.2-5 | cron.daily/mdadm mdadm |
| mlmmj | 1.3.0-4 | mlmmj |
| mtpolicyd | 2.05-1.1 | mtpolicyd |
| munin-node | 2.0.73-1 | munin-node |
| munin | 2.0.73-1 | munin |
| mythtv-status | 1.0.1-6.1 | cron.daily/mythtv-status mythtv-status |
| nordugrid-arc-nordugridmap | 6.17.0-3 | nordugridmap |
| ntpsec-ntpviz | 1.2.2+dfsg1-1+deb12u1 | ntpsec-ntpviz |
| ntpsec | 1.2.2+dfsg1-1+deb12u1 | ntpsec |
| oar-server | 2.5.9-1+deb12u1 | oar-server |
| obs-server | 2.9.4-9 | cleanup_scm_cache |
| open-infrastructure-storage-tools | 20190301-lts1-5 | ceph-info cephfs-snap |
| openssh-known-hosts | 0.6.2-1.1 | openssh-known-hosts |
| painintheapt | 0.20220226-2 | painintheapt |
| php-common | 2:93 | php |
| planetfilter | 0.10.0-3 | planetfilter |
| plocate | 1.1.18-1 | cron.daily/plocate |
| pnopaste | 1.8-3 | pnopaste |
| popularity-contest | 1.76 | cron.daily/popularity-contest |
| rancid | 3.13-2+b1 | rancid |
| recap | 2.1.0-1 | recap |
| roundcube-core | 1.6.5+dfsg-1+deb12u14 | roundcube-core |
| routino-www | 3.3.3-2 | routino-www |
| rsnapshot | 1.4.5-1 | rsnapshot |
| sa-exim | 4.2.1-20+b1 | greylistclean |
| sanoid | 2.1.0-1.1 | sanoid |
| sbws | 1.5.2-1.1 | sbws |
| shutdown-at-night | 0.24 | shutdown-at-night |
| sogo | 5.8.0-2+deb12u4 | cron.daily/sogo sogo |
| sphinxsearch | 2.2.11-8+b1 | sphinxsearch |
| sqwebmail | 6.0.5+1.0.16-3+b6 | sqwebmail |
| sreview-detect | 0.9.0-1 | sreview-detect |
| swift-drive-audit | 2.30.1-0+deb12u3 | swift-drive-audit |
| swift-object | 2.30.1-0+deb12u3 | swift-object |
| sysstat | 12.6.1-1 | cron.daily/sysstat sysstat |
| systraq | 20201231-1 | systraq |
| tiger | 1:3.2.4~rc1-3.2 | tiger |
| tua | 4.3-14 | tua |
| tuptime | 5.2.2 | tuptime |
| uucp | 1.07-27+b2 | cron.daily/uucp uucp |
