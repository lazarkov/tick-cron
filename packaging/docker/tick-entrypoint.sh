#!/bin/sh
# Entrypoint of the tick agent image (under tini): see docs/install.md, "tick (the agent)".
#
# As root (the default) it keeps the agent and the jobs apart, as on a host:
#  - /var/lib/tick (journal, spool, locks) is root's, mode 0700. A volume an older image left
#    owned by uid 10001 (the job user) is taken back once.
#  - `run` with no other arguments installs /etc/tick/crontab as the crontab of the user
#    `tick` (uid 10001): /var/spool/cron/crontabs/tick, root-owned 0600, so its jobs run as
#    `tick` whoever owns the mounted file, and cannot change it. `tick run` then reads the
#    system crontabs and the spool, like crond. Edits to the mounted file apply on restart.
#  - tick runs the tick-uplink helper as the user `tick-uplink` and hands it the token over a
#    pipe; the token file belongs in /etc/tick/secret (root-only directory).
# Any other command is run as given (`tick run --crontab FILE` as root runs FILE as its owner).
# With --user (not root) everything, jobs included, runs as that one uid: no separation.
set -eu

tick=/usr/bin/tick
crontab=/etc/tick/crontab
state=/var/lib/tick
spool=/var/spool/cron/crontabs
job_user=tick

log() { echo "tick-entrypoint: $*" >&2; }

if [ -n "${TICK_TOKEN:-}" ]; then
	log "warning: TICK_TOKEN is set; it shows in docker inspect and to anything running as uid 0 here. Mount the token at /etc/tick/secret/token instead (TICK_TOKEN_FILE)."
fi

if [ "$(id -u)" != 0 ]; then
	log "running as uid $(id -u): jobs run as this uid too and can read the agent's environment, token and journal"
	if [ "${1:-}" = run ] && [ ! -w "$state" ]; then
		log "$state is root's: give this uid its own volume there (chown it), or run as root (the default)"
		exit 1
	fi
	if [ "$#" -eq 1 ] && [ "$1" = run ]; then
		set -- run --crontab "$crontab"
	fi
	exec "$tick" "$@"
fi

if [ "${1:-}" = run ]; then
	if [ "$(stat -c %u "$state")" != 0 ]; then
		log "taking $state back from uid $(stat -c %u "$state") (made by an older image)"
		chown -hR 0:0 "$state"
	fi
	chmod 0700 "$state"
	if [ "$#" -eq 1 ] && [ -f "$crontab" ]; then
		install -d -m 0700 -o 0 -g 0 "$spool"
		install -m 0600 -o 0 -g 0 "$crontab" "$spool/$job_user"
	elif [ "$#" -eq 1 ]; then
		rm -f "$spool/$job_user"
	fi
fi
exec "$tick" "$@"
