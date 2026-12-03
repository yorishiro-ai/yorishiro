#!/usr/bin/env bash
# Static and effective checks for the image's configuration ownership.
set -euo pipefail

repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
if grep -q 'COPY config/production.yaml /app/config/' "$repo/Dockerfile"; then
  echo 'Runtime defaults must come from the application, not a second configuration copy' >&2
  exit 1
fi
grep -q '^logger:' "$repo/config/production.yaml"
grep -q '^server:' "$repo/config/production.yaml"
grep -q '^database:' "$repo/config/production.yaml"
grep -q '^queue:' "$repo/config/production.yaml"
grep -q '^workers:' "$repo/config/production.yaml"

if command -v docker >/dev/null && docker compose version >/dev/null 2>&1; then
  (
    export TAG=v0.0.0 EDITION=ce DATABASE_URL=postgres://example.invalid/yorishiro
    unset DB_AUTO_MIGRATE YORISHIRO_OAUTH_ISSUER_URL YORISHIRO_OAUTH_CLIENT_ID \
      YORISHIRO_OAUTH_CLIENT_SECRET YORISHIRO_OAUTH_REDIRECT_URI PORT \
      YORISHIRO_QUEUE_WORKERS YORISHIRO_LOCAL_MODEL YORISHIRO_WORKER_TARGETS YORISHIRO_ALLOWED_ORIGINS
    docker compose --env-file /dev/null -f "$repo/docker-compose.yaml" config --format json
    export PORT=5252 YORISHIRO_QUEUE_WORKERS=3 YORISHIRO_LOCAL_MODEL=multilingual-e5-base
    export YORISHIRO_WORKER_TARGETS='["worker-target:shared","worker-target:official"]'
    export YORISHIRO_ALLOWED_ORIGINS='["https://app.example.invalid"]'
    export DB_AUTO_MIGRATE=false YORISHIRO_OAUTH_ISSUER_URL=https://issuer.example.invalid
    export YORISHIRO_OAUTH_CLIENT_ID=test-client YORISHIRO_OAUTH_CLIENT_SECRET=test-secret
    export YORISHIRO_OAUTH_REDIRECT_URI=https://app.example.invalid/auth/oauth/callback
    docker compose --env-file /dev/null -f "$repo/docker-compose.yaml" config --format json
  ) | python3 -c '
import json
import sys

expected = {
    "DB_AUTO_MIGRATE": "false",
    "YORISHIRO_OAUTH_ISSUER_URL": "https://issuer.example.invalid",
    "YORISHIRO_OAUTH_CLIENT_ID": "test-client",
    "YORISHIRO_OAUTH_CLIENT_SECRET": "test-secret",
    "YORISHIRO_OAUTH_REDIRECT_URI": "https://app.example.invalid/auth/oauth/callback",
    "YORISHIRO_LOCAL_MODEL": "multilingual-e5-base",
    "YORISHIRO_QUEUE_WORKERS": "3",
}
app_only = {
    "YORISHIRO_ALLOWED_ORIGINS": "[\"https://app.example.invalid\"]",
    "YORISHIRO_WORKER_TARGETS": "[\"worker-target:shared\",\"worker-target:official\"]",
}
decoder = json.JSONDecoder()
text = sys.stdin.read().lstrip()
defaults, end = decoder.raw_decode(text)
configured = json.loads(text[end:])
for config, configured_env in ((defaults, False), (configured, True)):
    services = config["services"]
    assert set(services) == {"app", "worker", "jobs", "scheduler", "redis"}
    for role in {"app", "worker", "jobs", "scheduler"}:
        assert services[role]["image"] == "ghcr.io/yorishiro-ai/yorishiro:v0.0.0-ce"
        assert "build" not in services[role]
        env = services[role]["environment"]
        assert env["BINDING"] == "0.0.0.0"
        for key, value in expected.items():
            assert env.get(key) == (value if configured_env else None), (role, key)
        for key, value in app_only.items():
            assert env.get(key) == (value if configured_env and role == "app" else None), (role, key)
    port = 5252 if configured_env else 5150
    mapping, = services["app"]["ports"]
    assert mapping["target"] == port
    assert mapping["published"] == str(port)
    assert services["app"]["environment"]["PORT"] == str(port)
