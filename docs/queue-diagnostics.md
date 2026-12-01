# Queue job diagnostics

Run `yorishiro task inspect_queue_job job_id:<lifecycle-uuid>` with your deployment configuration.
The output shows the job's durable lifecycle without printing its payload.
The command records an operator audit event.

Queue-start latency is the time from durable acceptance to the first worker admission.
It includes time in the dispatch outbox and time waiting for capacity.
Retries and lease recovery update the current attempt timestamps and preserve the first admission timestamp.
Older jobs whose first admission is unknown retain an empty value.

With enterprise plan policy enabled at acceptance, the recorded Pro and Team plans have start objectives of 60 and 15 seconds respectively.
`met` and `missed` describe an observed first admission.
`overdue` identifies an accepted job still waiting past its objective; `unobserved` includes cancellations before admission and older jobs with incomplete timestamps.
Jobs without an objective report `not_applicable`.

`queue_provider` shows connectivity; `target_declared` shows deployment configuration.
An active or expired lease describes the observed job, and `unknown` does not confirm whether a worker is serving the target.
`capacity` compares live lifecycle leases against the recorded concurrency limit.
`below_recorded_limit` leaves open whether a consumer is available, and `unknown` indicates that the job has no usable limit or concurrency key.

If `published_at` is empty, check the provider and run `yorishiro task recover_worker_dispatches` after restoring it.
This replays eligible outbox entries to their original target.
If the job is published and still waiting, check the worker logs and restart a consumer that serves the recorded `dispatch_target`, including its `worker-target:` or `job-target:` prefix.
The command does not move accepted work to a different target.
