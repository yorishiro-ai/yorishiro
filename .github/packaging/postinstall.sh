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

systemctl daemon-reload >/dev/null 2>&1 || true

# An upgrade restarts the services that are running, so the new binary applies its database migrations as it boots.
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
    for unit in yorishiro yorishiro-worker yorishiro-jobs yorishiro-scheduler; do
        systemctl try-restart "$unit.service" >/dev/null 2>&1 || true
    done
fi
