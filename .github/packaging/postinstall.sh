#!/bin/sh
# Create the mutable state directory with integrity guarantees.
#
# root:yorishiro mode 1770 (sticky + group-writable) lets the yorishiro user
# create/update state files but prevents it from unlinking or renaming
# root-owned files an administrator places there.
set -e
mkdir -p /var/lib/yorishiro
chown root:yorishiro /var/lib/yorishiro
chmod 1770 /var/lib/yorishiro

# Installs in chroots and containers do not have a running systemd manager.
if [ ! -d /run/systemd/system ]; then
    exit 0
fi
systemctl daemon-reload

# Stop every running role before starting the new binary so no old worker uses the upgraded database.
# A fresh install starts nothing, and a stopped service stays stopped.
# An administrator who restarts on their own schedule puts SKIP_RESTART_ON_UPGRADE=true in /etc/yorishiro/upgrade.conf.
upgrade=false
case "$1" in
    configure) [ -n "${2:-}" ] && upgrade=true ;; # deb: $2 is the previous version
    2) upgrade=true ;;                            # rpm: the number of installed copies
esac
if grep -qx 'SKIP_RESTART_ON_UPGRADE=true' /etc/yorishiro/upgrade.conf 2>/dev/null; then
    upgrade=false
fi
if [ "$upgrade" = true ]; then
    set --
    for unit in yorishiro.service yorishiro-worker.service yorishiro-jobs.service yorishiro-scheduler.service; do
        state=$(systemctl show --property=ActiveState --value "$unit")
        case "$state" in
            active|activating|reloading|refreshing) set -- "$@" "$unit" ;;
        esac
    done
    if [ "$#" -gt 0 ]; then
        systemctl stop "$@"
        systemctl start "$@"
    fi
fi
