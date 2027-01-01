# Loco 1.4.0 upstream bug fixes

## Provenance and application

The verifier generates the Git-ignored `source/` directory from the `loco-rs` 1.4.0 registry archive and the diffs under `patches/`.
Each diff mirrors its upstream path, for example `patches/src/bgworker/pg.rs.patch`.
Run `python3 patches/loco-rs/verify.py --prepare` before direct Cargo commands on a fresh checkout.
Make build/check targets, CI toolchain setup and Docker builds restore it automatically.
The archive SHA-256 matches the registry checksum: `e3e843a8b7e1541611b48dbbc7da4b04681db1166bd2e2d80c774faa97bbfb60`.
The crate's upstream revision is `34fe822243e8dff5420ac1afdde893e165e99b64` in [loco-rs/loco](https://github.com/loco-rs/loco).
Its Apache-2.0 licence remains in `source/LICENSE`.
The upstream files, including their original whitespace and `Cargo.lock`, are retained byte for byte except for the documented diffs.
The `.gitattributes` whitespace exception preserves the unified diff's required context prefixes; the verifier still compares every byte.
`source/Cargo.lock` is archival upstream material, not the application's resolution; builds and audits use the root `Cargo.lock`.
The root `[patch.crates-io]` selects this source for both editions.
The diffs cover only the `with-db` feature, which this application enables: the patched crate does not compile without it.
Upstream's unit tests are not adapted to the changed signatures, because this repository never builds them.

Run `python3 patches/loco-rs/verify.py` to check the pinned archive, apply the diff with no fuzz in a temporary directory, and compare every source file.
The verifier downloads the archive only if it is absent from Cargo's cache.
After an intentional source edit, regenerate the per-file diffs with `python3 patches/loco-rs/verify.py --refresh`, review them, then run the verifier without `--refresh`.
Changing the pinned version requires reviewing these fixes against the new upstream source, not blindly applying the old diff.

## Queue fixes

| ID | Bug in upstream 1.4.0 | Fix | Regression check |
|---|---|---|---|
| LQ-01 | Redis single-job enqueue writes the payload and queue membership separately. | Write both in one Redis transaction. | Enqueue and dispatch tests and Redis topology suites. |
| LQ-02 | Claiming a job does not refresh its processing timestamp, so the reaper can redeliver it immediately. | Atomically claim the unchanged candidate, record `processing` and the claim time, and assign an attempt token. | `redis_claim_refreshes_age_and_fences_reaped_completion_and_failure`. |
| LQ-03 | A reaper or stale worker can overwrite a newer job state. | Atomically compare the record and set membership on reap, and the attempt token on completion or failure. | The LQ-02 test also checks stale success and failure across redelivery. |
| LQ-04 | Persistence errors on completion or failure log the whole job, including import bodies and credentials. | Log only the job ID. | Review the worker diffs. |
| LQ-05 | Queue shutdown stops polling without releasing SQL pools or handlers that hold `AppContext`. | Add `close()`, which clears handlers and closes SQL pools after workers drain. Loco itself does not call it, because its process exits after the drain; the request test teardown does. | `sql_queue_close_releases_pool_and_retained_worker_context` and request teardown. |
| LQ-06 | A new SQLite queue database is created with ten columns and then given `attempts` and `unique_key` by `ALTER TABLE`, so a connection that prepared `SELECT *` between the two steps reads a row of twelve values through ten or eleven column descriptors and panics. | Create the table with every column. The `ALTER` steps stay for databases created by older releases. | `a_new_sqlite_queue_is_created_with_every_column_and_no_alter`. |
| LQ-07 | An idle Redis worker sleeps for a hard-coded second, so a job a caller is waiting for starts hundreds of milliseconds late. | Enqueue pushes a wake token in the same transaction, and an idle worker blocks on it for at most that second. | `an_idle_redis_worker_starts_an_enqueued_job_without_waiting_for_the_poll`. |
| LQ-08 | A retried Redis job always lands on `default`, and a retry interrupted between its two writes leaves the job marked queued but in no queue. | Record the queue of a failed job under `origin:<id>`, and write the status and the queue entry in one script. | `a_retried_redis_job_returns_to_the_queue_it_failed_on`. |

LQ-07 wakes per queue, not per tag: where workers with different tag filters share one queue, a job can still wait for the next poll.
Yorishiro gives each worker target its own queue.

`shutdown()` remains a stop signal.
An embedder that outlives its workers calls `close().await` after `run()` drains them.
The force-quit signal bypasses graceful draining.
These fixes do not make job effects exactly-once: application transactions and idempotence remain necessary.
Do not mix patched and unpatched Redis workers during rollout: drain and replace the worker fleet because unpatched workers do not participate in attempt fencing.

## Startup fixes

`Hooks::configure_start(mode, config)` is an addition to upstream's trait, with a default that changes nothing.
Loco 1.4.0 opens the database and queue connections before an application sees the parsed start mode, so it cannot choose what to connect to by mode.

| ID | Change to upstream 1.4.0 | Where | Regression check |
|---|---|---|---|
| LS-01 | Call `configure_start` with the parsed `StartMode` and a mutable `Config` before any connection opens. | `app.rs` declares the hook. `create_app` in `boot.rs` and the CLI `start` command in `cli.rs` call it. | The worker start tests in `tests/integration/process_roles.rs`. |
| LS-02 | The CLI builds the context once: `boot.rs` splits `open_context` (connections) from `after_context`, and `create_app` from `boot_context`, so `start` no longer creates a second context. | `boot.rs`, `cli.rs`. | The `yorishiro start` tests in `tests/integration/process_roles.rs`. |
| LS-03 | `yorishiro version` prints without loading configuration or opening connections. | `cli.rs`. | `version_does_not_open_the_application_database`. |

A CLI command other than `start` does not call `configure_start`.
Yorishiro uses the hook to select the queues and the consumer role of a worker (`src/workers/start.rs`).

## Removal condition

Replace this override with a published Loco release only when it contains equivalent atomic claim/reaper/completion fencing, payload-safe error logs, atomic enqueue, Redis workers woken by an enqueue, awaited resource cleanup and a startup hook that runs before connections open.
Run the regression tests and the CE/EE queue topologies before deleting the override, source, patch and verifier together.
No upstream issue or accepted upstream fix is implied by these local defect IDs.