'
  docker compose -f "$repo/tests/docker-compose.yaml" config --format json |
    python3 -c '
import json
import sys

config = json.load(sys.stdin)
assert set(config["services"]) == {"testdb", "redis"}
assert all("build" not in service for service in config["services"].values())
assert "/var/lib/postgresql" in config["services"]["testdb"]["tmpfs"]
'
  (
    export YORISHIRO_OAUTH_ISSUER_URL=https://issuer.example.invalid
    export YORISHIRO_OAUTH_CLIENT_ID=dev-client YORISHIRO_OAUTH_CLIENT_SECRET=dev-secret
    export YORISHIRO_OAUTH_REDIRECT_URI=http://localhost:5150/auth/oauth/callback
    export YORISHIRO_HTTP_ALLOWED_NETWORKS='["127.0.0.0/8","::1/128"]'
    docker compose --env-file /dev/null -f "$repo/dev/docker-compose.yaml" config --format json
  ) |
    python3 -c '
import json
import sys

services = json.load(sys.stdin)["services"]
assert set(services) == {"app", "worker", "jobs", "scheduler", "db", "redis"}
for role in {"app", "worker", "jobs", "scheduler"}:
    assert services[role]["build"]["context"]
assert set(services["app"]["depends_on"]) == {"db", "redis"}
for role in {"worker", "jobs"}:
    assert services[role]["healthcheck"]["disable"]
    assert set(services[role]["depends_on"]) == {"app", "redis"}
    assert all(dependency["condition"] == "service_healthy" for dependency in services[role]["depends_on"].values())
assert set(services["scheduler"]["depends_on"]) == {"app"}
assert any(mount["source"] == "pgdata" for mount in services["db"]["volumes"])
http_settings = {
    "YORISHIRO_OAUTH_ISSUER_URL": "https://issuer.example.invalid",
    "YORISHIRO_OAUTH_CLIENT_ID": "dev-client",
    "YORISHIRO_OAUTH_CLIENT_SECRET": "dev-secret",
    "YORISHIRO_OAUTH_REDIRECT_URI": "http://localhost:5150/auth/oauth/callback",
    "YORISHIRO_HTTP_ALLOWED_NETWORKS": "[\"127.0.0.0/8\",\"::1/128\"]",
}
for key, value in http_settings.items():
    assert services["app"]["environment"].get(key) == value, key
    for role in ("worker", "jobs", "scheduler"):
        assert key not in services[role]["environment"], (role, key)
'
fi

