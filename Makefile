# Run from the repository root or use `make -C <repo> <target>` so Loco can find `config/`.

# Set DATABASE_URL to use a different PostgreSQL database for tests or local tasks.
DATABASE_URL ?= postgres://yorishiro:yorishiro@localhost:15432/yorishiro
TEST_COMPOSE := docker compose -f tests/docker-compose.yaml
# Select the edition for the test targets.
EDITION ?= ee
TEST_FEATURES = $(if $(filter ce,$(EDITION)),--no-default-features --features community,--features enterprise)
# Override BUILD_TOOL to compare standalone builds and tests with another Cargo-compatible tool.
BUILD_TOOL ?= cargo
TEST_RUN = $(if $(TEST_BINARY),$(TEST_BINARY),CARGO_TARGET_DIR="$(TEST_TARGET_DIR)" $(BUILD_TOOL) test --locked --workspace $(TEST_FEATURES))
TEST_SEPARATOR = $(if $(TEST_BINARY),,--)
export CARGO_TARGET_DIR ?= $(abspath target)
ifndef CARGO_EE_TARGET_DIR
CARGO_EE_TARGET_DIR := $(CARGO_TARGET_DIR)/ee
endif
TEST_TARGET_DIR = $(if $(filter ce,$(EDITION)),$(CARGO_TARGET_DIR),$(CARGO_EE_TARGET_DIR))
LOCO_CLI = $(CARGO_TARGET_DIR)/debug/yorishiro

# Each edition owns its Cargo lock and executable.
check-ee clippy-ee build-ee: private override export CARGO_TARGET_DIR := $(CARGO_EE_TARGET_DIR)

test-postgres task doctor migrate entities: export DATABASE_URL := $(DATABASE_URL)
task doctor migrate entities: export LOCO_ENV = test
test-postgres test-sqlite test-licence test-valkey: export RUST_BACKTRACE ?= 1

.PHONY: check check-ce check-ee analyzer analyzer-native clippy clippy-ce clippy-ee fmt fmt-check python-lint shell-lint edition-boundary-check test-location-check test-postgres test-sqlite test-licence test-valkey build build-ce build-ee build-loco-cli task doctor migrate entities check-all check-all-ee docker-image docker-release package-docker-check patch-check

check: check-ce

check-ce: patch-check
	cargo check --locked --no-default-features --features community --workspace

check-ee: patch-check
	cargo check --locked --features enterprise --workspace

analyzer: clippy-ee

# The native CLI has separate diagnostics and does not load rust-analyzer.toml.
analyzer-native: patch-check
	rustup run "$$(rustup show active-toolchain | cut -d ' ' -f 1)" rust-analyzer diagnostics . --severity warning

clippy: clippy-ce

clippy-ce: patch-check
	cargo clippy --locked --no-default-features --features community --workspace --all-targets -- -D warnings

clippy-ee: patch-check
	cargo clippy --locked --workspace --all-targets --features enterprise -- -D warnings

fmt: patch-check
	cargo fmt --all

fmt-check: patch-check
	cargo fmt --all -- --check

python-lint:
	uv run ruff check scripts .github/scripts patches/loco-rs/verify.py

