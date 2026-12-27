# Installing tick

tick ships as three binaries:

| binary        | what it is                                                                 |
|---------------|-----------------------------------------------------------------------------|
| `tick`        | the agent: `tick run` (the cron daemon), `tick exec`, `tick shadow`, `tick validate`, `tick next`, `tick status`, `tick logs`, `tick doctor` |
| `tick-uplink` | the helper `tick` starts only when it reports to a control plane (`--server` / `TICK_SERVER`); `tick` looks at `$TICK_UPLINK_BIN`, then next to itself, then (as root) `/usr/lib/tick/tick-uplink`, (as any other user) `PATH` |
| `tickd`       | the control plane server (optional)                                         |

Installing any of them changes nothing about cron. Which cron jobs tick sees, runs or only
watches is decided later, step by step: see [migration.md](migration.md).

## Publishing a release

`scripts/release.sh` turns the built packages into one static site: a signed apt repository
(amd64, arm64), a signed dnf repository (x86_64, aarch64; packages and metadata signed),
a signed apk repository for Alpine (x86_64, aarch64; with an `APK_KEY`), release tarballs
for Linux (glibc, and static musl) and macOS with a signed `SHA256SUMS`, a Homebrew formula,
and `install.sh`. Any static host serves it unchanged (object storage behind a CDN, nginx,
GitHub Pages); nothing in it runs on the server.

```
scripts/build-deb.sh && DEB_ARCH=amd64 scripts/build-deb.sh
scripts/build-rpm.sh && RPM_ARCH=x86_64 scripts/build-rpm.sh
scripts/build-musl.sh            # static tarball of this machine's architecture (optional)
BASE_URL=https://pkg.example.com/tick GPG_KEY=/secure/tick-signing.asc \
  APK_KEY=/secure/tick.rsa scripts/release.sh
# upload target/site/ to that URL, e.g. rclone sync target/site/ remote:bucket/tick
```

The signing key is an RSA key kept offline; its public half is `tick.asc` on the site, and
`install.sh` carries the key's SHA-256, so a host that serves another key cannot get a new
install to trust it. Keep the key: every later release must be signed with the same one, or
existing installs refuse the repository. Alpine's apk does not use OpenPGP, so the apk
repository has its own RSA key (`openssl genrsa -out tick.rsa 4096`), published as
`apk/tick.rsa.pub`; the same rule applies to it. `TEST_KEY=1` signs with a throwaway key for local
tests (`BASE_URL=file:///site`, then mount the site at `/site` in a container).

Users then install with `curl -fsSL https://pkg.example.com/tick/install.sh | sh`, or by hand:

```
# Debian 12+, Ubuntu 22.04+
curl -fsSLo /usr/share/keyrings/tick-archive-keyring.gpg https://pkg.example.com/tick/tick-archive-keyring.gpg
echo "deb [signed-by=/usr/share/keyrings/tick-archive-keyring.gpg] https://pkg.example.com/tick/apt stable main" \
  > /etc/apt/sources.list.d/tick.list
apt update && apt install tick
# RHEL, Rocky, Alma 9+, Fedora
curl -fsSLo /etc/yum.repos.d/tick.repo https://pkg.example.com/tick/rpm/tick.repo && dnf install tick
# Alpine
wget -O /etc/apk/keys/tick.rsa.pub https://pkg.example.com/tick/apk/tick.rsa.pub
echo https://pkg.example.com/tick/apk >> /etc/apk/repositories && apk update && apk add tick
```

The installer picks apt, dnf or apk from `/etc/os-release` and otherwise installs the
tarball's binaries in `/usr/local/bin`: the glibc build on glibc 2.34 or newer, the static
musl build on any other Linux, or the macOS build. It starts nothing and changes
nothing about cron. For Homebrew, put `homebrew/tick.rb` in a tap repository
(`homebrew-tick/Formula/tick.rb`).

## Debian and Ubuntu packages

Two packages, built by `scripts/build-deb.sh`:

