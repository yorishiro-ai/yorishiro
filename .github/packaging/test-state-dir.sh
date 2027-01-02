#!/usr/bin/env bash
# Check that the service account can write the installed state directory but cannot replace a root-owned file in it.
# The package tests run it inside their containers, one phase at a time: `root`, `unprivileged` as yorishiro, then `verify` as root.
# Every check prints its marker only when it passes, and the caller asserts each marker.
set -uo pipefail

dir=/var/lib/yorishiro
probe=$dir/root-owned-probe

case "${1:?usage: test-state-dir.sh <root|unprivileged|verify>}" in
  root)
    [ "$(stat -c %U "$dir")" = root ] && echo STATEOWNER
    [ "$(stat -c %G "$dir")" = yorishiro ] && echo STATEGRP
    [ "$(stat -c %a "$dir")" = 1770 ] && echo STATEPERMS
    # The package ships no root-owned file in the state directory, so the checks use one the test creates.
    install -m 0755 -o root -g yorishiro /dev/null "$probe"
    [ "$(stat -c %U "$probe")" = root ] && echo PROBEOWNER
    [ "$(stat -c %a "$probe")" = 755 ] && echo PROBEPERMS
    stat -c "%U:%G %a" "$probe" >/tmp/probe-meta.bak
    md5sum "$probe" >/tmp/probe-md5.bak
    cp "$probe" /root/root-owned-probe.backup
    ;;
  unprivileged)
    touch "$dir/writable-as-yorishiro" && echo STATEWRITE
    rm -f "$probe" 2>/dev/null
    [ -f "$probe" ] && echo PROBE_UNRMED_BY_YORISHIRO
    # The sticky bit must also block replacing a root-owned target by rename.
    touch "$dir/unpriv-tempfile"
    mv -f "$dir/unpriv-tempfile" "$probe" 2>/dev/null
    [ -f "$probe" ] && [ "$(stat -c %U "$probe")" = root ] && echo PROBE_INTACT_AFTER_MV
    (echo tampered >"$probe") 2>/dev/null || echo REDIRECTOVERWRITE_FAILED
    ;;
  verify)
    [ "$(stat -c "%U:%G %a" "$probe")" = "$(cat /tmp/probe-meta.bak)" ] && echo POST_META_INTACT
    # Restore atomically, then compare the checksum and exact metadata.
    cp /root/root-owned-probe.backup "$probe.tmp"
    chown root:root "$probe.tmp"
    chmod 0755 "$probe.tmp"
    mv -f "$probe.tmp" "$probe"
    chown root:yorishiro "$probe"
    [ "$(md5sum "$probe")" = "$(cat /tmp/probe-md5.bak)" ] \
      && [ "$(stat -c "%U:%G %a" "$probe")" = "root:yorishiro 755" ] && echo POST_RESTORED
    ;;
  *) exit 2 ;;
esac
exit 0