shell-lint:
	@for script in scripts/*.sh .github/packaging/test-*.sh; do bash -n "$$script" || exit; done
	@for script in .github/packaging/preinstall.sh .github/packaging/postinstall.sh; do sh -n "$$script" || exit; done

# src/ is the community base and does not name the overlay; only src/lib.rs assembles it.
# The community build has no ee/, so a real reference from src/ fails to compile; this catches the names a comment or a cfg would leave behind.
edition-boundary-check:
	@if git grep --untracked -nEi -e 'enterprise' -e '(^|[^[:alnum:]_.])ee/' -e '\b(crate|super|self)::(edition::)?ee\b' -e '\bedition::ee\b' -- src ':!src/lib.rs'; then \
		echo 'ERROR: src/ must not name the enterprise overlay; only src/lib.rs assembles it (see .agents/rules/editions.md)' >&2; exit 1; \
	fi

test-location-check:
	@if git grep -n -E '#\[[[:space:]]*((tokio|async_std)::)?test([[:space:]]|\]|\()|#\[[[:space:]]*cfg[[:space:]]*\([[:space:]]*test[[:space:]]*\)' -- src ee migration/src; then \
		echo 'ERROR: tests and test-only code belong in tests/' >&2; exit 1; \
	fi

# Request tests create disposable databases from template1, which must already contain vector.
test-postgres: $(if $(TEST_BINARY),,patch-check)
	@if [ "$(DATABASE_URL)" = "postgres://yorishiro:yorishiro@localhost:15432/yorishiro" ]; then \
		$(TEST_COMPOSE) up -d --wait testdb; \
	fi
	QUEUE_URL='$(DATABASE_URL)' $(TEST_RUN)

test-sqlite: $(if $(TEST_BINARY),,patch-check)
	DATABASE_URL='sqlite:///tmp/yorishiro.sqlite3?mode=rwc' QUEUE_URL='sqlite:///tmp/yorishiro_queue.sqlite3?mode=rwc' $(TEST_RUN)

# A filtered run passes with zero tests, so each filter must still name one.
require_tests = @for filter in $(1); do \
		$(TEST_RUN) $(TEST_SEPARATOR) --list $(2) "$$filter" | grep ': test$$' >/dev/null || { echo "ERROR: no test matches $$filter" >&2; exit 1; }; \
	done

# Verify that a signed `YORISHIRO_LICENSE_KEY` activates the enterprise edition at boot.
test-licence: override EDITION = ee
test-licence: LICENCE_TEST = ee::controllers::middleware::edition::a_signed_licence_key_activates_enterprise_at_boot
test-licence: $(if $(TEST_BINARY),,patch-check)
	@test -n "$$YORISHIRO_LICENSE_KEY" || { echo 'YORISHIRO_LICENSE_KEY is required' >&2; exit 1; }
	$(call require_tests,$(LICENCE_TEST),--exact)
	DATABASE_URL='sqlite:///tmp/yorishiro.sqlite3?mode=rwc' QUEUE_URL='sqlite:///tmp/yorishiro_queue.sqlite3?mode=rwc' $(TEST_RUN) $(TEST_SEPARATOR) --exact $(LICENCE_TEST)

# Run queue-provider tests against Valkey with SQLite for application data.
# The tests run FLUSHDB, so VALKEY_URL must name a disposable instance.
VALKEY_URL ?= redis://localhost:6379
VALKEY_TESTS = workers::dispatch workers::query_embedding workers::queue::upstream_fixes tasks::inspect_queue_job tasks::recover_worker_dispatches tasks::purge_queue_lifecycles \
	$(if $(filter ce,$(EDITION)),,workers::queue::configured_queue_orders_competing_jobs_by_priority)
test-valkey: $(if $(TEST_BINARY),,patch-check)
	$(call require_tests,$(VALKEY_TESTS))
	@if [ "$(VALKEY_URL)" = "redis://localhost:6379" ]; then $(TEST_COMPOSE) up -d --wait redis; fi
	DATABASE_URL='sqlite:///tmp/yorishiro.sqlite3?mode=rwc' YORISHIRO_QUEUE_KIND=Redis QUEUE_URL='$(VALKEY_URL)' $(TEST_RUN) $(TEST_SEPARATOR) $(VALKEY_TESTS)

build: build-ce

# Loco commands below run the executable at Cargo's target path.
build-loco-cli: private override BUILD_TOOL = cargo
build-ce build-loco-cli: patch-check
	$(BUILD_TOOL) build --locked --no-default-features --features community --workspace

build-ee: patch-check
	$(BUILD_TOOL) build --locked --features enterprise --workspace

# Pass task arguments with NAME=<task> and ARGS="key:value".
task: build-loco-cli
	"$(LOCO_CLI)" task $(NAME) $(ARGS)

# Override DATABASE_URL to check a different PostgreSQL database.
doctor: build-loco-cli
	"$(LOCO_CLI)" doctor

migrate: build-loco-cli
	@if [ "$(DATABASE_URL)" = "postgres://yorishiro:yorishiro@localhost:15432/yorishiro" ]; then \
		$(TEST_COMPOSE) up -d --wait testdb; \
	fi
	"$(LOCO_CLI)" db migrate

# Generate SeaORM entity structs from the current schema.
# Uses an isolated disposable PostgreSQL container without touching development databases.
entities: build-loco-cli
	@expected=$$(awk '/^name = "sea-orm-cli"$$/ { getline; gsub(/[^0-9.]/, ""); print; exit }' Cargo.lock); \
	actual=$$(sea-orm-cli --version | awk '{print $$2}'); \
	if [ "$$actual" != "$$expected" ]; then \
		echo "ERROR: make entities requires sea-orm-cli $$expected from Cargo.lock, found $$actual; install the pinned CLI before regenerating" >&2; exit 1; \
	fi
	bash scripts/generate_entities.sh

patch-check:
	python3 patches/loco-rs/verify.py --prepare

# CI also checks the enterprise overlay separately.
check-all: patch-check fmt-check python-lint shell-lint edition-boundary-check test-location-check check-ce clippy-ce

check-all-ee: patch-check fmt-check python-lint shell-lint edition-boundary-check test-location-check check-ee clippy-ee

package-docker-check:
	@test -n "$(IMAGE)" || { echo 'IMAGE is required' >&2; exit 2; }
	./.github/packaging/test-docker.sh "$(IMAGE)"

# Local images reuse the release Bake file; the GitHub Actions cache only exists in CI.
BAKE = docker buildx bake -f .github/docker/docker-bake.hcl
docker-image:
	IMAGE=$(or $(IMAGE),yorishiro) TAG=$(or $(TAG),local) EDITION=$(EDITION) $(BAKE) --load app

# Packages the release binaries in dist-binary/ce and dist-binary/ee (each holding `yorishiro`) for one architecture, e.g. `make docker-release ARCH=arm64`.
docker-release:
	$(BAKE) release
