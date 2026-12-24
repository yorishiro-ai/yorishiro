#!/usr/bin/env bash
#
# Installs the package in the distributions it claims to support, and checks what an operator
# actually gets: a package that installs and then cannot start, a licence file dpkg deletes on
# install, a start that says nothing useful about what is missing.
#
# None of that is visible from the package contents: a package passes inspection and still fails
# the install. The test is the install.
#
#   ./.github/packaging/test-install.sh <exact package file>
#
# Needs docker. Runs the same matrix locally as in CI, so a failure can be reproduced without
# pushing.
#
# CE and EE packages are built separately; this script checks the CE package path.

set -uo pipefail

PKG_FILE="${1:?usage: test-install.sh <exact package file>}"
PKG_FILE="$(cd "$(dirname "$PKG_FILE")" && pwd)/$(basename "$PKG_FILE")"
PKG_DIR="$(dirname "$PKG_FILE")"
case "$(basename "$PKG_FILE")" in
  yorishiro-ce-*-amd64.deb|yorishiro-ee-*-amd64.deb|yorishiro-ce-*-arm64.deb|yorishiro-ee-*-arm64.deb) ;;
  *) echo "package filename is not edition-first: $(basename "$PKG_FILE")" >&2; exit 2 ;;
esac
REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# Checked up front rather than at the call site: a missing tool otherwise surfaces as the
# assertion it happens to sit in, which reads as a packaging fault.
for tool in docker jq; do
  command -v "$tool" >/dev/null || { echo "$tool is required" >&2; exit 2; }
done

WORK="$(mktemp -d)"
NET="yorishiro-pkgtest-$$"
PG_IMAGE="$(docker compose -f "$REPO/tests/docker-compose.yaml" config --format json | python3 -c 'import json,sys; print(json.load(sys.stdin)["services"]["testdb"]["image"])')"
cleanup() {
  rm -rf "$WORK"
  docker rm -f "pg-$$" "app-$$" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
}
trap cleanup EXIT

source "$REPO/.github/packaging/ubuntu-test-image.sh"
UBUNTU_TEST_IMAGE=$(ubuntu_test_image) || exit 1

pass=0 fail=0
ok()   { printf '  \033[32mPASS\033[0m %s\n' "$1"; pass=$((pass + 1)); }
bad()  { printf '  \033[31mFAIL\033[0m %s\n' "$1"; fail=$((fail + 1)); }
note() { printf '\n== %s ==\n' "$1"; }

deb() {
  case "$PKG_FILE" in
    *.deb) printf '%s\n' "$PKG_FILE" ;;
    *.rpm) printf '%s/%s.deb\n' "$PKG_DIR" "$(basename "${PKG_FILE%.rpm}")" ;;
  esac
}
rpm() {
  case "$PKG_FILE" in
    *.rpm) printf '%s\n' "$PKG_FILE" ;;
    *.deb) printf '%s/%s.rpm\n' "$PKG_DIR" "$(basename "${PKG_FILE%.deb}")" ;;
  esac
}
edition() { basename "$PKG_FILE" | grep -q '^yorishiro-ee-' && echo ee || echo ce; }

run_probe() {
  local name="$1"
  shift
  local status=0
  "$@" >"$WORK/$name.out" 2>&1 || status=$?
  printf '%s\n' "$status" >"$WORK/$name.status"
}

