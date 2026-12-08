---
name: trace-index
description: Query indexed agent traces with trace-index when investigating sessions, agent work, tool use, or physical source evidence.
---

# Trace Index

<!-- generated: skill-version — run `UPDATE_DOCS=1 cargo test generated_documentation` to refresh -->

> Version contract: written for `trace-index 0.8.0`. If `trace-index --version` differs, follow the installed binary's `--help` and refresh this skill with `trace-index docs get skill`.

<!-- /generated -->

Read-only, source-traceable SQL query plane for indexed agent traces. Trace Index returns facts and provenance; interpret them yourself.

## Entry point

At the start of a trace-analysis task, run `trace-index --help` once. That single screen is the version-matched bootstrap contract for the installed binary: it lists all built-in SQL templates, public relations and columns, the conceptual model, the `semantic.role` vocabulary, query/investigation defaults, and operational boundaries.
Use that screen to confirm optional commands from this external Skill, including when the version strings agree.

- Prefer built-in SQL templates (`trace-index query template run <NAME> -p key=value --format tsv`) before writing custom SQL.
- Reads never mutate or synchronize the index—query directly by default, check `trace-index index status` for coverage, freshness, and live `index watch` state, and run `index sync` only when newly written traces are required.
- For first-time setup (`config init`, `config check`, initial `index sync`), read `trace-index docs get start-here`.
- Use `<noun> --help`, `query template show <NAME>`, `schema get <RELATION>... --compact`, and `docs get <TOPIC> --list-sections / --section "<HEADING>"` only when deeper command, SQL, or runtime details are needed.

When a task encounters a missing capability or explicitly asks about upgrades, inspect `trace-index schema capabilities` offline. If published support is needed, use `trace-index update --check --cached --capability <ID>` or `--runtime <NAME>`; `--refresh` fetches again. `data.requested_support` distinguishes installed, published, and unknown support. Recommend `data.recommended_version` when present. This explicit check may contact the release source and write the update cache. Routine trace analysis needs no update check. Upgrade only when requested.
