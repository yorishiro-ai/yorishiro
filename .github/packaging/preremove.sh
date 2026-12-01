#!/bin/sh
# Debian passes "remove"; RPM passes 0 when no version remains installed.
case "$1" in
    remove|0)
        systemctl --no-reload disable --now \
            yorishiro.service yorishiro-worker.service \
            yorishiro-jobs.service yorishiro-scheduler.service || true
        ;;
esac