probe_deb_ubuntu() {
  docker run --rm -v "$PKG_DIR":/pkg:ro -v "$REPO/config/production.yaml":/canonical-example.yaml:ro "$UBUNTU_TEST_IMAGE" bash -c '
  set -euo pipefail
  apt-get -o Acquire::Retries=5 update -qq >/dev/null
  apt-get -o Acquire::Retries=5 install -y -qq /pkg/'"$(basename "$(deb)")"' >/dev/null 2>&1 || { echo "INSTALL_FAILED"; exit 1; }
  # Root-owned property checks.
  /usr/bin/yorishiro --help >/dev/null 2>&1 && echo "RUNS"
  getent passwd yorishiro >/dev/null && echo "USER"
  [ -f /usr/share/doc/yorishiro/copyright ] && echo "COPYRIGHT"
  [ -f /etc/yorishiro/LICENSE.enterprise ] && echo "EE_LICENCE"
  [ ! -e /etc/yorishiro/production.yaml ] && echo "NO_OVERRIDE"
  [ -f /etc/yorishiro/production.yaml.example ] && echo "EXAMPLE"
  cmp /etc/yorishiro/production.yaml.example /canonical-example.yaml && echo "EXAMPLE_BYTES"
  [ "$(stat -c "%U" /var/lib/yorishiro)" = "root" ] && echo "STATEOWNER"
  [ "$(stat -c "%a" /var/lib/yorishiro)" = "1770" ] && echo "STATEPERMS"
  [ "$(stat -c "%G" /var/lib/yorishiro)" = "yorishiro" ] && echo "STATEGRP"
  # The package ships no root-owned file in the state directory, so the probes below use one the test creates.
  install -m 0755 -o root -g yorishiro /dev/null /var/lib/yorishiro/root-owned-probe
  [ "$(stat -c "%U" /var/lib/yorishiro/root-owned-probe)" = "root" ] && echo "PROBEOWNER"
  [ "$(stat -c "%a" /var/lib/yorishiro/root-owned-probe)" = "755" ] && echo "PROBEPERMS"
  # Root records probe metadata and creates a protected backup.
  stat -c "%U:%G %a" /var/lib/yorishiro/root-owned-probe > /tmp/probe-meta.bak
  md5sum /var/lib/yorishiro/root-owned-probe > /tmp/probe-md5.bak
  cp /var/lib/yorishiro/root-owned-probe /root/root-owned-probe.backup
  # Unprivileged probes as the yorishiro user.
  su -s /bin/sh yorishiro -c '"'"'
    # State-file creation must succeed (directory is group-writable).
    touch /var/lib/yorishiro/writable-as-yorishiro && echo "STATEWRITE" || echo "STATEWRITEFAIL"
    # rm test: probe is root-owned; yorishiro cannot delete it.
    rm -f /var/lib/yorishiro/root-owned-probe 2>/dev/null || true
    if [ -f /var/lib/yorishiro/root-owned-probe ]; then
      echo "PROBE_UNRMED_BY_YORISHIRO"
    else
      echo "PROBE_UNEXPECTEDLY_GONE"
    fi
    # Sticky-rename test: mv -f (force) as yorishiro over root-owned probe.
    # The sticky bit on the directory blocks the rename because yorishiro does
    # not own the target file.
    touch /var/lib/yorishiro/unpriv-tempfile
    mv -f /var/lib/yorishiro/unpriv-tempfile /var/lib/yorishiro/root-owned-probe 2>/dev/null || true
    if [ -f /var/lib/yorishiro/root-owned-probe ] && [ "$(stat -c %U /var/lib/yorishiro/root-owned-probe)" = "root" ]; then
      echo "PROBE_INTACT_AFTER_MV"
    else
      echo "PROBE_CORRUPTED_AFTER_MV"
    fi
    # Shell redirection overwrite attempt as yorishiro.
    echo "tampered" > /var/lib/yorishiro/root-owned-probe 2>/dev/null && {
      echo "REDIRECTOVERWRITE_SUCCEEDED"
    } || echo "REDIRECTOVERWRITE_FAILED"
  '"'"'
  # Root verifies probe integrity and atomically restores.
  meta=$(stat -c "%U:%G %a" /var/lib/yorishiro/root-owned-probe 2>/dev/null)
  orig=$(cat /tmp/probe-meta.bak)
  if [ "$meta" = "$orig" ]; then
    echo "POST_META_INTACT"
  else
    echo "POST_META_CHANGED"
  fi
  # Atomic restore: copy to temp, set temp ownership to root:root, then mv -f over probe.
  cp /root/root-owned-probe.backup /var/lib/yorishiro/root-owned-probe.tmp
  chown root:root /var/lib/yorishiro/root-owned-probe.tmp
  chmod 0755 /var/lib/yorishiro/root-owned-probe.tmp
  mv -f /var/lib/yorishiro/root-owned-probe.tmp /var/lib/yorishiro/root-owned-probe
  chown root:yorishiro /var/lib/yorishiro/root-owned-probe
  # Verify restored file matches original checksum and exact metadata.
  restored_md5=$(md5sum /var/lib/yorishiro/root-owned-probe | cut -d" " -f1)
  orig_md5=$(cat /tmp/probe-md5.bak | cut -d" " -f1)
  restored_meta=$(stat -c "%U:%G %a" /var/lib/yorishiro/root-owned-probe)
  if [ "$restored_md5" = "$orig_md5" ] && [ "$restored_meta" = "root:yorishiro 755" ]; then
    echo "POST_RESTORED"
  else
    echo "POST_RESTORE_FAILED"
  fi
'
}

