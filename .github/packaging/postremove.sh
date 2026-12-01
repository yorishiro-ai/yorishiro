#!/bin/sh
# Reload after the package manager removes the unit files.
case "$1" in
    remove|0) systemctl daemon-reload >/dev/null 2>&1 || true ;;
esac
