---
title: Render Interactive Reports
description: Compile traceshow Markdown reports into self-contained HTML backed by verified indexed evidence.
---

# Render Interactive Reports

`trace-index render` compiles a `traceshow` Markdown document into a single self-contained, offline-readable HTML report. Narrative structure and conclusions live in the source document; every cited fact (tool arguments, outputs, timestamps, Session identity, and physical Record verification) is resolved directly from the read-only index and verified source files.

## Quick start

Scaffold a starter document from any indexed Session, edit it into a narrative, validate references with `--check`, and compile to HTML:

```sh
trace-index render --from-session 1 -o report.mdx
trace-index render report.mdx --check
trace-index render report.mdx -o report.html --force
```

Add `--open` to launch the generated HTML in the default browser, or `--manifest report.manifest.json` to emit an independent JSON provenance sidecar alongside the embedded manifest.

## Frontmatter

Optional TOML frontmatter delimited by `+++` sets document metadata:

```toml
+++
title = "Service Timeout Investigation"
subtitle = "Multi-session evidence summary"
author = "investigator"
timezone = "+08:00"
theme = "auto" # auto | light | dark
+++
```

`--title` and `--timezone` on the command line override frontmatter values. Supported `--timezone` values are `local`, `utc`, or fixed UTC offsets such as `+08:00` or `-05:00`.

## Components

Only registered `traceshow` PascalCase tags are interpreted; fenced code blocks, indented code blocks, and inline code spans pass through unchanged. Unknown PascalCase tags with component-style attributes (`={...}` or `="..."`) fail compilation; bare tags in prose (such as `<Result>`) render literally with a warning (`--strict` promotes warnings to errors; escape with `\<Tag>` or backticks to silence).

### `<Claim>`

Highlights a conclusion or hypothesis card with clickable links to supporting evidence cards.

```mdx
<Claim id="root-cause" status="confirmed" title="Connection pool limit exceeded" items={[10]} records={[20]}>
Logs show repeated wait timeouts before the worker restarted.
</Claim>
```

- `title` (required): Card heading.
- `status` (optional, default `confirmed`): `confirmed`, `refuted`, `warning`, or `open`.
- `id` (optional): Explicit anchor slug (`claim-<id>`).
- `items={[int, ...]}` / `records={[int, ...]}` (optional): Evidence chips that scroll to and expand matching cards in the report (targets without a matching card display as `(not expanded)`).

### `<Fold>`

Collapsible container for grouping prose, tables, and evidence cards.

```mdx
<Fold title="Step 2: Inspect configuration" badge="Session 1" open={false}>
<TraceItem id={10} label="Inspect service logs" match="ERROR" />
</Fold>
```

### `<TraceItem>`

Renders one indexed `items.item_id` from the public SQL views (`items`, `blobs`, `sessions`, `loops`).

```mdx
<TraceItem
  id={10}
  label="Run diagnostic command"
  paired={true}
  outputRecords={[20]}
  match="timeout"
  highlightLines="4-8"
  open={false}
/>
```

- Reads published `blobs.text` only; when `full_bytes` exceeds the published byte length, the card displays a truncation banner pointing to `<TraceRecord>` for raw source access.
- For `agent.tool_call` and `agent.tool_call.shell`, `paired={true}` (default) automatically attaches correlated `tool.output` items.
- `outputRecords={[int, ...]}` explicitly attaches physical `records.record_id` panels when additional raw records are needed.
- `match="..."` highlights matching substrings; `highlightLines="1-3,10"` highlights 1-based line ranges within the published text.

### `<TraceRecord>`

Renders one physical `records.record_id` verified against its source byte range and BLAKE3 fingerprint.

```mdx
<TraceRecord id={20} pointer="/content" label="Raw command output" match="timeout" open />
```

- `pointer` (optional): RFC 6901 JSON Pointer (such as `"/content"`). String targets render as plain/terminal text; objects and arrays render as formatted JSON with a wrap toggle.

### `<TraceRef>`

Inline clickable evidence chip inside normal Markdown prose:

```mdx
After running <TraceRef id={10} />, the raw output appeared in <TraceRef record={20} label="raw output" />.
```

### `<TraceContext>`

Compile-time macro that expands into a `<Fold>` containing ordered `<TraceItem>` cards:

```mdx
<TraceContext around={10} window={3} label="Neighborhood around key call" />
<TraceContext session={1} loop={0} roles="conversation,tools" label="Loop 0 timeline" />
```

- Accepts either `around={item_id}` (with optional `window`, default `3`) or `session={session_id}` (with optional `loop`, `fromLoop`, `toLoop`).
- `roles` accepts canonical semantic role names or the aliases `conversation`, `tools`, and `all`.

### `<TraceTable>`

Executes one read-only SQL template from `query template list` and embeds both the bounded table and its resolved SQL, bound parameters, and row count in the provenance manifest:

```mdx
<TraceTable template="shell-calls" params="session=1" label="Commands executed" />
```

- `params` accepts `"key=value,key2=value2"` or JSX object syntax `params={{key: "value"}}`.

## Verification, determinism, and printing

- `--check` parses the document and verifies all database references without reading physical trace files or writing HTML (exit `0` when valid; exit `1` when error findings exist; warnings exit `0` unless `--strict` is passed).
- During rendering, physical source files are BLAKE3-verified by default (disable with `--no-verify`). The report header reports exact `verified/total_cited` counts and lists any missing or mismatched sources in a collapsible audit table.
- Pass `--no-timestamp` or set `SOURCE_DATE_EPOCH` for reproducible HTML output.
- Built-in `@media print` rules and `beforeprint` handlers expand collapsed details automatically when printing or exporting to PDF.