probe_declared_files() {
  docker run --rm -v "$PKG_DIR":/pkg:ro "$UBUNTU_TEST_IMAGE" bash -c '
  set -euo pipefail
  apt-get -o Acquire::Retries=5 update -qq >/dev/null
  dpkg-deb -c /pkg/'"$(basename "$(deb)")"' | awk "\$6 ~ /^\.\// && \$1 !~ /^d/ { print substr(\$6, 2) }" > /tmp/declared
  apt-get -o Acquire::Retries=5 install -y -qq /pkg/'"$(basename "$(deb)")"' >/dev/null 2>&1
  while read -r f; do
    [ -e "$f" ] || echo "DROPPED:$f"
  done < /tmp/declared
  echo "COMPARED:$(wc -l < /tmp/declared)"'
}

probe_rpm() {
  # Pull first: progress is written to stderr, and the captured output would put layer names in front of every failure message.
  docker pull -q almalinux:10 >/dev/null 2>&1 || true
  docker run --rm -v "$PKG_DIR":/pkg:ro almalinux:10 bash -c '
  dnf install -y -q /pkg/'"$(basename "$(rpm)")"' >/dev/null 2>&1 || { echo "INSTALL_FAILED"; exit 1; }
  /usr/bin/yorishiro --help >/dev/null 2>/tmp/help.err
  rc=$?
  echo "HELP_EXIT:$rc"
  [ "$rc" = 0 ] && echo "RUNS"
  [ -s /tmp/help.err ] && echo "HELP_STDERR: $(head -c 300 /tmp/help.err | tr "\n" " ")"
  [ -f /usr/share/doc/yorishiro/copyright ] && echo "COPYRIGHT"
  getent passwd yorishiro >/dev/null && echo "USER"
'
}

probe_unit_verify() {
  docker run --rm -v "$PKG_DIR":/pkg:ro "$UBUNTU_TEST_IMAGE" bash -ec '
  apt-get -o Acquire::Retries=5 update -qq >/dev/null
  apt-get -o Acquire::Retries=5 install -y -qq systemd /pkg/'"$(basename "$(deb)")"' >/dev/null
  systemd-analyze verify /lib/systemd/system/yorishiro.service /lib/systemd/system/yorishiro-worker.service /lib/systemd/system/yorishiro-jobs.service /lib/systemd/system/yorishiro-scheduler.service 2>&1' 2>"$WORK/unit_verify.err"
}

probe_worker_exec() {
  docker run --rm -v "$PKG_DIR":/pkg:ro "$UBUNTU_TEST_IMAGE" bash -ec '
  apt-get -o Acquire::Retries=5 update -qq >/dev/null
  apt-get -o Acquire::Retries=5 install -y -qq /pkg/'"$(basename "$(deb)")"' >/dev/null
  grep -m1 "^ExecStart=" /lib/systemd/system/yorishiro-worker.service
'
}

