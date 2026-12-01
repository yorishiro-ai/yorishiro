# Verify entity data before resuming a cutover

After stopping intake and draining the source, keep the source in `full_lock` and run:

```sh
yorishiro task cutover_entities mode:snapshot manifest:/secure/path/entities.json
```

The manifest records entity IDs and SHA-256 digests.
It contains no entity bodies and the command refuses to overwrite an existing manifest.
Keep the manifest in a directory accessible only to operators.

After transfer, use the target deployment's configuration and keep it in `full_lock`.

```sh
yorishiro task cutover_entities mode:verify manifest:/secure/path/entities.json
```

All three result lists must be empty: `missing`, `extra`, and `mismatched`.
Object key order and equivalent decimal spellings do not affect the digest; array order does.
Timestamps are compared at PostgreSQL's microsecond precision.

On failure, leave the target locked, preserve the source, and investigate the reported IDs.
This check covers entity attributes and does not certify the transfer of other tables or the queue.