| package | contents |
|---------|----------|
| `tick`  | `/usr/bin/tick`, `/usr/bin/tick-crontab`, `/usr/lib/tick/tick-uplink` (and a `/usr/bin/tick-uplink` link to it); `tick.service`, `tick-shadow.service`, `tick-shadow.timer` (all **disabled**); `/etc/default/tick` (conffile); `/usr/share/tick/pam.d/cron` (Debian cron's PAM stack, see [PAM](#pam)); man pages `tick(1)`, `tick-crontab(1)`, `tick-uplink(1)`; these docs under `/usr/share/doc/tick/` |
| `tickd` | `/usr/bin/tickd`; `tickd.service` (**disabled**); `/etc/default/tickd` (conffile, mode 0600); `tickd(8)` |

### Build

Needs only Docker. The binaries are compiled in `rust:1-bookworm`, so they run on Debian 12
(bookworm), Ubuntu 22.04 and anything newer with glibc 2.34 or later (the packages' `Depends`
say `libc6 (>= 2.34)`; `tick` also depends on `libpam0g`, see [PAM](#pam)); the architecture is
the Docker engine's unless `DEB_ARCH` names another one.

```
scripts/build-deb.sh                          # -> target/dist/tick_<ver>_<arch>.deb, tickd_<ver>_<arch>.deb
OUT=/tmp/dist scripts/build-deb.sh            # somewhere else
DEB_ARCH=amd64 scripts/build-deb.sh           # amd64 from an arm64 machine (or DEB_ARCH=arm64 from amd64)
DEB_PLATFORM=linux/amd64 scripts/build-deb.sh # the same under full emulation (much slower)
TICK_FEATURES= scripts/build-deb.sh           # without PAM (see below)
```

`TICK_FEATURES` lists the `tick-cli` cargo features `/usr/bin/tick` is built with, comma or
space separated; the default is `pam`, and the build installs `libpam0g-dev` (with `DEB_ARCH`,
`libpam0g-dev:<arch>`) in the container for it. `TICK_FEATURES=` (empty) builds without PAM:
the package then has no `libpam0g` dependency and ships no PAM file. `build-rpm.sh` takes the
same variable.

`DEB_ARCH` cross-compiles in the native container with Debian's cross toolchain
(`gcc-x86-64-linux-gnu`, `libc6-dev-amd64-cross`, from apt on every build). The build also runs
the foreign binaries once (the crontab-mode probe and the man pages), through the Docker
engine's binfmt emulation; Docker Desktop has it, on a Linux host install `qemu-user-static`
(or `docker run --privileged --rm tonistiigi/binfmt --install all`).

The version is the workspace version in `Cargo.toml`. `TARGET_DIR` (cargo's target directory)
and `CARGO_REGISTRY` (crate cache) can point at host directories so rebuilds are incremental;
the script header lists every variable.

### Install

```
sudo apt install ./tick_0.1.0_amd64.deb        # or: sudo dpkg -i tick_0.1.0_amd64.deb
sudo apt install ./tickd_0.1.0_amd64.deb       # only on the control-plane host
```

What the `tick` package does on install:

- creates the system user and group `tick-uplink` (no login shell, home `/nonexistent`, no
  home directory) if missing: `tick` running as root starts the `tick-uplink` helper as that
  user. It is kept on remove and purge, like other system users;
- creates the group `crontab` if it does not exist (Debian's `cron` package creates the same
  group; they share it);
- creates `/var/spool/cron/crontabs` with Debian's permissions (`1730 root:crontab`) **only if
  it is missing**; an existing spool, and every crontab in it, is left exactly as it is;
- creates `/var/lib/tick` (mode 0700): the journals of `tick.service` (`journal.db`) and
  `tick-shadow.service` (`shadow.db`);
- sets `/usr/bin/tick-crontab` group `crontab`, and setgid when the packaged build implements
  `crontab(1)` (the build prints `tick-crontab setgid: yes|no`). `dpkg-statoverride` entries for
  that path are respected;
- runs `systemctl daemon-reload`, and on upgrade restarts `tick.service` /
  `tick-shadow.timer` only if they were already running.

It never stops, disables or reconfigures cron, and enables no unit. Removing the package
(`apt remove tick`) stops and disables tick's units; `apt purge tick` also deletes
`/var/lib/tick`. Neither touches crontabs, the spool or the `crontab` group.

The package works with or without the `cron` package installed. Without cron, nothing runs
your crontabs until you enable `tick.service`.

#### PAM

The packaged `tick` is built with PAM, as Debian's `cron` is: `tick run` runs every job of
another user (user crontabs, the user column of system crontabs) through the PAM service
`cron` (`crond` where only `/etc/pam.d/crond` exists): `pam_acct_mgmt` (an account the stack
refuses, e.g. by `pam_access`, does not run, and the run is journaled as failed with PAM's
message; expired accounts are already refused by tick's own `/etc/shadow` check, with or
without PAM), credentials, and a session around the job, so `pam_loginuid` sets the job's
loginuid, `pam_limits` applies `/etc/security/limits.conf`, and `pam_env` the environment.
Jobs that run as tick's own user (root's, under `tick.service`) do not switch users and do not
go through PAM. The Debian package is built without SELinux support (see
[SELinux on RHEL](#selinux-on-rhel) for what the `selinux` feature does).

With the `cron` package installed, its `/etc/pam.d/cron` is used and never touched. Without
it there is no `/etc/pam.d/cron`, and jobs would get PAM's `other` stack (no loginuid, no
limits). So the package ships Debian bookworm cron's file, byte for byte
(`/usr/share/tick/pam.d/cron`, from `cron_3.0pl1-162`), and on install:

- copies it to `/etc/pam.d/cron` **only if that file does not exist** (and tick has not
  installed it before: an admin who deletes it keeps it deleted across upgrades). It is not a
  conffile of `tick`, so there is no file conflict with `cron`: installing `cron` later takes
  the identical file over silently (no conffile prompt), and from then on it is `cron`'s;
- records its checksum in `/var/lib/tick/pam.d-cron.sha256`.

`apt remove tick` leaves `/etc/pam.d/cron`. `apt purge tick` deletes it only if tick installed
it, it is unchanged, and no package (cron) owns it; an edited copy stays. A reinstall after a
purge installs it again if it is missing.

#### tick-crontab

`/usr/bin/tick-crontab` is a copy of `tick` that acts as `crontab(1)` when started under that
name (`tick-crontab -l`, `-e`, `-r`, `-u user`). It is a separate file, not a link, because the
setgid bit must not apply to `/usr/bin/tick`. It is built as a PIE and without
`TICK_FEATURES` (so without PAM): it only edits crontabs and never runs a job, and libpam has no
business in the one set-id executable. It does not replace `/usr/bin/crontab`; if cron
is uninstalled and you want the usual name:

```
sudo ln -s /usr/bin/tick-crontab /usr/local/bin/crontab
```

### Turn it on

Nothing runs until you choose a mode (details in [migration.md](migration.md)):

```
sudo systemctl enable --now tick-shadow.timer                      # observe cron (zero risk)
sudo systemctl disable --now cron && sudo systemctl enable --now tick   # replace cron
```

`tick.service` has `Conflicts=cron.service`, so starting one stops the other; disable cron as
well, or both are wanted again at the next boot.

Settings live in `/etc/default/tick` (journal path, `TICK_SERVER`, `TICK_TOKEN_FILE`,
`TICK_HOST`, extra `tick run` arguments in `TICK_ARGS`). `tick.service` keeps its journal at
`/var/lib/tick/journal.db` (`tick-shadow.service`: `shadow.db`); point the CLI at it when you
look:

```
sudo tick status --journal /var/lib/tick/journal.db
sudo tick logs --journal /var/lib/tick/journal.db --failed
# or: export TICK_JOURNAL=/var/lib/tick/journal.db in root's shell
```

### The unit files

`tick.service` runs `tick run` as root, like crond. It is intentionally **not** sandboxed:
jobs run as their crontab's owner (tick switches with setgroups/setgid/setuid), use setuid
programs (`sudo`, `ping`), write anywhere their owner can, share `/tmp`, and write
`/proc/sys`. The unit file lists the directives left out and the job each one would break.
What it does set: `KillMode=mixed` (on stop, tick lets running jobs finish for up to 30 s,
then ends their process groups), `IgnoreSIGPIPE=no` (pipes in jobs behave as under cron),
`StateDirectory=tick`, `Restart=on-failure`.

`tick-shadow.service` (hourly via `tick-shadow.timer`) only reads crontabs and logs, so it is
locked down: read-only file system except `/var/lib/tick`, no new privileges, a system-call
filter, and `CAP_DAC_READ_SEARCH` as its only capability.

`tickd.service` runs as a `DynamicUser` with `StateDirectory=tickd`
(`/var/lib/tickd/tickd.db`, physically `/var/lib/private/tickd`), `ProtectSystem=strict`,
`NoNewPrivileges`, no capabilities, a system-call filter, and listens on `127.0.0.1:8080` by
default.

## RHEL, Rocky, Alma and Fedora packages

Two packages, built by `scripts/build-rpm.sh` in a `rockylinux:9` container (Rust from rustup,
cached in the Docker volume `tick-rpm-rust`), so they run on RHEL 9 and its rebuilds, Fedora,
and anything newer with glibc 2.34 or later:

```
scripts/build-rpm.sh                          # -> target/dist/tick-<ver>-1.el9.<arch>.rpm, tickd-...
OUT=/tmp/dist scripts/build-rpm.sh
RPM_ARCH=x86_64 scripts/build-rpm.sh          # x86_64 from an aarch64 machine (or RPM_ARCH=aarch64 from x86_64)
RPM_PLATFORM=linux/amd64 scripts/build-rpm.sh # x86_64 under full emulation (much slower)
```

`RPM_ARCH` cross-compiles in the native container. Rocky has no cross gcc with a foreign
glibc, so the build uses the distribution's `clang` and `lld` against a sysroot of the target
architecture's own Rocky 9 packages (`glibc`, `glibc-devel`, `kernel-headers`, `libxcrypt`,
`libgcc`, gcc's runtime objects, with PAM `pam`/`pam-devel`, with SELinux `libselinux`,
`libselinux-devel` and `pcre2`), fetched with
`dnf download --forcearch` and unpacked with `rpm2cpio`, never installed. The binaries link
against the same glibc 2.34 as a native build, and `rpmbuild --target` labels the packages.
Unlike `DEB_ARCH`, nothing foreign is run, so no binfmt emulation is needed. An x86_64 build
from an arm64 Mac (`-j4`, warm rustup volume, cold cargo target) takes about three minutes,
sysroot download included.

| package | contents |
|---------|----------|
| `tick`  | `/usr/bin/tick`, `/usr/bin/tick-crontab` (a link to `tick`), `/usr/lib/tick/tick-uplink` (and a `/usr/bin/tick-uplink` link); `tick.service`, `tick-shadow.service`, `tick-shadow.timer` (all **disabled**); `/etc/default/tick` (`%config(noreplace)`); `/var/lib/tick` (0700); `/usr/share/tick/pam.d/crond` (cronie's PAM stack, see below); with SELinux (the default build) `/usr/lib/tick/tick-crond` (a copy of `tick` for `tick.service`), the drop-in `tick.service.d/selinux.conf` that starts it, and the policy module `/usr/share/selinux/packages/tick/tick.pp` (see below); docs under `/usr/share/doc/tick/` |
| `tickd` | `/usr/bin/tickd`; `tickd.service` (**disabled**); `/etc/default/tickd` (`%config(noreplace)`, mode 0600) |

```
sudo dnf install ./tick-0.1.0-1.el9.x86_64.rpm
sudo dnf install ./tickd-0.1.0-1.el9.x86_64.rpm   # only on the control-plane host
```

The configuration stays in `/etc/default/tick` (not `/etc/sysconfig`): the unit files are the
same on every distribution. The package conflicts with nothing and requires nothing beyond
glibc, `pam` (`libpam.so.0`), `libselinux` and `policycoreutils` (`semodule`, `restorecon`),
`shadow-utils` (to create the user) and systemd; it works with or without `cronie`.
On install it:

- creates the system user and group `tick-uplink` (`/sbin/nologin`, home `/nonexistent`, not
  created), as on Debian;
- creates `/var/spool/cron` (0700 root:root) and `/etc/cron.d` (0755), cronie's layout, **only
  if they are missing**, i.e. when cronie is not installed; they are left behind on erase,
  with every crontab in them;
- installs cronie's PAM stack as `/etc/pam.d/crond` **only if neither `/etc/pam.d/crond` nor
  `/etc/pam.d/cron` exists** (see below);
- installs the SELinux policy module `tick` (`semodule -X 200 -i`; it only labels
  `/usr/lib/tick/tick-crond` `crond_exec_t`) and relabels that file (see below);
- runs `%systemd_post`, which applies the presets: RHEL's leave the units disabled.

#### PAM on RHEL

Built with PAM like cronie (`BuildRequires: pam-devel`; `TICK_FEATURES=` builds without):
jobs of other users go through the PAM service `crond` (cronie's name; `cron` if that file
exists instead), with the account check (`pam_access`, expiry), `pam_loginuid`, and
`system-auth`'s session (`pam_limits`). Without cronie there is no `/etc/pam.d/crond`, and
RHEL's `/etc/pam.d/other` denies everything, so every user job would be refused. The package
therefore ships cronie's `/etc/pam.d/crond` byte for byte (from `cronie-1.5.7-16.el9`) as
`/usr/share/tick/pam.d/crond`, and `%post` copies it into place when no cron PAM service
exists (once: an admin who deletes it keeps it deleted), recording its checksum in
`/var/lib/tick/pam.d-crond.sha256`. It is not a file of the package: installing cronie later
installs over it without a conflict or `.rpmnew`/`.rpmorig` (the content is identical), and it
is cronie's from then on. `rpm -e tick` removes it only if tick installed it, it is unchanged
and cronie does not own it. With cronie installed, its file is used and never touched.

`rpm -e tick` stops and disables the units; `/var/lib/tick` is removed only if it is empty
(RPM never deletes files it did not install: `rm -rf /var/lib/tick` to drop the journals).
`rpm -e tickd` likewise leaves the database in `/var/lib/private/tickd`.

The RHEL layout, which `tick run` reads as root like crond does: `/etc/crontab`,
`/etc/cron.d/*`, and user crontabs in `/var/spool/cron/<user>` (mode 0600, owned by root, as
cronie's setuid `crontab` writes them, or by that user: tick skips a user crontab with another
owner or any group or other permission bit, and a system crontab not owned by root or writable
by group or others). Replace mode is
`crond` instead of `cron`:

```
sudo tick validate /etc/crontab /etc/cron.d/* /var/spool/cron/*
sudo systemctl disable --now crond && sudo systemctl enable --now tick
# back: sudo systemctl disable --now tick && sudo systemctl enable --now crond
```

### crontab on RHEL

cronie's `/usr/bin/crontab` is **setuid root** (there is no `crontab` group on RHEL; the spool
is 0700 root). tick refuses to run setuid, so the RPM installs `/usr/bin/tick-crontab` with no
set-id bit at all. As a result:

- **root** can use it for any user: `sudo tick-crontab -u alice -e`, `-l`, `-r`;
- **other users keep cronie's `crontab`**: leave `cronie` installed (you can still disable
  `crond` and run `tick.service`; the two agree on the file format and location), or have
  root install their crontabs. Without cronie, a non-root `tick-crontab` cannot write
  `/var/spool/cron` and says so.

Do not `chmod u+s` `tick-crontab`: tick refuses to start setuid.

#### SELinux on RHEL

The RPM is built with the `selinux` feature (`TICK_FEATURES=pam,selinux`, the default;
`BuildRequires: libselinux-devel selinux-policy-devel`). With SELinux enabled, `tick run` (as
root) gives every job the context cronie gives it, computed the way cronie's `security.c`
does:

| crontab | job context (targeted policy, from `crond_t`) |
|---------|------------------------------------------------|
| user crontab of root or an unconfined user (`__default__` mapping) | `unconfined_u:unconfined_r:unconfined_t:s0-s0:c0.c1023` |
| user crontab of a user mapped to `user_u` (`semanage login -a -s user_u bob`) | `user_u:user_r:user_t:s0` |
| user crontab of a user mapped to `staff_u` | `staff_u:staff_r:staff_t:s0-s0:c0.c1023` |
| `/etc/crontab`, `/etc/cron.d/*`, whatever the user column | `system_u:system_r:system_cronjob_t:s0-s0:c0.c1023` |

That is: a user crontab gets its owner's SELinux user and level (`getseuserbyname`) and that
user's default context (`get_default_context_with_level`); a system crontab gets the default
context for the agent's own SELinux user and role. `MLS_LEVEL=` in a crontab narrows the range,
if the user's range contains it. The crontab file's own label must be an `entrypoint` for that
context, as cronie checks (`security_compute_av`, class `file`): spool files are
`user_cron_spool_t`, `/etc/crontab` and `/etc/cron.d` `system_cron_spool_t`; a file
relabelled to anything else (`chcon -t tmp_t /var/spool/cron/bob`) is refused. tick reads the
label from the descriptor it loaded the crontab from, and a relabel (`chcon`, `restorecon`)
makes it reload the crontab. The job's `execve` transitions to the context (tick writes
`/proc/self/attr/exec` in the forked child, before switching users; with PAM, in the PAM
wrapper's child, so neither the wrapper nor the PAM modules change context).

- **Enforcing**: a job whose context cannot be computed or is not authorized does not run;
  the run is journaled as failed with the reason, e.g. `selinux: context
  user_u:user_r:user_t:s0 may not run crontab "/var/spool/cron/bob": its file context
  system_u:object_r:tmp_t:s0 is not an entrypoint for it`. (cronie logs the same refusal to
  syslog and skips the crontab.)
- **Permissive** (`setenforce 0`): the job runs, as under cronie without a context of its own
  when it could not be authorized, and tick logs the problem once per job and message
  (`... (SELinux is permissive: running it anyway)`).
- **Disabled**, or a build without the feature: nothing changes.

The policy gives job contexts (`/etc/selinux/targeted/contexts/default_contexts`) and allows
the transitions only from cronie's own domain, `crond_t`. Started from `/usr/bin/tick`
(`bin_t`), systemd runs tick in `unconfined_service_t`, from which no job context exists and
every job would be refused. So the package:

- installs `/usr/lib/tick/tick-crond`, a copy of `/usr/bin/tick` (a copy: a hard link would
  share its label), and a policy module `tick` (`packaging/selinux/`, no rules, one file
  context) that labels it `crond_exec_t`, cronie's type. systemd then starts it in `crond_t`
  (on RHEL 9's policy an unconfined domain: the journal, locks, mail and the uplink need no
  rules of their own);
- ships `tick.service.d/selinux.conf`, which makes `tick.service` start that copy;
- keeps `/usr/bin/tick` `bin_t`: confined users (`user_t`, `staff_t`) may not execute
  `crond_exec_t` files, and must still be able to run `tick exec`, `tick logs` and the rest.

`tick run` logs its context when it starts (`selinux: enforcing; jobs run in their cron
contexts (agent system_u:system_r:crond_t:s0-s0:c0.c1023)`), and warns when it is not
`crond_t`. To run a self-built binary the same way, label it like the package does:

```
sudo semanage fcontext -a -t crond_exec_t /usr/local/lib/tick/tick-crond
sudo restorecon -v /usr/local/lib/tick/tick-crond
```

and start that path from the unit (an `ExecStart=` drop-in, as above). `ps -eZ | grep tick`
should show `crond_t`. `scripts/selinux-e2e.sh` runs cronie and tick one after the other on the
same crontabs in an enforcing VM and compares every job's context; it also checks the
relabelled-crontab refusal and the permissive behaviour.

Not covered: `expect.file` checks for another user's job run as that user but in the agent's
context, not the job's (cronie has no such check).

Building it yourself: `cargo build --release -p tick-cli --features tick-cli/pam,tick-cli/selinux`
(needs `libselinux-devel`). Without `selinux` the crate `tick-selinux` is a stub and nothing
links libselinux. `cargo test` with the feature, as root on an enforcing host, fails the
tick-cli tests that run crontabs from `/tmp`: their files are `user_tmp_t`, no entrypoint for
any cron context, so tick refuses them exactly as cronie would. Run those tests without the
feature, or permissive.

## Alpine packages

`tick` and `tickd` for Alpine (any version: the binaries are static) on x86_64 and aarch64,
with OpenRC services instead of systemd units. They are packed from the static tarball, so
building them needs only Docker:

```
scripts/build-musl.sh                       # -> target/dist/tick-<ver>-<arch>-linux-musl.tar.gz
TEST_KEY=1 scripts/build-apk.sh             # -> target/apk/<arch>/tick-<ver>-r0.apk, tickd-...
```

`build-musl.sh` compiles natively in `rust:1-alpine` for the machine's architecture;
`build-apk.sh` packs every musl tarball it finds, for either architecture, and signs the
packages with `APK_KEY` (or a throwaway key with `TEST_KEY=1`; then `apk add
--allow-untrusted`, or trust `target/apk/*.rsa.pub`).

What differs from Debian:

- **Service.** `/etc/init.d/tick` (supervise-daemon) and `/etc/conf.d/tick`, which takes the
  same `TICK_*` settings as `/etc/default/tick`. It is installed but not added to a runlevel,
  and refuses to start while `crond` runs. `rc-service tick reload` re-reads the crontabs.
  tick's own log lines go to syslog (`logger -t tick`, facility cron), as BusyBox crond's do.
- **Crontabs.** Alpine keeps them in `/etc/crontabs/USER`; `/var/spool/cron/crontabs` is a
  link to it, which tick reads. The root crontab Alpine ships (`run-parts /etc/periodic/...`)
  runs unchanged. Users keep BusyBox `crontab` (it needs the `busybox-suid` package, as under
  crond): tick sees an edit at once, and removes the `cron.update` note BusyBox leaves for
  crond. `tick-crontab` is not set-id, so only root uses it.
- **No PAM, no SELinux.** Alpine uses neither; user jobs get the account's groups and limits
  directly, as under BusyBox crond.
- **cgroups.** With OpenRC's unified cgroups (`rc_cgroup_mode="unified"` in `/etc/rc.conf`)
  tick gets `/sys/fs/cgroup/openrc.tick` and runs other users' jobs in their own cgroups
  there, as under systemd, so a timeout kills everything such a run started; without them
  (and for root's jobs) a timeout kills the job's process group.
- **Time zones.** The packages depend on `tzdata`, which Alpine does not install by default:
  without it only UTC works (`CRON_TZ=Europe/Berlin` is an error). The static tarball needs
  `/usr/share/zoneinfo` for the same reason.

Turn it on:

```
tick validate /etc/crontabs/*
rc-service crond stop && rc-update del crond
rc-update add tick && rc-service tick start
# back: rc-service tick stop && rc-update del tick && rc-update add crond && rc-service crond start
```

`tickd` runs as the system user `tickd` (`/etc/init.d/tickd`, settings in `/etc/conf.d/tickd`,
mode 0600, database in `/var/lib/tickd`): `rc-update add tickd && rc-service tickd start`.

## From source

Needs Rust 1.89 or newer; SQLite is bundled.

```
cargo build --release --locked -p tick-cli -p tick-uplink -p tickd
sudo install -m 0755 target/release/tick target/release/tick-uplink /usr/local/bin/
sudo install -m 0755 target/release/tickd /usr/local/bin/          # control plane host
```

or `cargo install --path crates/tick-cli` (and `crates/tick-uplink`, `crates/tickd`) for one
user. To use the systemd units with binaries in `/usr/local/bin`, copy them and fix the paths:

```
sudo install -m 0644 packaging/systemd/tick.service packaging/systemd/tick-shadow.service \
    packaging/systemd/tick-shadow.timer packaging/systemd/tickd.service /etc/systemd/system/
sudo sed -i 's#/usr/bin/tick#/usr/local/bin/tick#' /etc/systemd/system/tick*.service
sudo install -m 0644 packaging/systemd/tick.default /etc/default/tick
sudo install -m 0600 packaging/systemd/tickd.default /etc/default/tickd
sudo systemctl daemon-reload
```

`tick` alone is enough for `tick shadow`, `tick exec`, `tick validate`, `tick next`,
`tick doctor`, `tick logs` and `tick status`, as any user; without `TICK_JOURNAL` each user's
journal is `~/.local/state/tick/journal.db` (or `$XDG_STATE_HOME/tick/`). Under cron the path
matters: cron's `PATH` is `/usr/bin:/bin`, so write `/usr/local/bin/tick exec ...` in
crontabs.

On Linux, `tick` is linked non-PIE by default (less memory per process); build with
`TICK_PIE=1` for a position-independent executable.

## Containers

Dockerfiles live in `packaging/docker/`; build from the repository root.

### tickd

```
docker build -f packaging/docker/tickd.Dockerfile -t tick-local/tickd .
docker run -d --name tickd -p 8080:8080 -v tickd-data:/var/lib/tickd \
    -e TICKD_ADMIN_TOKEN="$(openssl rand -hex 32)" tick-local/tickd
curl -fsS http://localhost:8080/healthz
```

A multi-stage build: compiled in `rust:1-bookworm`, run on `gcr.io/distroless/cc-debian12`
as the `nonroot` user (65532) with no shell. The database is `/var/lib/tickd/tickd.db` on a
volume; every `TICKD_*` variable works (`docker run tick-local/tickd -h` lists the flags).
tickd runs no other program, so nothing in the container shares its uid; `TICKD_ADMIN_TOKEN`
is still visible to anyone who can `docker inspect` the container (who can also exec into it).
There is no shell or curl in the image, so health checks belong to the orchestrator: probe
`GET /healthz` on port 8080.

### tick (the agent)

For running a crontab inside a container, as a sidecar or a job runner:

```
docker build -f packaging/docker/tick.Dockerfile -t tick-local/tick .
docker run -d --name jobs -v "$PWD/crontab:/etc/tick/crontab:ro" -v tick-state:/var/lib/tick \
    tick-local/tick
docker exec jobs tick status
docker exec jobs tick logs
```

Debian slim with `tini` as PID 1 (it reaps orphaned job processes). The agent and its jobs are
kept apart the way they are on a host, because a job that ran as the agent's uid could read the
agent's token from `/proc/<pid>/environ` or its token file and rewrite its journal and spool:

- `tick run` runs as root. Its state (`/var/lib/tick`: the journal `journal.db`, the uplink
  spool, the locks) is root's, mode 0700.
- The jobs run as the unprivileged user `tick` (uid 10001, home `/home/tick`). At start the
  entrypoint (`/usr/lib/tick/tick-entrypoint`) installs `/etc/tick/crontab` as that user's
  crontab, `/var/spool/cron/crontabs/tick` (root's, 0600), whoever owns the mounted file, and
  `tick run` reads it as cron would: the jobs cannot change it. Edits to the mounted file apply
  when the container restarts (`docker restart jobs`).
- With a server, the `tick-uplink` helper runs as the user `tick-uplink` (uid 10002), as on a
  host; the agent reads the token and hands it to the helper over a pipe.
- A volume an older image left owned by uid 10001 is given back to root on the first start.
  Jobs of that image could write it: if they were not trusted, start with a new volume.

As root, `tick run` also runs `/etc/crontab` and `/etc/cron.d/*` (system crontabs, owned by
root, with a user column), as cron does; the image ships none (Debian's `e2scrub_all` is
removed), but a package installed in a derived image may add some. A crontab given with
`tick run --crontab FILE` (another `CMD`) runs as the owner of FILE, so a root-owned mount
there runs its jobs as root: keep the default command, or use `--system FILE` with a user
column.

To report to tickd, mount the token file into `/etc/tick/secret` (a root-only directory, so the
jobs cannot read the token whatever the file's own mode is) and name it:

```
docker run -d --name jobs -v "$PWD/crontab:/etc/tick/crontab:ro" -v tick-state:/var/lib/tick \
    -v "$PWD/tick-token:/etc/tick/secret/token:ro" \
    -e TICK_SERVER=https://tick.example.com -e TICK_TOKEN_FILE=/etc/tick/secret/token \
    tick-local/tick
```

Do not pass the token as `TICK_TOKEN` or `--token`: an environment variable is readable by
anything running as the same uid (`/proc/<pid>/environ`) and by anyone who can `docker inspect`
the container, and a command-line flag by every process (`ps`). The entrypoint warns when
`TICK_TOKEN` is set. A token file mounted anywhere else (such as `/etc/tick/token`) is only as
private as its mode on the host.

Hardening: `--security-opt no-new-privileges` works, since tick drops to the job user itself
(no set-id program is involved); it does stop jobs from using `sudo`, `su` or other set-id
programs. All capabilities can be dropped except the ones tick uses:

```
docker run -d --name jobs --security-opt no-new-privileges --cap-drop ALL \
    --cap-add SETUID --cap-add SETGID --cap-add KILL \
    --cap-add CHOWN --cap-add FOWNER --cap-add DAC_READ_SEARCH \
    -v "$PWD/crontab:/etc/tick/crontab:ro" -v tick-state:/var/lib/tick ... tick-local/tick
```

`SETUID` and `SETGID` switch to the job user, `KILL` stops a job's process group at its
`timeout` (without it a timed-out job runs on); `CHOWN`, `FOWNER` and `DAC_READ_SEARCH` hand the
uplink spool to `tick-uplink` and are needed only with a server, and for the first start on a
volume of an older image (`CHOWN`). Without a server, `SETUID SETGID KILL` is enough.

`--user 10001` (or any non-root user) still works but gives up the separation: the agent and
every job share that uid, and see each other's environment, token and journal. The entrypoint
then runs `tick run --crontab /etc/tick/crontab` and needs `/var/lib/tick` to be writable by
that uid (a volume you `chown`ed; a new volume gets the image's root-owned directory).

The image has `/bin/sh` and coreutils only; build your own `FROM tick-local/tick` with the
tools your jobs call (and leave `USER` unset: the entrypoint must start as root to keep the
jobs apart). There is no `sendmail` either: put `MAILTO=""` at the top of the crontab
(or `mail=never` in a job's `# tick:` comment), or tick logs a mail error once and goes on; job
output is in `tick logs --output` and `docker logs` shows tick's own log.
