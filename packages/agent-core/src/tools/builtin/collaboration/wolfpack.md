Spawn multiple independent subagents in parallel for batch work (max 20 items, same `subagent_type`, default `"coder"`).

- Provide `description` (3-5 words), `prompt_template` (substitutes each item per schema placeholder), and `items`.
- Only use when items are fully independent; use separate `Agent` calls when tasks depend on each other.
