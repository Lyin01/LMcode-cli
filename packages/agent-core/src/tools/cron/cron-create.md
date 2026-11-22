Schedule a prompt in the current session (persists across `lm resume`, scoped to this session).

Uses standard 5-field cron in the user's **local timezone** (`min hour dom month dow`, e.g. `0 9 * * 1-5` = weekdays 9am local).

- **One-shot (`recurring: false`)**: pin `min hour dom month *` for "remind me at X" / single deadlines; fires once then auto-deletes.
- **Recurring (`recurring: true`, default)**: for periodic checks ("every 5 min" = `*/5 * * * *`, hourly = `7 * * * *`).
- **Avoid `:00` / `:30` when approximate**: nudge to an off-round minute (e.g. `57 8 * * *` or `3 9 * * *`) unless the user asked for an exact sharp time.
- **Delivery**: fires arrive in a `<cron-fire jobId="..." cron="..." recurring="..." coalescedCount="N" stale="...">` envelope. Missed offline fires coalesce into one delivery (`coalescedCount > 1` -> check latest state once). Recurring jobs older than 7 days fire one final time with `stale="true"` and auto-delete; call `CronCreate` again to renew.
- **Returns**: `id` (8-hex, pass to `CronDelete`), `humanSchedule`, `recurring`, `nextFireAt`.
