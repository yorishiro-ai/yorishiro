#!/usr/bin/env bash
set -euo pipefail

# Install the pinned sea-orm-cli with --features postgres-vector to retain vector column types.
cd "$(dirname "$0")/.."
container=
staging=
generated=src/models/_entities
cleanup() {
    if [[ -n "$staging" ]]; then
        if [[ -d "$staging/previous" && ! -e "$generated" ]]; then
            mv -- "$staging/previous" "$generated"
        fi
        rm -rf -- "$staging"
    fi
    if [[ -n "$container" ]]; then
        docker rm --force --volumes "$container" >/dev/null
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

container=$(docker run --detach \
    --env POSTGRES_USER=yorishiro \
    --env POSTGRES_PASSWORD=yorishiro \
    --env POSTGRES_DB=yorishiro \
    --mount "type=bind,source=$PWD/dev/init-extensions.sql,target=/docker-entrypoint-initdb.d/init-extensions.sql,readonly" \
    --publish 127.0.0.1::5432 \
    --health-cmd 'pg_isready -U yorishiro -h 127.0.0.1' \
    --health-interval 1s --health-timeout 3s --health-retries 60 \
    pgvector/pgvector:pg18)

ready=false
for ((attempt=0; attempt<90; attempt++)); do
    status=$(docker inspect --format '{{.State.Health.Status}}' "$container")
    case "$status" in
        healthy) ready=true; break ;;
        unhealthy) break ;;
    esac
    sleep 1
done
if [[ "$ready" != true ]]; then
    docker logs "$container" >&2
    exit 1
fi

port=$(docker inspect --format '{{(index (index .NetworkSettings.Ports "5432/tcp") 0).HostPort}}' "$container")
export DATABASE_URL="postgres://yorishiro:yorishiro@127.0.0.1:$port/yorishiro"
export QUEUE_URL="$DATABASE_URL"
export YORISHIRO_EMBEDDING_PROVIDER=none
export LOCO_ENV=test

cli="${CARGO_TARGET_DIR:-target}/debug/yorishiro"
"$cli" db migrate
cli=$(realpath "$cli")
# Loco runs post-processing relative to its working directory and may create model extensions.
staging=$(mktemp -d src/models/.entities.XXXXXXXX)
mkdir -p "$staging/src/models/_entities"
cp Cargo.toml Cargo.lock "$staging/"
cp -R config "$staging/"
cp src/models/*.rs "$staging/src/models/"
harden="$PWD/scripts/harden_generated_entities.py"
(
    cd "$staging"
    "$cli" db entities
    python3 "$harden"
)
test -s "$staging/src/models/_entities/mod.rs"
for extension in "$staging"/src/models/*.rs; do
    destination="src/models/${extension##*/}"
    if [[ ! -e "$destination" || "$destination" == src/models/mod.rs ]] && ! cmp -s "$extension" "$destination"; then
        cp -- "$extension" "$destination"
    fi
done
mv -- "$generated" "$staging/previous"
mv -- "$staging/src/models/_entities" "$generated"
