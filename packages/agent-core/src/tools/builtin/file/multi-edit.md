Apply multiple exact string replacements to a single file in one **atomic** call.

- Prefer over repeated `Edit` calls on the same file (collapses round-trips); use `Edit` for one change, `Write` to create/overwrite, and parallel calls across different files.
- `edits` run in order in memory against each prior result. If ANY edit fails (missing or ambiguous `old_string` without `replace_all`), nothing is written and the error names the failing edit.
- Same matching rules as `Edit`: copy `old_string` verbatim from Read output without line-number prefixes; must be unique unless `replace_all=true`; pure CRLF files show LF and save as CRLF; pass `anchor` from the latest Read to guard against concurrent changes.
