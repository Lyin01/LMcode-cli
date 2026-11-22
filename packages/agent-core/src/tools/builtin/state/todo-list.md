Maintain a structured TODO list for multi-step tasks, plans, investigations, and prompts with many explicit requirements (coding, direct answers, writing, debugging, or reasoning).

- **Track requirements**: capture acceptance criteria, constraints, exclusions, named files, output shape, parenthetical clauses, capability/visibility/control constraints, observable/control details, and edge cases as separate items. Skip for trivial 1–2 tool-call answers.
- **Modes**: `todos: [...]` replaces the list (`pending` | `in_progress` | `done`, one `in_progress` at a time); omit `todos` for query mode; `todos: []` clears the list.
- **Avoid churn:** do not re-call when nothing meaningful has changed — update only after real progress; use query mode first if unsure; if blocked, tell the user instead of re-ordering todos.
- Before the final answer on detailed tasks, review the list so every explicit requirement is completed or called out.
