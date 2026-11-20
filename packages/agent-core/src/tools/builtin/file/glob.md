Find files (and optionally directories) by glob pattern, sorted by modification time (most recent first).

Good patterns:
- `*.ts` — files in the current directory matching an extension
- `**/*.py` — recursive search anchored by an extension or filename pattern (`**/*config*`)
- `src/**/*.ts` — recursive with a subdirectory anchor and extension
- `test_*.py` — files whose name starts with a literal prefix
- `*.{ts,tsx}` — brace expansion is supported and matches every alternative in one call (also `{src,test}/**/*.ts`)

Rejected patterns (pure wildcards — nothing bounds the result set):
- `**`, `**/*`, `**/`, `*/*` — pure wildcards. Add an extension, filename substring, or subdirectory to give the walk a concrete target.

Large-directory warning — avoid recursing into dependency/build output even with an anchor:
- `node_modules/**/*.js`, `.venv/**/*.py`, `__pycache__/**`, `target/**` all match technically but
  typically produce thousands of results that truncate at the match cap and waste the caller context.
  Prefer specific subpaths like `node_modules/react/src/**/*.js`.