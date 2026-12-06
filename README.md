# Trace Index

Trace Index is a local, bounded-memory query plane for Agent trace files. It indexes Codex, Pi, Claude Code, Antigravity CLI, DeepSeek Harness (DSH), TraeX, WorkBuddy, and legacy Kimi CLI JSONL traces into a source-traceable, read-only SQL surface while preserving the path back to the original Records.

[Documentation](https://wangyuxinwhy.github.io/trace-index/) · [Start here](https://wangyuxinwhy.github.io/trace-index/start-here) · [Install](https://wangyuxinwhy.github.io/trace-index/how-to/install)

## Design highlights

- **Source-traceable, read-only SQL plane**: Every projected `Item` cites its physical `record_ids` with byte ranges and BLAKE3 fingerprints (`record verify`), so any finding can be audited back to raw JSONL or `.zstd` source bytes. Read commands never mutate or implicitly synchronize the index.
- **Incremental indexing across 8 Runtimes**: Streams JSONL Records from `codex`, `pi`, `claude`, `antigravity`, `dsh`, `traex`, `workbuddy`, and `kimi` under explicit record/text byte limits, lock-free incremental sync, and opt-in OS-native `index watch` (`LaunchAgent` / `systemd --user`).
- **Cross-runtime semantics without fabricating facts**: Projects heterogeneous trace formats into 17 canonical `semantic.role` values with explicit `structural` vs `heuristic` evidence strength, demand-loaded `blobs` (join text only when reading text), normalized token `usage`, and Tree-sitter parsed shell invocations (`shell-calls`).
- **9 zero-interpolation built-in SQL templates**: Ready-to-use workflows (`recent-sessions`, `search-sessions`, `search-items`, `search-tool-outputs`, `session-loops`, `session-transcript`, `item-context`, `read-items`, `shell-calls`) backed by native SQLite parameter binding, human-readable UTC timestamps, bounded previews, and regression-tested query plans.
- **Binary-first AgentAX & self-healing CLI**: `trace-index --help` serves as a single, version-matched bootstrap screen (conceptual model, built-in templates, exact public table columns, 17 roles, and investigation defaults) paired with a ~1.7 KB thin `SKILL.md` entry point, `--format tsv`, piped stdin / `--sql`, inline schema-aware SQL error hints, bundled docs, and SHA-256 verified `trace-index update`.

## Install

Install from crates.io when a Rust toolchain is available:

```bash
cargo install trace-index --version 0.8.0 --locked
```

Or install a verified prebuilt binary on Apple Silicon macOS, Intel macOS, or x86-64 Linux:

```bash
curl --proto '=https' --tlsv1.2 -fsSL \
  'https://github.com/wangyuxinwhy/trace-index/releases/latest/download/install.sh' | sh
```

Upgrade an existing release binary in place with SHA-256 verification:

```bash
trace-index update --check
trace-index update
```

## Start in 60 seconds

Create a configuration and enable the trace roots you want to index:

```bash
trace-index config init --discover
trace-index config show
trace-index config check
trace-index index sync
trace-index index status
```

Discover the version-matched domain model, built-in SQL templates, and public columns before querying:

```bash
trace-index --help
trace-index query template run recent-sessions --format tsv
trace-index query template run session-loops -p session=<ID> --format tsv
trace-index query template run search-tool-outputs -p failed_only=true --format tsv
trace-index query run --format tsv \
  "SELECT json_extract(semantic, '$.role') AS role, COUNT(*) AS item_count FROM items GROUP BY role"
```

Read commands never synchronize or mutate the index. Check `index status` for coverage and live `index watch` state, run `index sync` on demand when newly written traces are required, or opt in to `index watch run` / `index watch install`. For the complete first-use walkthrough, see [Start here](https://wangyuxinwhy.github.io/trace-index/start-here).

## For Agents

`trace-index --help` is the canonical, version-matched bootstrap context (conceptual model, all 9 built-in templates, exact public relation columns, 17 semantic roles, and investigation defaults). Export the thin version-matched `SKILL.md` entry point or inspect conditional reference docs directly from the binary:

```bash
trace-index docs get skill
trace-index query template show <NAME>
trace-index docs list
trace-index docs get how-to/query-evidence
trace-index docs get how-to/search-literals
trace-index schema get items --compact
```

The documentation website also publishes `llms.txt`, `llms-full.txt`, and a Markdown representation of every page.

## Development

```bash
cargo fmt --check
cargo test --all-targets
cargo clippy --all-targets --all-features -- -D warnings
RUSTDOCFLAGS='-D warnings' cargo doc --no-deps --document-private-items --locked
npm ci
npm run docs:build
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the public contract and verification expectations.

## Acknowledgments

- **chenpeirong.hsq** (`chenpr.hsq@gmail.com`) — DeepSeek Harness (`dsh`) v4, TraeX (`traex`), and WorkBuddy (`workbuddy`) trace adapters and tests.
