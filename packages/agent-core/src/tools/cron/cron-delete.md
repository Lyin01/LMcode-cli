Cancel a scheduled cron job by its 8-hex `id` (from `CronCreate` or `CronList`). Irreversible.

Stops recurring jobs immediately or cancels a pending one-shot. Unknown or already-fired ids return an error — call `CronList` if unsure of live ids. To renew a stale recurring job, call `CronCreate` directly instead.
