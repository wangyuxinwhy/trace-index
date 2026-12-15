---
title: Output Contract
description: Compact JSON, Markdown docs, stderr, and process exit codes.
---

# Output Contract

Machine-readable commands write one compact JSON envelope followed by one newline to stdout. The result is under `data`; fields documented as optional can be omitted.

`docs get` writes Markdown by default (`--list-sections` lists headings and `--section <HEADING>` extracts matching sections without printing the full page). `--output json` returns the document or section list in the same JSON envelope.

`query run` and `query template run` write the JSON envelope by default (`--format json`) and also support `--format tsv` for tab-separated tabular output on stdout (detailed under [Bounded query results](#bounded-query-results)). `query template run --render` opens the index read-only to resolve typed parameters without executing the SQL, returning a JSON envelope containing `template`, `origin`, `sql`, `params`, `default_limit`, and optional `resolved`.

Process and stream behavior:

- Success exits 0 and writes the result to stdout.
- A command-shape or Clap argument error exits 2 and writes usage to stderr.
- A runtime error normally exits 1, writes a diagnostic to stderr, and leaves stdout empty.
- `config check` returns its complete read-only findings on stdout (including configured roots, database path ancestry, existing database Storage Format compatibility, metadata store, and user SQL templates). Error issues make `valid=false` and exit 1; Warning-only reports exit 0 even when `configured_sync_ready=false` because positional `index sync PATHS...` remains valid.
- `index sync` returns the complete synchronization report on stdout and exits 1 when some Sources fail to read, decode, or index, so callers can inspect both the successful and failed Source results.

`index sync` emits progress on stderr (`--progress auto|human|ndjson|off`), and `index watch run` emits NDJSON lifecycle events on stderr while returning a final JSON summary on stdout at shutdown. Neither writes diagnostics into the stdout JSON envelope.

## Bounded query results

`query run` and `query template run` bound execution time, row count (templates supply a `default_limit` unless `--limit` is passed explicitly), cell size, and serialized row bytes. Their JSON reports include `complete`, optional `incomplete_reason`, optional `hint`, and `cells_truncated`. `complete` states whether every result row was returned; `incomplete_reason` is `row_limit` or `output_budget`. When `complete` is false, `hint` explains why only part of the result was returned and suggests a next query shape. An incomplete report is a successful bounded observation, not an exhaustive result.

`cells_truncated` is a separate boundary. A nonzero value means that many returned text or blob cells contain only a UTF-8-safe prefix because they reached `--max-cell-bytes`; the row set can still have `complete=true`. In that case `hint` explains how to retrieve selected values without mistaking prefixes for complete evidence.

When `--format tsv` is passed to `query run` or `query template run`:

- Stdout begins with a header row of `SELECT` column names in projection order (even when zero rows match), followed by one physical line per returned row. Template JSON envelope fields (`template`, `origin`, `resolved`) are omitted in TSV mode.
- Column names and cell strings escape `\`, tab (`\t`), LF (`\n`), and CR (`\r`) as `\\`, `\t`, `\n`, and `\r` (not RFC 4180 quoting), so every line keeps `columns - 1` tab delimiters. Note that JSON strings selected as text cells will have their backslashes escaped a second time.
- SQL `NULL` and empty string `""` both render as an empty field; use `--format json` or explicit SQL (`IS NULL`, `COALESCE`) when distinguishing absent values from empty strings matters.
- SQLite `BLOB` cells serialize as compact JSON (`{"byte_length":...,"encoding":"hex","value":"..."}`) and are then TSV-escaped.
- `--max-output-bytes` is enforced against the internal JSON row representation before TSV formatting, so `output_budget` can trigger before stdout reaches `--max-output-bytes`.
- Stderr remains empty when `complete=true` and `cells_truncated=0`. When the result is incomplete (`row_limit` or `output_budget`) or any cell was truncated, a `notice: ...` line carrying the reason, counts, and recovery hint is written to stderr while exit status remains 0. Keep stderr separate when piping stdout into a TSV parser, and do not silently discard it.

Public values preserve their declared representation. `records.content_range`, nested Session attributes, `source_ids`, `loops.end`, `items.record_ids`, and `items.semantic` are JSON values returned through ordinary SQL cells. Top-level Semantic text is represented inside `items.semantic` by `{blob_id}`; `blobs.text`, `blobs.full_bytes`, and `blobs.estimated_tokens` are ordinary columns read only when the query joins that access relation.

## Physical materialization

Large Record values and inline media appear as structured references. An Asset reference is `<record-id>#<json-pointer>`, where the Record id is `records.record_id`. Byte-exact Record bytes and decoded Assets are written only by explicit export or extraction commands. Those commands refuse to overwrite an existing destination unless `--force` is supplied.

`record verify <ID>` reports `verified`, `source_missing`, `source_short`, or `hash_mismatch` in its result; passing multiple IDs or `--all` returns a batch summary (`total`, `verified`, `failed`, `results`) sharing the same verifier. A verification finding is returned as data: a missing or changed Source does not erase already indexed facts. Read or decompression failures are command errors. Export and Asset access still require the underlying Record bytes to be present and match their indexed fingerprint.

## Index status reports

`trace-index index status` opens the selected database read-only and returns a compact JSON object under `data` with the following top-level fields:

- `database`: display path of the inspected SQLite index.
- `storage_format`: integer Storage Format version of the database.
- `indexing_policy` (optional): database-wide `max_indexed_record_bytes` and `max_published_text_bytes` policy once established; omitted on an uninitialized database.
- `sources`: total number of indexed Sources.
- `source_bytes`: sum of on-disk Source sizes in bytes.
- `indexed_bytes`: sum of decoded JSONL bytes indexed across Sources.
- `incomplete_sources`: number of indexed Sources whose recorded synchronization status is not `complete` (for example, trailing partial lines).
- `stale_projection_sources` (optional): count of indexed Sources whose stored `projection_revision` differs from the current binary's Adapter revision; omitted when zero. Running ordinary `trace-index index sync` automatically re-projects stale Sources without requiring `--rebuild`.
- `watch`: live `index watch` lock state and user-level OS service installation status for this database.
- `update` (optional): compact cached release-update notice when a newer version is known and passive checks are enabled; omitted otherwise.
- `observed_roles` (optional): per-`semantic_role` item counts and producing Adapters observed in the corpus; omitted when the index has no Items.

## Synchronization reports

`index sync` reports the database-wide `indexing_policy` used to publish facts and physical and domain writes under `metrics.writes`: `records`, `sessions`, `loops`, and `items`. `index status` returns the stored policy when one has been established. A changed Source can cause its domain projection to be replaced in full even when only a small physical suffix was appended, so domain write counts need not match `indexed_records`.

`source_bytes` and per-Source `file_size` count bytes on disk. `processed_bytes`, `fingerprint_bytes`, and `indexed_bytes` (both top-level and per-Source) count bytes in the decoded JSONL stream. The decoded counts can exceed the on-disk size of a compressed Source.

`metrics.phases_ms` partitions elapsed time across discovery, preparation, clearing, reading, projection, persistence, fingerprinting, commit, secondary-index work, and an unattributed residual. `metrics.persist_ms` is operational telemetry for current write sites. The names below describe implementation work; they do not add domain objects.

<!-- generated: persist-sites — run `UPDATE_DOCS=1 cargo test generated_documentation` to refresh -->

`item_search`, `items`, `loops`, `other`, `sessions`, `trace_records`

<!-- /generated -->