probe_unit_paths() {
  docker run --rm -v "$PKG_DIR":/pkg:ro "$UBUNTU_TEST_IMAGE" bash -c '
  set -euo pipefail
  apt-get -o Acquire::Retries=5 update -qq >/dev/null
  apt-get -o Acquire::Retries=5 install -y -qq /pkg/'"$(basename "$(deb)")"' >/dev/null 2>&1
  units="/lib/systemd/system/yorishiro.service /lib/systemd/system/yorishiro-worker.service /lib/systemd/system/yorishiro-jobs.service /lib/systemd/system/yorishiro-scheduler.service"
  for unit in $units; do
    [ -f "$unit" ] || { echo "NO_UNIT:$unit"; exit 1; }
  done
  grep -hoE "(^|[[:space:]=\"])/[A-Za-z0-9._/-]+" $units \
    | sed -e "s/^[[:space:]=\"]//" -e "s/[.,]$//" \
    | grep -vE "^/(proc|sys)(/|$)|^/etc/yorishiro/production\.yaml$" \
    | sort -u | while read -r p; do
      [ -e "$p" ] || echo "MISSING:$p"
  done
  echo CHECKED'
}

# Start the database image pull while the package probes run, since the first run waits for it.
docker pull -q "$PG_IMAGE" >/dev/null 2>&1 &
pg_pull=$!

run_probe deb_ubuntu probe_deb_ubuntu &
probe_pids=("$!")
run_probe declared_files probe_declared_files &
probe_pids+=("$!")
run_probe rpm probe_rpm &
probe_pids+=("$!")
run_probe unit_verify probe_unit_verify &
probe_pids+=("$!")
run_probe worker_exec probe_worker_exec &
probe_pids+=("$!")
run_probe unit_paths probe_unit_paths &
probe_pids+=("$!")
for pid in "${probe_pids[@]}"; do
  wait "$pid"
done

# --------------------------------------------------------------------------------------------
note "deb on Ubuntu 26.04"
# --------------------------------------------------------------------------------------------
# Single container: install, root backup/metadata, unprivileged probes as yorishiro,
# root verify/atomic restore, then emit all markers to the host for assertion.
probe=$(cat "$WORK/deb_ubuntu.out")
ALL_WANTS="RUNS USER COPYRIGHT NO_OVERRIDE EXAMPLE EXAMPLE_BYTES STATEOWNER STATEPERMS STATEGRP PROBEOWNER PROBEPERMS STATEWRITE PROBE_UNRMED_BY_YORISHIRO PROBE_INTACT_AFTER_MV REDIRECTOVERWRITE_FAILED POST_META_INTACT POST_RESTORED"
if [ "$(edition)" = ee ]; then ALL_WANTS="$ALL_WANTS EE_LICENCE"; fi
for want in $ALL_WANTS; do
  grep -Fxq -- "$want" <<<"$probe" \
    && ok "$want" \
    || bad "$want (probe output: $(echo "$probe" | tr '\n' ' '))"
done

# --------------------------------------------------------------------------------------------
note "every file the package declares survives the install"
# --------------------------------------------------------------------------------------------
# The list above names files one at a time, which only ever catches what someone thought to
# add. `dpkg-deb -c` versus the installed filesystem catches the general case: dpkg's
# `path-exclude=/usr/share/doc/*` deletes at unpack, silently, so a package can contain a file
# it does not deliver.
#
# `ee/LICENSE` shipping as `/usr/share/doc/yorishiro/copyright.ee` is exactly that case: the
# `path-include` covers the name `copyright` exactly, so the package would deliver everything
# except one of the licences it is distributed under, on every minimal image.
out=$(cat "$WORK/declared_files.out")
if ! grep -q COMPARED: <<<"$out"; then
  bad "could not compare the package against the install: $(echo "$out" | tr '\n' ' ')"
elif grep -q DROPPED: <<<"$out"; then
  bad "files in the package are missing after install: $(grep -o 'DROPPED:[^ ]*' <<<"$out" | tr '\n' ' ')"
