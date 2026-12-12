# Project Agents and Skills

Reusable OpenCode definitions for work on Vectra. Project definitions live in
`.opencode/` and override global ones with the same ID.

## Layout

```text
.opencode/
├── agents/
│   ├── rust-developer.md     # implement changes (primary or subagent)
│   ├── code-reviewer.md      # read-only review subagent
│   └── protocol-tester.md    # end-to-end protocol verification subagent
└── skills/
    ├── cargo-checks/
    │   ├── SKILL.md
    │   └── scripts/verify.sh
    └── npm-proxy-smoke/
        ├── SKILL.md
        └── scripts/smoke.sh
```

## Conventions

- **Agent IDs** come from the file path: `.opencode/agents/code-reviewer.md`
  has the ID `code-reviewer`. Add `name:` to frontmatter only to override it.
- **Skill IDs** come from the directory: `.opencode/skills/cargo-checks/SKILL.md`
  has the ID `cargo-checks`. Use lowercase kebab-case and keep `name` aligned.
- Agents use V2 frontmatter (`description`, `mode`, `permissions`, `steps`).
  Do not use deprecated V1 fields (`permission`, `tools`, `maxSteps`, ...).
- `permissions` are evaluated in order and the **last matching rule wins**:
  put the broad rule (`*` → `deny`) first, then specific allows.
- Subagents start with fresh context. Their prompt must be self-contained and
  say what evidence to return.
- Skills need a `description` to be advertised to the model; keep it trigger
  oriented (what the skill does and when to use it).
- Supporting files are relative to the `SKILL.md` directory; scripts should
  locate the repository root from `BASH_SOURCE`.
- Config changes apply live; use `/reload` in the TUI if something is stale.

## Invoking

- Reviewer: “Use the code-reviewer subagent on my current changes.”
- Tester: “Use the protocol-tester subagent to run the npm smoke test.”
- Skills: mention `@cargo-checks` or `@npm-proxy-smoke`, or let the model load
  them when the description matches.

## Rules for agents

- Read `AGENTS.md`, `docs/status.md`, and the relevant `docs/*.md` first.
- Keep the project style: compact Axum handlers, `sqlx::query_as` structs,
  short functions, no panics on request paths.
- Migrations are append-only; never rewrite an applied migration.
- `cargo check`, `cargo test` and `cargo clippy` must pass before finishing.
- Do not commit or push unless the user asks.
- Report what changed, what was verified, and what remains.

## References

- Agents: https://opencode.ai/docs/agents
- Skills: https://opencode.ai/docs/skills
- Status: `docs/status.md`
