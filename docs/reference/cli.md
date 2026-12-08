---
title: CLI Reference
description: Stable command tree and capability boundaries.
---

# CLI Reference

Every command in the current binary, and what each one does:

The first `trace-index --help` screen establishes the complete prerequisite model and query boundary an Agent needs before choosing a command. Progressive disclosure starts after that point: noun and verb Help own exact arguments, defaults, limits, side effects, and the smallest command-specific example; bundled How-to pages own conditional workflows such as text search, shell analysis, configuration precedence, and physical export.

<!-- generated: cli-table — run `UPDATE_DOCS=1 cargo test generated_documentation` to refresh -->

| Command | What it does |
| --- | --- |
| `session` | Store and read caller-defined Session data, independent of trace indexing |
| `session metadata` | Associate a Session with arbitrary caller-defined JSON (no business schema) |
| `session metadata set` | Replace the whole JSON document; no merge, history or implicit index sync |
| `session metadata get` | Read one whole document and its version; absence is found=false, JSON null is found=true |
| `session metadata delete` | Remove the association, retaining its version; does not delete trace or index data |
| `docs` | Read documentation bundled with the current CLI |
| `docs list` | List bundled documentation topics |
| `docs get` | Get one documentation topic |
| `docs search` | Search bundled documentation topics |
| `config` | Initialize and inspect trace-index configuration |
| `config init` | Create a new configuration file without overwriting an existing one |
| `config show` | Show resolved configuration values and their origins |
| `config check` | Validate configuration and configured root readiness without mutation |
| `index` | Maintain and inspect the current trace index |
| `index sync` | Incrementally index supported Agent trace files or directories |
| `index status` | Show index coverage, parse status, source freshness, and live watch status |
| `index watch` | Keep the index fresh via opt-in event-driven watching and user OS services |
| `index watch run` | Run a foreground event-driven watcher for configured roots or explicit paths |
| `index watch status` | Inspect live watcher and user OS service status without mutating anything |
| `index watch install` | Install and start an opt-in user OS service (launchd / systemd --user) for this database |
| `index watch uninstall` | Stop and remove the user OS service installed for this database |
| `schema` | Describe the public SQL query contract and compiled capabilities |
| `schema list` | List public SQL relations and their descriptions |
| `schema capabilities` | List compiled query templates, Runtimes, and features without opening an index |
| `schema get` | Get one or more public SQL relations' schemas |
| `query` | Execute one bounded read-only SQL statement against public relations |
| `query run` | Run one bounded read-only SQL statement |
| `query template` | Discover, inspect, render, or run named read-only SQL templates |
| `query template list` | List built-in and configured user SQL templates without opening the database |
| `query template show` | Show one SQL template's parameters and source SQL without opening the database |
| `query template run` | Render or execute one named SQL template with typed parameter binding |
| `record` | Inspect, verify, or export physical JSONL records |
| `record inspect` | Verify and inspect one display-safe source-backed Record representation |
| `record verify` | Verify one or more Records against their original source bytes |
| `record export` | Write one byte-exact verified Record to a file |
| `asset` | Extract inline media referenced by Records |
| `asset extract` | Decode one inline asset and write it to a file |
| `render` | Compile a traceshow Markdown report into a self-contained HTML file |
| `update` | Check for updates or self-update the trace-index binary from published releases |

<!-- /generated -->

Use `trace-index --help`, `trace-index <noun> --help`, and `trace-index <noun> <verb> --help` for version-matched concepts and command details.

`docs`, `config`, `schema`, `query template list`, `query template show`, `index watch status`, `session metadata`, and `update` can operate without opening the index. `index sync` and `index watch run` write the trace index; `index watch install/uninstall` manage an opt-in user-level OS service; `session metadata set/delete` write the independent caller-owned metadata store. Queries (including `query template run`) open the selected index and metadata store read-only. See [Session Metadata](../how-to/session-metadata.md) for whole-document replacement and version checks.

`update` in upgrade mode can replace the current executable. `update --check`
only inspects release information and may write a local cache. Add `--cached`
for an on-demand capability lookup when a task encounters missing support or
explicitly asks about upgrades. It reuses the 24-hour update cache and honors
passive-check opt-outs; `--refresh` bypasses the cache. Routine trace queries
need no update check. See `trace-index update --help` for arguments and defaults.

`schema capabilities` lists the binary's built-in templates, Runtimes, and
feature IDs offline. Use `query template list` to discover configured templates.
Use exact IDs in update checks. Published IDs appear in the capabilities section
of `<release base URL>/latest/download/manifest.json`, and Runtime keys appear
in [Supported Traces](supported-traces.md).

For a requested capability or Runtime, `data.requested_support` reports
`installed`, `latest_release`, and the earliest version backed by published
evidence when available (`first_verified_release`). A null `latest_release`
means support is unknown. Use `data.recommended_version` for version advice.

The CLI does not replace SQL with opaque ad-hoc subcommands: named SQL templates under `query template` remain transparent SQL statements inspectable via `show` and `--render`. Any new command must establish a safety or side-effect boundary, expose a capability SQL cannot reliably express, or be justified by repeated experiments.
