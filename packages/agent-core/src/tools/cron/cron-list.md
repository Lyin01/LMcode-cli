List all cron jobs (recurring and one-shot) scheduled in this session. Read-only and safe in plan mode.

Returns per job (separated by `---`): `id` (8-hex, for `CronDelete`), `cron`, `humanSchedule`, `prompt` (truncated to 200 bytes), `nextFireAt` (post-jitter ISO timestamp), `recurring`, `ageDays`, and `stale` (`true` once a recurring job exceeds 7 days — re-create with `CronCreate` if still wanted). Call this after compaction or whenever unsure which job ids are live.