else
  ok "all $(grep -o 'COMPARED:[0-9]*' <<<"$out" | cut -d: -f2) declared files are present"
fi

# --------------------------------------------------------------------------------------------
note "rpm on almalinux:10 — the current RPM-family release this supports"
# --------------------------------------------------------------------------------------------
# This project supports the current LTS releases, which on the RPM side is AlmaLinux 10: glibc
# 2.39, which is the declared floor. There is no GLIBCXX floor to check against:
# the candle-based embedding provider links no C++ standard library dynamically.
#
# This probe runs the installed RPM binary on the oldest supported glibc.
# The exit code is captured into a variable and always printed, rather than being consumed by an
# `if`, so a command that never ran is still visible as a missing marker.
out=$(cat "$WORK/rpm.out")
case "$out" in
  *HELP_EXIT:0*) ;;
  *HELP_EXIT:*) bad "almalinux:10 --help exited $(sed -n 's/.*HELP_EXIT:\([0-9]*\).*/\1/p' <<<"$out")" ;;
  *) bad "almalinux:10 --help never reported an exit code: $(echo "$out" | tr '\n' ' ')" ;;
esac
for want in RUNS COPYRIGHT USER; do
  grep -Fxq -- "$want" <<<"$out" \
    && ok "almalinux:10 $want" \
    || bad "almalinux:10 $want (output: $(echo "$out" | tr '\n' ' '))"
done

# --------------------------------------------------------------------------------------------
note "the systemd unit is valid"
# --------------------------------------------------------------------------------------------
# `systemd-analyze` resolves ExecStart, so a unit checked without its binary reports a missing
# command: a failure about the test environment rather than about the unit.
out=$(cat "$WORK/unit_verify.out")
cat "$WORK/unit_verify.err" >&2
if [ "$(cat "$WORK/unit_verify.status")" = 0 ] && [ -z "$out" ]; then
  ok "systemd-analyze verify is silent on all packaged units"
else
  bad "systemd verification failed: ${out:-no output}"
fi

out=$(cat "$WORK/worker_exec.out")
if grep -qx "ExecStart=/usr/bin/yorishiro start --worker=worker-target:shared" <<<"$out"; then
  ok "worker unit serves the shared target"
else
  bad "worker unit ExecStart does not serve the shared target: $out"
fi

# Every absolute path, not a list of prefixes: a unit naming `/opt/...` or `/run/...` would
# otherwise be scanned and reported complete without that path having been looked at.
# `systemd-analyze` reads directives and ignores comments, so a path named only in a comment is
# unverified by it: an operator following the unit's own instructions would find nothing there
# if that path were wrong. A path in a comment is documentation the package ships, so it is
# checked like the rest of the package.
#
# Three exclusions, each because the path is not a required package file: systemd's own
# `WantedBy=` targets (`multi-user.target` is a unit name, and appears without a directory),
# anything under `/proc` or `/sys`, and the optional administrator-created production override.
out=$(cat "$WORK/unit_paths.out")
if ! grep -q CHECKED <<<"$out"; then
  bad "could not check the paths the unit names: $(echo "$out" | tr '\n' ' ')"
elif grep -q MISSING: <<<"$out"; then
  bad "the unit names paths the package does not install: $(grep -o 'MISSING:[^ ]*' <<<"$out" | tr '\n' ' ')"
else
  ok "every required path the unit names exists after install; optional production.yaml may be absent"
fi

# --------------------------------------------------------------------------------------------
note "install → configure → first-run wizard, against a real database"
# --------------------------------------------------------------------------------------------
wait "$pg_pull" 2>/dev/null || true
docker network create "$NET" >/dev/null 2>&1
docker rm -f "pg-$$" "app-$$" >/dev/null 2>&1
# A private network and no published ports: this runs beside CI's own service containers.
docker run -d --name "pg-$$" --network "$NET" \
  -e POSTGRES_USER=yorishiro -e POSTGRES_PASSWORD=secret -e POSTGRES_DB=yorishiro \
  "$PG_IMAGE" >/dev/null

