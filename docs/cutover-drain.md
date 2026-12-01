# Check application work before a database cutover

1. On the source deployment, run `yorishiro task maintenance mode:read_only reason:database-cutover` to reject writes with `423` and `Retry-After`.
2. Stop schedulers and other producers from starting new work, then set `mode:full_lock` with the same task.
   Read-only mode still allows semantic searches to enqueue query work.
   Full lock answers other API requests with `503` and `Retry-After`.
   The health and readiness endpoints remain available.
   Allow requests admitted before the lock to finish before checking the drain.
3. Keep the dispatch relay, source queue, and workers serving their existing targets.
   Run `yorishiro task cutover_drain_status timeout_seconds:120` using the source configuration.
   Omit the timeout for a single check.
4. A zero exit status confirms that the application snapshot has no queued, running, or retrying lifecycle jobs, pending query embeddings, or unpublished legacy dispatches.
   Also check the queue provider for scheduled or processing deliveries before stopping workers.
   An application count of zero alone cannot certify the provider queue is empty.

If the command fails or times out, keep the source queue and workers available and check the reported counts.
Restore unavailable workers on their original targets before retrying.
The check does not change maintenance mode or queue state.
If abandoning the cutover before any switch, restore the source producers and return the source to `mode:off` when it is ready to accept work.

## Check the queue provider

Run the check against the source queue database, which can differ from the application database.
For PostgreSQL use `pg_loco_queue`; for SQLite use `sqlt_loco_queue`.
Every nonterminal status must have a count of zero, including jobs scheduled for later.

```sql
SELECT status, count(*)
FROM pg_loco_queue
WHERE status NOT IN ('completed', 'failed', 'cancelled')
GROUP BY status;
```

For Valkey, use the database selected by the source `QUEUE_URL`.
Use `SCAN` to completion for `queue:*` and `processing:*`, then check `ZCARD` for each queue key and `SCARD` for each processing key.
Keep the source provider in place if any count is nonzero or the checks cannot complete.
Check a dedicated queue database so that unrelated deployments cannot change the keyspace during drain.