if [[ $# -gt 0 ]]; then
  image=$1
  tmp=$(mktemp -d)
  active_container=""
  cleanup() {
    if [[ -n "$active_container" ]]; then docker rm -f "$active_container" >/dev/null 2>&1 || true; fi
    rm -rf "$tmp"
  }
  trap cleanup EXIT
  docker run --rm \
    --entrypoint sh "$image" -ec '
      test ! -e /app/config/production.yaml
      test ! -e /app/config/production.local.yaml
      test -z "$(find /app -type f)"
      test "$(find /usr/local/bin -type f)" = /usr/local/bin/yorishiro
    '

  # Keep runtime probes short and use the disabled provider so no model download is involved.
  run_config_case() {
    local name=$1 expected=$2
    shift 2
    local port=5150
    if [[ "$name" == merged ]]; then
      port=5252
    fi
    rm -rf "$tmp/config" "$tmp/state"
    mkdir -p "$tmp/config" "$tmp/state"
    chmod 0777 "$tmp/state"
    cp "$repo/config/production.yaml" "$tmp/config/production.yaml"
    "$@"
    before_base=$(sha256sum "$tmp/config/production.yaml" 2>/dev/null || true)
    before_local=$(sha256sum "$tmp/config/production.local.yaml" 2>/dev/null || true)
    container="yorishiro-docker-$name-$$"
    active_container="$container"
    cleanup_case() {
      docker rm -f "$container" >/dev/null 2>&1 || true
      rm -rf "$tmp/config" "$tmp/state"
    }
    docker run -d --name "$container" \
      -e DATABASE_URL='sqlite:///var/lib/yorishiro/runtime.sqlite3?mode=rwc' \
      -e QUEUE_URL='sqlite:///var/lib/yorishiro/runtime-queue.sqlite3?mode=rwc' \
      -e YORISHIRO_EMBEDDING_PROVIDER=none \
      -e BINDING=0.0.0.0 \
      -e PORT="$port" \
      -v "$tmp/config:/app/config" \
      -v "$tmp/state:/var/lib/yorishiro" \
      -p "127.0.0.1::$port" \
      --entrypoint yorishiro "$image" start >/dev/null 2>&1
    host_port=""
    if [[ "$(docker inspect -f '{{.State.Running}}' "$container")" = true ]]; then
      host_port=$(docker port "$container" "$port/tcp" 2>/dev/null | sed 's/.*://' | head -1 || true)
    fi
    ready=false
    for _ in $(seq 1 20); do
      if [[ -n "$host_port" ]] && curl -fsS "http://127.0.0.1:$host_port/_ping" >/dev/null 2>&1; then ready=true; break; fi
      if [[ "$(docker inspect -f '{{.State.Running}}' "$container")" != true ]]; then break; fi
      sleep 1
    done
    if [[ "$expected" = success && "$ready" = true ]]; then
      docker exec "$container" sh -ec 'curl -fsS "http://localhost:$PORT/_ping" >/dev/null'
      docker stop "$container" >/dev/null
    fi
    actual=$(docker inspect -f '{{.State.ExitCode}}' "$container")
    docker logs "$container" >/tmp/yorishiro-docker-$name.log 2>&1 || true
    if [[ "$expected" = failure && "$ready" != true ]]; then
      log=$(cat "/tmp/yorishiro-docker-$name.log")
      case "$name" in
        malformed) [[ "$log" == *"YAMLFile"*"production.yaml"* ]] || { echo "$log" >&2; return 1; };;
        local-only) [[ "$log" == *"production.local.yaml"* ]] || { echo "$log" >&2; return 1; };;
        incomplete) [[ "$log" == *"production.yaml"* ]] || { echo "$log" >&2; return 1; };;
        unreadable) [[ "$log" == *"PermissionDenied"* ]] || { echo "$log" >&2; return 1; };;
      esac
    fi
    after_base=$(sha256sum "$tmp/config/production.yaml" 2>/dev/null || true)
    after_local=$(sha256sum "$tmp/config/production.local.yaml" 2>/dev/null || true)
    if [[ "$before_base" != "$after_base" || "$before_local" != "$after_local" ]]; then
      echo "$name: the container changed its mounted configuration" >&2
      return 1
    fi
    if [[ "$expected" = success && "$ready" != true ]]; then
      cat "/tmp/yorishiro-docker-$name.log" >&2
      return 1
    fi
    if [[ "$expected" = failure && "$ready" = true ]]; then
      cat "/tmp/yorishiro-docker-$name.log" >&2
      return 1
    fi
    if [[ "$expected" = failure && "$actual" -eq 0 ]]; then
      cat "/tmp/yorishiro-docker-$name.log" >&2
      return 1
    fi
    docker rm -f "$container" >/dev/null 2>&1 || true
    active_container=""
    cleanup_case
  }

  run_config_case external success true
  run_config_case merged success sh -c "printf 'settings:\\n  max_tenants: 1\\n' > '$tmp/config/production.local.yaml'"
  run_config_case malformed failure sh -c "printf 'not: [valid' > '$tmp/config/production.yaml'"
  rm -f "$tmp/config/production.local.yaml"
  run_config_case missing success rm "$tmp/config/production.yaml"
  run_config_case local-only failure sh -c "rm '$tmp/config/production.yaml'; printf 'settings:\\n  max_tenants: 1\\n' > '$tmp/config/production.local.yaml'"
  run_config_case incomplete failure sh -c "printf 'logger: {}\\n' > '$tmp/config/production.yaml'"
  run_config_case unreadable failure sh -c "chmod 000 '$tmp/config/production.yaml'"
fi