ready=
for _ in $(seq 1 60); do
  # `pg_isready` answers before initdb has created the database, so ask for the database.
  docker exec "pg-$$" psql -U yorishiro -d yorishiro -c 'select 1' >/dev/null 2>&1 && { ready=1; break; }
  sleep 1
done
if [ -z "$ready" ]; then
  bad "postgres never became ready"
else
  docker exec "pg-$$" psql -U yorishiro -d yorishiro \
    -c "CREATE EXTENSION IF NOT EXISTS vector;" >/dev/null 2>&1

  docker run -d --name "app-$$" --network "$NET" -v "$PKG_DIR":/pkg:ro "$UBUNTU_TEST_IMAGE" sleep infinity >/dev/null
  docker exec "app-$$" bash -ec "
    apt-get -o Acquire::Retries=5 update -qq >/dev/null
    apt-get -o Acquire::Retries=5 install -y -qq /pkg/$(basename "$(deb)") curl >/dev/null
  " || exit 1
  # Started the way the unit does, since there is no systemd here: the same Loco environment
  # selects the packaged production configuration.
  #
  # No local production.yaml is needed: the binary carries the production defaults.
  #
  # The output goes to a file because `docker exec -d` discards it and PID 1 here is `sleep`,
  # so `docker logs` never shows the server.
  docker exec -d \
    -e DATABASE_URL="postgres://yorishiro:secret@pg-$$:5432/yorishiro" \
    -e HOST=http://127.0.0.1:5150 \
    -e BINDING=127.0.0.1 \
    -e DB_CONNECT_TIMEOUT=5000 \
    "app-$$" bash -c \
    'cd /var/lib/yorishiro && exec su -s /bin/sh yorishiro -c \
      "env LOCO_ENV=production LOCO_CONFIG_FOLDER=/etc/yorishiro \
      YORISHIRO_EMBEDDING_PROVIDER=none /usr/bin/yorishiro start" >/tmp/yorishiro.log 2>&1'

  up=
  for _ in $(seq 1 120); do
    docker exec "app-$$" curl -fsS http://127.0.0.1:5150/_ping >/dev/null 2>&1 && { up=1; break; }
    sleep 1
  done

  if [ -z "$up" ]; then
    bad "configured server never answered /_ping"
    docker exec "app-$$" tail -n 30 /tmp/yorishiro.log >&2
  else
    ok "starts and applies its migrations"

    # The field, not the word: `grep true` would also pass on
    # `{"setup_required":false,"something_else":true}`, which is the opposite of what this
    # asserts. `jq` rather than a pattern, so adding a field to the response cannot quietly
    # turn this green.
    status=$(docker exec "app-$$" curl -s http://127.0.0.1:5150/setup/status)
    if [ "$(jq -r '.setup_required' <<<"$status" 2>/dev/null)" = "true" ]; then
      ok "the first-run wizard is offered"
    else
      bad "setup_required was not true: $status"
    fi

    code=$(docker exec "app-$$" curl -s -o /dev/null -w '%{http_code}' \
      -X POST http://127.0.0.1:5150/setup -H 'Content-Type: application/json' \
      -d '{"email":"admin@example.com","password":"correct-horse-battery"}')
    [ "$code" = "201" ] && ok "the wizard creates the deployment" || bad "wizard POST returned $code"

    code=$(docker exec "app-$$" curl -s -o /dev/null -w '%{http_code}' \
      -X POST http://127.0.0.1:5150/setup -H 'Content-Type: application/json' \
      -d '{"email":"second@example.com","password":"another-password-x"}')
    [ "$code" = "409" ] && ok "a second run is refused" || bad "second wizard POST returned $code"
  fi
fi
printf '\n%s passed, %s failed\n' "$pass" "$fail"
[ "$fail" -eq 0 ]
