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

- On first use per session, run `trace-index update --check --cached` with the task's configuration unless the task must stay offline. Continue if checking is unavailable, disabled, or unsupported. Add `--capability <ID>` or `--runtime <NAME>` when the task requires one. If a required capability is missing, retry the check once with `--refresh`.
- Use `trace-index schema capabilities` to check installed capabilities offline. For a task requirement, read `data.requested_support` for installed support, latest-release support, and the first verified release when available. Recommend an upgrade when `data.recommended_version` is present.
- If `data.should_notify` is true, run `trace-index update --claim <VERSION>` for the reported latest version. Show the notice promptly and only when `data.claimed` is true. Briefly tell the user what matched and include the reported upgrade command if present. After delivery, run `trace-index update --acknowledge <VERSION> --claim-token <TOKEN>` with the returned claim token. Keep the same executable, release source, and update cache across these calls. Use task support and matching changes to explain a missing capability even after acknowledgement. Upgrade only when requested.
- Prefer built-in SQL templates (`trace-index query template run <NAME> -p key=value --format tsv`) before writing custom SQL.
- Reads never mutate or synchronize the index—query directly by default, check `trace-index index status` for coverage, freshness, and live `index watch` state, and run `index sync` only when newly written traces are required.
- For first-time setup (`config init`, `config check`, initial `index sync`), read `trace-index docs get start-here`.
- Use `<noun> --help`, `query template show <NAME>`, `schema get <RELATION>... --compact`, and `docs get <TOPIC> --list-sections / --section "<HEADING>"` only when deeper command, SQL, or runtime details are needed.
