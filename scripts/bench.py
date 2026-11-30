#!/usr/bin/env python3
"""Reproducible multi-dimension benchmark harness for trace-index (Storage Format 5).

Covers Dimensions 1–3 with zero external dependencies and zero LLM cost:
  - Dim 1 (Indexing & Scale): cold bulk sync (wall/elapsed/MB/s/phase breakdown/peak RSS),
    no-op incremental sync, hot single-record append sync (Codex & Antigravity), and
    SQLite `dbstat` storage breakdown (blobs, items, FTS5 `item_search*`, records).
  - Dim 2 (Query & Template Plans): Format 5 core SQL matrix + all 6 built-in templates
    (P50/P95 CLI wall time, TSV output bytes) + automated `EXPLAIN QUERY PLAN` regression
    assertions (guarding against `USE TEMP B-TREE FOR ORDER BY` and missing FTS/index usage).
  - Dim 3 (Deterministic Retrieval & Snippet Quality): gold-standard multi-lingual corpus
    (CJK 2/3/5-char, snake_case/`_`-segments, camelCase, `prefix*`, BM25 rare-vs-boilerplate,
    late-in-blob snippet centering, multi-term snippet fairness, exact `contains`, `exclude_session`)
    reporting Recall, Top-1/MRR, Snippet Hit Rate, and Max-Chars Budget Compliance.

For Dimension 4 (AgentAX End-to-End Efficiency: turns, CLI calls, BPE-aware tokens,
pass rate, and A/B template design evaluation), see `scripts/bench_agentax.py`.

Examples:
    python3 scripts/bench.py --bin ./target/release/trace-index
    python3 scripts/bench.py --suite synthetic --scale medium
    python3 scripts/bench.py --suite retrieval --bin ./target/release/trace-index
    python3 scripts/bench.py --suite live --db ~/.local/share/trace-index/unified-v5.sqlite
    python3 scripts/bench.py --baseline /path/to/old --bin ./target/release/trace-index
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


SCALE_PRESETS: dict[str, tuple[int, int]] = {
    "small": (80, 8),
    "medium": (240, 12),
    "large": (600, 16),
}


QUERY_MATRIX: list[tuple[str, str]] = [
    (
        "recent_requests",
        """
        SELECT item_id, session_id, occurred_at
        FROM items
        WHERE json_extract(semantic, '$.role') = 'human.request'
        ORDER BY occurred_at DESC
        LIMIT 25
        """,
    ),
    (
        "recent_requests_with_blobs",
        """
        SELECT i.item_id, i.session_id, i.occurred_at, substr(b.text, 1, 120) AS preview
        FROM items i
        LEFT JOIN blobs b ON b.blob_id = json_extract(i.semantic, '$.value.text.blob_id')
        WHERE json_extract(i.semantic, '$.role') = 'human.request'
        ORDER BY i.occurred_at DESC
        LIMIT 25
        """,
    ),
    (
        "reverse_join_call_to_output",
        """
        SELECT c.item_id AS call_id, o.item_id AS output_id,
               json_extract(o.semantic, '$.value.exit_code') AS exit_code
        FROM items c
        JOIN items o ON json_extract(o.semantic, '$.value.call_item_id') = +c.item_id
        WHERE json_extract(c.semantic, '$.role') = 'agent.tool_call.shell'
          AND json_extract(o.semantic, '$.role') = 'tool.output'
        ORDER BY c.occurred_at DESC
        LIMIT 20
        """,
    ),
    (
        "failed_shell_output_to_call",
        """
        SELECT o.item_id AS output_id, c.item_id AS call_id,
               json_extract(c.semantic, '$.value.tool_name') AS tool_name
        FROM items o
        JOIN items c ON c.item_id = json_extract(o.semantic, '$.value.call_item_id')
        WHERE json_extract(o.semantic, '$.role') = 'tool.output'
          AND (json_extract(o.semantic, '$.value.failed') = 1
               OR json_extract(o.semantic, '$.value.exit_code') != 0)
        ORDER BY o.occurred_at DESC
        LIMIT 20
        """,
    ),
    (
        "tool_name_filter",
        """
        SELECT item_id, session_id, occurred_at
        FROM items
        WHERE json_extract(semantic, '$.value.tool_name') = 'exec_command'
        ORDER BY occurred_at DESC
        LIMIT 25
        """,
    ),
    (
        "fts_cjk",
        """
        SELECT i.item_id, i.session_id, bm25(item_search) AS rank
        FROM item_search(search_query('索引 优化')) AS fts
        JOIN items i ON i.item_id = fts.rowid
        ORDER BY rank
        LIMIT 25
        """,
    ),
    (
        "fts_identifier_snake",
        """
        SELECT i.item_id, i.session_id, bm25(item_search) AS rank
        FROM item_search(search_query('sync_session')) AS fts
        JOIN items i ON i.item_id = fts.rowid
        ORDER BY rank
        LIMIT 25
        """,
    ),
    (
        "fts_identifier_prefix",
        """
        SELECT i.item_id, i.session_id, bm25(item_search) AS rank
        FROM item_search(search_query('persist*')) AS fts
        JOIN items i ON i.item_id = fts.rowid
        ORDER BY rank
        LIMIT 25
        """,
    ),
    (
        "fts_with_snippet",
        """
        SELECT i.item_id, i.session_id,
               search_snippet(b.text, 'persist_diff', 200) AS preview
        FROM item_search(search_query('persist_diff')) AS fts
        JOIN items i ON i.item_id = fts.rowid
        LEFT JOIN blobs b ON b.blob_id = COALESCE(
            json_extract(i.semantic, '$.value.text.blob_id'),
            json_extract(i.semantic, '$.value.summary.blob_id')
        )
        ORDER BY fts.rank
        LIMIT 25
        """,
    ),
    (
        "session_list_recent",
        """
        SELECT session_id, runtime, native_id, created_at
        FROM sessions
        ORDER BY created_at DESC
        LIMIT 25
        """,
    ),
    (
        "count_items_by_role",
        """
        SELECT json_extract(semantic, '$.role') AS role, COUNT(*) AS n
        FROM items
        GROUP BY role
        ORDER BY n DESC
        """,
    ),
]


def run_cli_raw(
    binary: str,
    args: list[str],
    qos_prefix: list[str] | None = None,
    measure_rss: bool = False,
) -> tuple[float, str, str, float | None]:
    """Run trace-index subprocess and return (wall_ms, stdout, stderr, peak_rss_mb)."""
    base_cmd = (qos_prefix or []) + [binary] + args
    time_bin = Path("/usr/bin/time")
    rss_mb: float | None = None
    if measure_rss and time_bin.exists():
        flag = "-l" if platform.system() == "Darwin" else "-v"
        cmd = [str(time_bin), flag] + base_cmd
    else:
        cmd = base_cmd

    t0 = time.perf_counter()
    res = subprocess.run(cmd, capture_output=True, text=True)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    if res.returncode != 0:
        raise RuntimeError(f"command failed ({res.returncode}): {' '.join(base_cmd)}\nstderr: {res.stderr}")

    stderr = res.stderr
    if measure_rss and time_bin.exists():
        if platform.system() == "Darwin":
            m = re.search(r"(\d+)\s+maximum resident set size", stderr)
            if m:
                rss_mb = round(int(m.group(1)) / (1024 * 1024), 2)
        else:
            m = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr)
            if m:
                rss_mb = round(int(m.group(1)) / 1024.0, 2)
    return elapsed_ms, res.stdout, stderr, rss_mb


def run_cli(
    binary: str,
    args: list[str],
    qos_prefix: list[str] | None = None,
    measure_rss: bool = False,
) -> tuple[float, dict[str, Any], float | None]:
    elapsed_ms, stdout, _, rss_mb = run_cli_raw(binary, args, qos_prefix=qos_prefix, measure_rss=measure_rss)
    return elapsed_ms, json.loads(stdout), rss_mb


def copy_cow_or_regular(src: Path, dst: Path) -> None:
    if platform.system() == "Darwin":
        res = subprocess.run(["cp", "-c", str(src), str(dst)], capture_output=True)
        if res.returncode == 0:
            return
    shutil.copy2(src, dst)


def collect_dbstat_breakdown(db_path: Path) -> dict[str, float]:
    """Return storage breakdown in MiB using SQLite dbstat (read-only)."""
    con = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        rows = con.execute("SELECT name, SUM(pgsize) FROM dbstat GROUP BY name").fetchall()
    except sqlite3.OperationalError:
        con.close()
        return {}
    con.close()

    buckets = {
        "blobs_mb": 0,
        "items_mb": 0,
        "item_search_fts_mb": 0,
        "records_mb": 0,
        "sessions_loops_mb": 0,
        "other_mb": 0,
    }
    for name, pgsize in rows:
        n = str(name)
        sz = int(pgsize or 0)
        if n.startswith("item_search"):
            buckets["item_search_fts_mb"] += sz
        elif n.startswith("blob") or n.startswith("idx_blob") or "blobs" in n:
            buckets["blobs_mb"] += sz
        elif n.startswith("item") or n.startswith("idx_items") or "items" in n:
            buckets["items_mb"] += sz
        elif n.startswith("record") or "records" in n or "source" in n:
            buckets["records_mb"] += sz
        elif "session" in n or "loop" in n:
            buckets["sessions_loops_mb"] += sz
        else:
            buckets["other_mb"] += sz

    out = {k: round(v / (1024 * 1024), 3) for k, v in buckets.items()}
    out["total_pages_mb"] = round(sum(buckets.values()) / (1024 * 1024), 3)
    return out


def generate_synthetic_corpus(root: Path, sessions: int, loops_per_session: int) -> dict[str, Any]:
    """Generates deterministic multi-runtime traces covering Codex, Claude, Pi, and Antigravity."""
    codex_dir = root / "codex"
    claude_dir = root / "claude"
    pi_dir = root / "pi"
    agy_root = root / "brain"
    for d in (codex_dir, claude_dir, pi_dir, agy_root):
        d.mkdir(parents=True, exist_ok=True)

    total_bytes = 0
    hot_codex: Path | None = None
    hot_agy: Path | None = None
    hot_codex_line = ""
    hot_agy_line = ""

    # Scale one Codex and one Antigravity session 4x larger to test hot-file append.
    for idx in range(sessions):
        runtime_slot = idx % 4
        n_loops = loops_per_session * (4 if idx in (0, 3) else 1)

        if runtime_slot == 0:
            path = codex_dir / f"rollout-{idx:04d}.jsonl"
            lines = [
                json.dumps({
                    "timestamp": f"2026-10-14T{(idx % 24):02d}:00:00.000Z",
                    "type": "session_meta",
                    "payload": {"id": f"codex-bench-{idx:04d}", "cwd": "/workspace/trace-index"},
                }),
                json.dumps({
                    "timestamp": f"2026-10-14T{(idx % 24):02d}:00:00.050Z",
                    "type": "world_state",
                    "payload": {"full": True, "state": {"note": "x" * 256}},
                }),
            ]
            for lp in range(n_loops):
                ts_prefix = f"2026-10-14T{(idx % 24):02d}:{(lp // 60) % 60:02d}:{lp % 60:02d}"
                call_id = f"call-{idx}-{lp}"
                failed_out = "error: exit status 1" if lp % 5 == 0 else "ok: persist_diff sync_session passed"
                lines.extend([
                    json.dumps({"timestamp": f"{ts_prefix}.100Z", "type": "turn_context", "payload": {"turn_id": f"t-{idx}-{lp}", "model": "gpt-5"}}),
                    json.dumps({"timestamp": f"{ts_prefix}.150Z", "type": "event_msg", "payload": {"type": "user_message", "message": f"请排查第 {lp} 轮数据库 索引 优化 sync_session 与 persist_diff 性能问题 (session {idx})"}}),
                    json.dumps({"timestamp": f"{ts_prefix}.200Z", "type": "response_item", "payload": {"type": "function_call", "name": "exec_command", "call_id": call_id, "arguments": json.dumps({"cmd": f"cargo test --locked persist_diff && echo loop_{lp}", "workdir": "/workspace/trace-index"})}}),
                    json.dumps({"timestamp": f"{ts_prefix}.300Z", "type": "response_item", "payload": {"type": "function_call_output", "call_id": call_id, "output": f"Exit code: {1 if lp % 5 == 0 else 0}\nOutput:\n{failed_out}"}}),
                    json.dumps({"timestamp": f"{ts_prefix}.400Z", "type": "response_item", "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": f"完成第 {lp} 轮索引 优化分析，已验证 sync_session 与 persist_diff。"}]}}),
                    json.dumps({"timestamp": f"{ts_prefix}.500Z", "type": "event_msg", "payload": {"type": "task_complete"}}),
                ])
                if lp % 10 == 9:
                    lines.append(json.dumps({"timestamp": f"{ts_prefix}.550Z", "type": "compacted", "payload": {"message": "", "replacement_history": [{"type": "message", "content": "h" * 512}] * 8}}))
            payload = "\n".join(lines) + "\n"
            path.write_text(payload, encoding="utf-8")
            total_bytes += len(payload.encode("utf-8"))
            if idx == 0:
                hot_codex = path
                hot_codex_line = json.dumps({
                    "timestamp": "2026-10-14T23:59:59.000Z",
                    "type": "response_item",
                    "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "appended codex summary"}]},
                })

        elif runtime_slot == 1:
            path = claude_dir / f"claude-{idx:04d}.jsonl"
            sid = f"claude-bench-{idx:04d}"
            lines = []
            for lp in range(n_loops):
                ts = f"2026-10-15T{(idx % 24):02d}:{(lp // 60) % 60:02d}:{lp % 60:02d}.000Z"
                lines.extend([
                    json.dumps({"type": "user", "sessionId": sid, "uuid": f"u-{idx}-{lp}", "timestamp": ts, "promptId": f"p-{lp}", "message": {"role": "user", "content": f"分析 Claude 索引 优化 sync_session 问题 #{lp}"}}),
                    json.dumps({"type": "assistant", "sessionId": sid, "uuid": f"a-{idx}-{lp}", "timestamp": ts, "message": {"role": "assistant", "model": "claude-sonnet-4", "stop_reason": "end_turn", "content": [{"type": "text", "text": f"已定位 persist_diff 与 索引 优化点 #{lp}"}]}}),
                ])
            payload = "\n".join(lines) + "\n"
            path.write_text(payload, encoding="utf-8")
            total_bytes += len(payload.encode("utf-8"))

        elif runtime_slot == 2:
            path = pi_dir / f"pi-{idx:04d}.jsonl"
            lines = [json.dumps({"type": "session", "version": 3, "id": f"pi-bench-{idx:04d}", "cwd": "/workspace/trace-index", "timestamp": "2026-10-16T00:00:00.000Z"})]
            for lp in range(n_loops):
                ts = f"2026-10-16T{(idx % 24):02d}:{(lp // 60) % 60:02d}:{lp % 60:02d}.000Z"
                lines.extend([
                    json.dumps({"type": "message", "id": f"m-u-{lp}", "timestamp": ts, "message": {"role": "user", "content": f"检查 Pi 索引 优化与 persist_diff #{lp}"}}),
                    json.dumps({"type": "message", "id": f"m-a-{lp}", "timestamp": ts, "message": {"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": f"Pi 排查 sync_session 完成 #{lp}"}]}}),
                ])
            payload = "\n".join(lines) + "\n"
            path.write_text(payload, encoding="utf-8")
            total_bytes += len(payload.encode("utf-8"))

        else:
            conv_uuid = f"00000000-0000-4000-8000-{idx:012x}"
            logs = agy_root / conv_uuid / ".system_generated" / "logs"
            logs.mkdir(parents=True, exist_ok=True)
            path = logs / "transcript_full.jsonl"
            lines = []
            step = 0
            for lp in range(n_loops):
                ts = f"2026-10-17T{(idx % 24):02d}:{(lp // 60) % 60:02d}:{lp % 60:02d}Z"
                lines.append(json.dumps({"step_index": step, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": ts, "content": f"Antigravity 索引 优化排查 #{lp} sync_session"}))
                step += 1
                lines.append(json.dumps({"step_index": step, "source": "MODEL", "type": "GENERIC", "status": "DONE", "created_at": ts, "content": "display noise " * 40}))
                step += 1
                lines.append(json.dumps({"step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": ts, "model": "gemini-2.5", "thinking": f"checking persist_diff #{lp}", "content": f"已完成 #{lp} 索引 优化", "tool_calls": [{"name": "run_command", "args": {"CommandLine": f"cargo clippy --locked && echo step_{lp}", "Cwd": "/workspace/trace-index"}}]}))
                step += 1
            payload = "\n".join(lines) + "\n"
            path.write_text(payload, encoding="utf-8")
            total_bytes += len(payload.encode("utf-8"))
            if idx == 3:
                hot_agy = path
                hot_agy_line = json.dumps({"step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-10-17T23:59:59Z", "content": "appended agy response"})

    return {
        "roots": [codex_dir, claude_dir, pi_dir, agy_root],
        "sessions": sessions,
        "total_bytes": total_bytes,
        "hot_codex": hot_codex,
        "hot_codex_line": hot_codex_line,
        "hot_agy": hot_agy,
        "hot_agy_line": hot_agy_line,
    }


def summarize_times(samples: list[float]) -> dict[str, Any]:
    ordered = sorted(samples)
    p95_idx = min(len(ordered) - 1, max(0, int(round(0.95 * (len(ordered) - 1)))))
    return {
        "p50_ms": round(statistics.median(ordered), 2),
        "p95_ms": round(ordered[p95_idx], 2),
        "min_ms": round(ordered[0], 2),
    }


def explain_sql(binary: str, db_path: Path, sql: str, params: dict[str, Any] | None = None) -> list[str]:
    args = ["--db", str(db_path), "query", "run", f"EXPLAIN QUERY PLAN {sql}"]
    if params is not None:
        args += ["--params-json", json.dumps(params)]
    _, out, _ = run_cli(binary, args)
    return [str(r.get("detail", "")) for r in out["data"]["rows"]]


def explain_template(binary: str, db_path: Path, template: str, tpl_args: list[str]) -> list[str]:
    _, rendered, _ = run_cli(
        binary,
        ["--db", str(db_path), "query", "template", "run", template, "--render"] + tpl_args,
    )
    data = rendered["data"]
    return explain_sql(binary, db_path, data["sql"], data.get("params"))


def benchmark_templates_and_plans(
    binary: str, db_path: Path, iterations: int, sample_query: str
) -> tuple[dict[str, dict[str, Any]], dict[str, dict[str, Any]]]:
    """Benchmark all 6 built-in templates (Dim 2) and run EXPLAIN QUERY PLAN assertions."""
    # Pick a populated session and anchor item_id dynamically so live & synthetic both work.
    _, top_s, _ = run_cli(
        binary,
        [
            "--db", str(db_path), "query", "run",
            "SELECT session_id, (SELECT COUNT(*) FROM items WHERE session_id = s.session_id) AS n "
            "FROM sessions AS s ORDER BY n DESC LIMIT 1",
        ],
    )
    if not top_s["data"]["rows"]:
        return {}, {}
    target_sid = str(top_s["data"]["rows"][0]["session_id"])

    _, anchor_r, _ = run_cli(
        binary,
        [
            "--db", str(db_path), "query", "run",
            f"SELECT item_id FROM items WHERE session_id = {target_sid} ORDER BY item_id LIMIT 1 OFFSET 5",
        ],
    )
    if not anchor_r["data"]["rows"]:
        _, anchor_r, _ = run_cli(
            binary,
            ["--db", str(db_path), "query", "run", f"SELECT item_id FROM items WHERE session_id = {target_sid} LIMIT 1"],
        )
    anchor_id = str(anchor_r["data"]["rows"][0]["item_id"])

    template_cases: list[tuple[str, str, list[str], list[str], list[str]]] = [
        # (case_name, template_name, extra_args, must_contain_any_of_each, must_not_contain)
        (
            "recent-sessions:default",
            "recent-sessions",
            ["--limit", "30"],
            ["SCAN s"],
            ["blobs"],
        ),
        (
            "search-sessions:query",
            "search-sessions",
            ["-p", f"query={sample_query}", "--limit", "30"],
            ["VIRTUAL TABLE"],
            ["blobs"],
        ),
        (
            "search-items:relevance",
            "search-items",
            ["-p", f"query={sample_query}", "-p", "sort=relevance", "--limit", "25"],
            ["VIRTUAL TABLE"],
            ["USE TEMP B-TREE FOR ORDER BY"],
        ),
        (
            "search-items:recent",
            "search-items",
            ["-p", f"query={sample_query}", "-p", "sort=recent", "--limit", "25"],
            ["VIRTUAL TABLE", "MATERIALIZE matched"],
            [],
        ),
        (
            "search-items:contains",
            "search-items",
            ["-p", f"query={sample_query}", "-p", f"contains={sample_query}", "--limit", "25"],
            ["VIRTUAL TABLE"],
            ["USE TEMP B-TREE FOR ORDER BY"],
        ),
        (
            "session-transcript:default",
            "session-transcript",
            ["-p", f"session={target_sid}", "--limit", "50"],
            ["USING INDEX"],
            [],
        ),
        (
            "session-transcript:tools",
            "session-transcript",
            ["-p", f"session={target_sid}", "-p", "include_tools=true", "--limit", "50"],
            ["USING INDEX"],
            [],
        ),
        (
            "item-context:default",
            "item-context",
            ["-p", f"item_id={anchor_id}", "-p", "window=6"],
            ["USING INDEX"],
            [],
        ),
        (
            "shell-calls:default",
            "shell-calls",
            ["--limit", "30"],
            ["items"],
            [],
        ),
        (
            "shell-calls:failed_only",
            "shell-calls",
            ["-p", "failed_only=true", "--limit", "30"],
            ["items"],
            [],
        ),
    ]

    tpl_results: dict[str, dict[str, Any]] = {}
    plan_checks: dict[str, dict[str, Any]] = {}

    for case_name, tpl_name, extra_args, must_have, must_not in template_cases:
        times = []
        stdout_bytes = 0
        row_count = 0
        for _ in range(iterations):
            ms, stdout, _, _ = run_cli_raw(
                binary,
                ["--db", str(db_path), "query", "template", "run", tpl_name, "--format", "tsv"] + extra_args,
            )
            times.append(ms)
            stdout_bytes = len(stdout.encode("utf-8"))
            lines = stdout.splitlines()
            row_count = max(0, len(lines) - 1)
        entry = summarize_times(times)
        entry["rows"] = row_count
        entry["tsv_bytes"] = stdout_bytes
        tpl_results[f"template:{case_name}"] = entry

        # EXPLAIN QUERY PLAN check
        plan_lines = explain_template(binary, db_path, tpl_name, extra_args)
        joined = "\n".join(plan_lines)
        failures: list[str] = []
        for req in must_have:
            if req not in joined:
                failures.append(f"missing expected plan pattern: {req!r}")
        for forbid in must_not:
            if forbid in joined:
                failures.append(f"found forbidden plan pattern: {forbid!r}")
        plan_checks[f"template:{case_name}"] = {
            "passed": len(failures) == 0,
            "failures": failures,
            "plan": plan_lines,
        }

    return tpl_results, plan_checks


def benchmark_queries(
    binary: str, db_path: Path, iterations: int, sample_query: str = "persist_diff"
) -> tuple[dict[str, dict[str, Any]], dict[str, dict[str, Any]]]:
    results: dict[str, dict[str, Any]] = {}

    # 1. index status
    times = []
    for _ in range(iterations):
        ms, _, _ = run_cli(binary, ["--db", str(db_path), "index", "status"])
        times.append(ms)
    results["index_status"] = summarize_times(times)

    # 2. Core SQL query matrix (Format 5)
    for name, sql in QUERY_MATRIX:
        times = []
        row_count = 0
        for _ in range(iterations):
            ms, out, _ = run_cli(binary, ["--db", str(db_path), "query", "run", sql])
            times.append(ms)
            row_count = len(out["data"]["rows"])
        entry = summarize_times(times)
        entry["rows"] = row_count
        results[f"query:{name}"] = entry

    # 3. Built-in templates + EXPLAIN QUERY PLAN guards
    tpl_results, plan_checks = benchmark_templates_and_plans(binary, db_path, iterations, sample_query)
    results.update(tpl_results)

    # 4. record verify on one real record_id
    _, sample, _ = run_cli(binary, ["--db", str(db_path), "query", "run", "SELECT record_id FROM records LIMIT 1"])
    if sample["data"]["rows"]:
        rec_id = str(sample["data"]["rows"][0]["record_id"])
        times = []
        for _ in range(iterations):
            ms, _, _ = run_cli(binary, ["--db", str(db_path), "record", "verify", rec_id])
            times.append(ms)
        results["record_verify"] = summarize_times(times)

    return results, plan_checks


def run_retrieval_quality_suite(binary: str) -> dict[str, Any]:
    """Dimension 3: Deterministic Retrieval & Snippet Quality Benchmark (zero LLM cost)."""
    with tempfile.TemporaryDirectory(prefix="ti-bench-retrieval-") as tmp:
        root = Path(tmp)
        codex_dir = root / "codex"
        codex_dir.mkdir(parents=True, exist_ok=True)
        db_path = root / "retrieval.sqlite"

        # Deterministic gold corpus covering CJK 2/3/5, snake_case/_-segments, camelCase,
        # prefix*, BM25 rare-vs-boilerplate, late-in-blob snippet centering, multi-term
        # snippet fairness, exact literal `contains`, and `exclude_session`.
        docs: list[tuple[str, str]] = [
            ("doc-cjk2", "我们在重构底层 索引 结构以降低查询延迟。"),
            ("doc-cjk3", "生产环境 数据库 连接池配置需要核对。"),
            ("doc-cjk5", "核心组件 增量同步器 在大文件追加时保持恒定内存。"),
            ("doc-snake", "Refactored persist_diff_batch pipeline to keep transactions atomic."),
            ("doc-camel", "Updated SyncEngineRunner lifecycle hooks for graceful shutdown."),
            ("doc-prefix", "Improved tokenizer_pipeline normalization for mixed Unicode streams."),
            ("doc-rare", "Scheduled update verified checkpoint_hash integrity across shards."),
            (
                "doc-late",
                ("Standard operational preface text for background context. " * 38)
                + "Critical root cause marker wal_checkpoint_v5 observed at tail offset.",
            ),
            (
                "doc-fair",
                ("trace " * 45)
                + ("filler sentence without target keyword. " * 30)
                + "Rare discriminating anchor quorum_quiesce confirmed in final audit.",
            ),
            ("doc-lit-sep", "Discussion mentions alpha_beta early and later discusses gamma separately."),
            ("doc-lit-exact", "Exact namespace token alpha_beta::gamma requires literal verification."),
        ]
        # Add 10 boilerplate docs repeating common term "update" to test BM25 rare-term ranking.
        for b_idx in range(10):
            docs.append(
                (f"doc-boiler-{b_idx:02d}", f"Routine update note #{b_idx}: update status update ok.")
            )

        for idx, (sid, text) in enumerate(docs):
            ts = f"2026-10-20T00:{idx:02d}:00.000Z"
            lines = [
                json.dumps({"timestamp": ts, "type": "session_meta", "payload": {"id": sid, "cwd": "/bench/retrieval"}}),
                json.dumps({"timestamp": ts, "type": "turn_context", "payload": {"turn_id": f"t-{idx}", "model": "gpt-5"}}),
                json.dumps({"timestamp": ts, "type": "event_msg", "payload": {"type": "user_message", "message": text}}),
                json.dumps({"timestamp": ts, "type": "event_msg", "payload": {"type": "task_complete"}}),
            ]
            (codex_dir / f"rollout-{idx:02d}-{sid}.jsonl").write_text("\n".join(lines) + "\n", encoding="utf-8")

        run_cli(binary, ["--db", str(db_path), "index", "sync", str(codex_dir)])

        cases = [
            {"name": "cjk_2char", "query": "索引", "expect_native": "doc-cjk2", "expect_snippet_sub": "索引", "max_chars": 120},
            {"name": "cjk_3char", "query": "数据库", "expect_native": "doc-cjk3", "expect_snippet_sub": "数据库", "max_chars": 120},
            {"name": "cjk_5char", "query": "增量同步器", "expect_native": "doc-cjk5", "expect_snippet_sub": "增量同步器", "max_chars": 120},
            {"name": "snake_full", "query": "persist_diff_batch", "expect_native": "doc-snake", "expect_snippet_sub": "persist_diff_batch", "max_chars": 120},
            {"name": "snake_segment", "query": "batch", "expect_native": "doc-snake", "expect_snippet_sub": "batch", "max_chars": 120},
            {"name": "camel_split", "query": "Runner", "expect_native": "doc-camel", "expect_snippet_sub": "Runner", "max_chars": 120},
            {"name": "camel_prefix", "query": "SyncEngine*", "expect_native": "doc-camel", "expect_snippet_sub": "SyncEngineRunner", "max_chars": 120},
            {"name": "prefix_wildcard", "query": "tokeniz*", "expect_native": "doc-prefix", "expect_snippet_sub": "tokenizer_pipeline", "max_chars": 120},
            {"name": "bm25_rare_vs_boilerplate", "query": "update checkpoint_hash", "expect_native": "doc-rare", "expect_snippet_sub": "checkpoint_hash", "max_chars": 120},
            {"name": "late_blob_snippet", "query": "wal_checkpoint_v5", "expect_native": "doc-late", "expect_snippet_sub": "wal_checkpoint_v5", "max_chars": 160, "expect_ellipsis_prefix": True},
            {"name": "fair_multi_term_snippet", "query": "trace quorum_quiesce", "expect_native": "doc-fair", "expect_snippet_sub": "quorum_quiesce", "max_chars": 200},
            {"name": "contains_exact_literal", "query": "alpha_beta gamma", "contains": "alpha_beta::gamma", "expect_native": "doc-lit-exact", "expect_snippet_sub": "alpha_beta::gamma", "expect_exact_count": 1, "max_chars": 120},
            {"name": "exclude_session_filter", "query": "alpha_beta gamma", "exclude_session": "native:doc-lit-exact", "expect_native": "doc-lit-sep", "expect_snippet_sub": "alpha_beta", "expect_exact_count": 1, "max_chars": 120},
        ]

        recalled = 0
        top1 = 0
        mrr_sum = 0.0
        snippet_hits = 0
        budget_ok = 0
        details: list[dict[str, Any]] = []

        for c in cases:
            cmd = [
                "--db", str(db_path),
                "query", "template", "run", "search-items",
                "-p", f"query={c['query']}",
                "-p", f"max_chars={c['max_chars']}",
                "--limit", "10",
            ]
            if "contains" in c:
                cmd += ["-p", f"contains={c['contains']}"]
            if "exclude_session" in c:
                cmd += ["-p", f"exclude_session={c['exclude_session']}"]

            _, out, _ = run_cli(binary, cmd)
            rows = out["data"]["rows"]
            natives = [r["native_id"] for r in rows]

            rank = natives.index(c["expect_native"]) + 1 if c["expect_native"] in natives else None
            is_recalled = rank is not None
            is_top1 = rank == 1
            if is_recalled:
                recalled += 1
                mrr_sum += 1.0 / rank
            if is_top1:
                top1 += 1

            count_ok = True
            if "expect_exact_count" in c:
                count_ok = len(rows) == c["expect_exact_count"]

            target_row = next((r for r in rows if r["native_id"] == c["expect_native"]), None)
            preview = str(target_row.get("preview", "")) if target_row else ""
            sub_ok = c["expect_snippet_sub"].lower() in preview.lower()
            if c.get("expect_ellipsis_prefix"):
                sub_ok = sub_ok and preview.startswith("…")
            len_ok = target_row is not None and len(preview) <= int(c["max_chars"])
            if sub_ok:
                snippet_hits += 1
            if len_ok:
                budget_ok += 1

            passed = is_recalled and is_top1 and count_ok and sub_ok and len_ok
            details.append({
                "name": c["name"],
                "passed": passed,
                "rank": rank,
                "returned": len(rows),
                "snippet_hit": sub_ok,
                "preview_len": len(preview),
                "max_chars": c["max_chars"],
            })

        total = len(cases)
        return {
            "cases_total": total,
            "cases_passed": sum(1 for d in details if d["passed"]),
            "recall_rate": round(recalled / total, 4),
            "top1_rate": round(top1 / total, 4),
            "mrr": round(mrr_sum / total, 4),
            "snippet_hit_rate": round(snippet_hits / total, 4),
            "snippet_budget_rate": round(budget_ok / total, 4),
            "cases": details,
        }


def run_synthetic_suite(binary: str, corpus_dir: Path, corpus: dict[str, Any], iterations: int) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix="ti-bench-db-") as tmp:
        db_path = Path(tmp) / "bench.sqlite"
        root_args = [str(r) for r in corpus["roots"]]

        # 1. Cold bulk sync (with peak RSS)
        cold_wall_ms, cold_out, cold_rss_mb = run_cli(
            binary, ["--db", str(db_path), "index", "sync"] + root_args, measure_rss=True
        )
        cold_m = cold_out["data"]["metrics"]
        db_bytes = cold_m["database_bytes_after"]
        src_mb = corpus["total_bytes"] / (1024 * 1024)
        dbstat = collect_dbstat_breakdown(db_path)

        # 2. No-op incremental sync
        noop_wall_ms, noop_out, noop_rss_mb = run_cli(
            binary, ["--db", str(db_path), "index", "sync"] + root_args, measure_rss=True
        )

        # 3. Hot append-only sync (clone DB + traces so corpus_dir stays untouched for A/B)
        append_metrics: dict[str, Any] = {}
        for label, src_trace, append_line in [
            ("append_codex", corpus["hot_codex"], corpus["hot_codex_line"]),
            ("append_antigravity", corpus["hot_agy"], corpus["hot_agy_line"]),
        ]:
            if src_trace is None:
                continue
            append_db = Path(tmp) / f"{label}.sqlite"
            copy_cow_or_regular(db_path, append_db)
            rel = src_trace.relative_to(corpus_dir)
            trace_copy = Path(tmp) / f"{label}_src" / rel
            trace_copy.parent.mkdir(parents=True, exist_ok=True)
            copy_cow_or_regular(src_trace, trace_copy)
            con = sqlite3.connect(append_db)
            con.execute(
                "UPDATE trace_sources SET path = ? WHERE path = ?",
                (str(trace_copy.resolve()), str(src_trace.resolve())),
            )
            con.commit()
            con.close()
            with trace_copy.open("a", encoding="utf-8") as handle:
                handle.write(append_line + "\n")
            wall_ms, out, rss_mb = run_cli(
                binary, ["--db", str(append_db), "index", "sync", str(trace_copy)], measure_rss=True
            )
            m = out["data"]["metrics"]
            append_metrics[label] = {
                "wall_ms": round(wall_ms, 2),
                "elapsed_ms": m["elapsed_ms"],
                "persist_ms": m["phases_ms"]["persist"],
                "peak_rss_mb": rss_mb,
                "written_items": m["writes"]["items"],
            }

        # 4. Dim 2: Query, template, and EXPLAIN QUERY PLAN matrix
        queries, plan_checks = benchmark_queries(binary, db_path, iterations, sample_query="persist_diff")

        # 5. Dim 3: Retrieval & snippet quality
        retrieval = run_retrieval_quality_suite(binary)

        return {
            "suite": "synthetic",
            "binary": binary,
            "corpus": {
                "sessions": corpus["sessions"],
                "source_mb": round(src_mb, 2),
                "db_mb": round(db_bytes / (1024 * 1024), 2),
                "compression_ratio": round(db_bytes / max(corpus["total_bytes"], 1), 2),
                "indexed_items": cold_out["data"]["indexed_items"],
                "dbstat": dbstat,
            },
            "cold_sync": {
                "wall_ms": round(cold_wall_ms, 2),
                "elapsed_ms": cold_m["elapsed_ms"],
                "mb_per_sec": round(src_mb / max(cold_wall_ms / 1000.0, 0.001), 2),
                "peak_rss_mb": cold_rss_mb,
                "phases_ms": cold_m["phases_ms"],
            },
            "noop_sync": {
                "wall_ms": round(noop_wall_ms, 2),
                "elapsed_ms": noop_out["data"]["metrics"]["elapsed_ms"],
                "peak_rss_mb": noop_rss_mb,
                "unchanged_files": noop_out["data"]["unchanged_files"],
            },
            "append_sync": append_metrics,
            "queries": queries,
            "plan_checks": plan_checks,
            "retrieval_quality": retrieval,
        }


def run_live_suite(
    binary: str,
    db_path: Path,
    iterations: int,
    append_trace: Path | None,
    background_qos: bool,
    sample_query: str = "trace",
) -> dict[str, Any]:
    qos = ["taskpolicy", "-b"] if (background_qos and platform.system() == "Darwin") else []
    queries, plan_checks = benchmark_queries(binary, db_path, iterations, sample_query=sample_query)
    dbstat = collect_dbstat_breakdown(db_path)
    append_result: dict[str, Any] = {}

    if append_trace is not None:
        with tempfile.TemporaryDirectory(prefix="ti-live-append-") as tmp:
            db_copy = Path(tmp) / "live_clone.sqlite"
            copy_cow_or_regular(db_path, db_copy)
            resolved = append_trace.resolve()
            parts = resolved.parts
            if "brain" in parts:
                rel = Path(*parts[parts.index("brain") :])
            else:
                rel = Path(resolved.name)
            trace_copy = Path(tmp) / rel
            trace_copy.parent.mkdir(parents=True, exist_ok=True)
            copy_cow_or_regular(resolved, trace_copy)
            with trace_copy.open("rb") as handle:
                handle.seek(0, os.SEEK_END)
                handle.seek(max(0, handle.tell() - 65536))
                last_line = handle.read().splitlines()[-1]
            con = sqlite3.connect(db_copy)
            updated = con.execute(
                "UPDATE trace_sources SET path = ? WHERE path = ?",
                (str(trace_copy.resolve()), str(resolved)),
            ).rowcount
            con.commit()
            con.close()
            if updated != 1:
                raise RuntimeError(f"trace path not found in database: {resolved}")
            for tag in ("cold", "warm"):
                with trace_copy.open("ab") as handle:
                    handle.write(last_line + b"\n")
                wall_ms, out, rss_mb = run_cli(
                    binary,
                    ["--db", str(db_copy), "index", "sync", str(trace_copy)],
                    qos_prefix=qos,
                    measure_rss=True,
                )
                m = out["data"]["metrics"]
                append_result[tag] = {
                    "wall_ms": round(wall_ms, 2),
                    "elapsed_ms": m["elapsed_ms"],
                    "peak_rss_mb": rss_mb,
                    "phases_ms": m["phases_ms"],
                    "writes": m["writes"],
                }

    return {
        "suite": "live",
        "binary": binary,
        "database": str(db_path),
        "dbstat": dbstat,
        "queries": queries,
        "plan_checks": plan_checks,
        "append_sync": append_result,
    }


def flatten_metrics(report: dict[str, Any]) -> list[tuple[str, float]]:
    rows: list[tuple[str, float]] = []
    if "cold_sync" in report:
        rows.append(("cold_sync.wall_ms", report["cold_sync"]["wall_ms"]))
    if "noop_sync" in report:
        rows.append(("noop_sync.wall_ms", report["noop_sync"]["wall_ms"]))
    for name, val in report.get("append_sync", {}).items():
        rows.append((f"append.{name}.wall_ms", val["wall_ms"]))
    for name, val in report.get("queries", {}).items():
        rows.append((f"{name}.p50_ms", val["p50_ms"]))
    return rows


def check_regressions(report: dict[str, Any]) -> list[str]:
    failures: list[str] = []
    for name, check in report.get("plan_checks", {}).items():
        if not check["passed"]:
            failures.append(f"PLAN {name}: {'; '.join(check['failures'])}")
    rq = report.get("retrieval_quality")
    if rq and rq["cases_passed"] < rq["cases_total"]:
        for c in rq["cases"]:
            if not c["passed"]:
                failures.append(f"RETRIEVAL {c['name']}: rank={c['rank']} snippet_hit={c['snippet_hit']} len={c['preview_len']}/{c['max_chars']}")
    return failures


def print_single_markdown(report: dict[str, Any]) -> None:
    print(f"\n### Trace Index Benchmark ({report['suite']}) — `{report['binary']}`")
    if "corpus" in report:
        c = report["corpus"]
        rss = report.get("cold_sync", {}).get("peak_rss_mb")
        rss_s = f", peak RSS {rss} MiB" if rss is not None else ""
        print(
            f"Corpus: {c['sessions']} sessions, {c['source_mb']} MB source -> "
            f"{c['db_mb']} MB DB ({c['compression_ratio']}x), {c['indexed_items']} items{rss_s}"
        )
        if c.get("dbstat"):
            d = c["dbstat"]
            print(
                f"Storage (`dbstat`): blobs={d['blobs_mb']} MiB, items={d['items_mb']} MiB, "
                f"FTS5={d['item_search_fts_mb']} MiB, records={d['records_mb']} MiB"
            )
    elif report.get("dbstat"):
        d = report["dbstat"]
        print(
            f"Storage (`dbstat`): total={d['total_pages_mb']} MiB "
            f"(blobs={d['blobs_mb']}, items={d['items_mb']}, FTS5={d['item_search_fts_mb']}, records={d['records_mb']})"
        )

    metrics = flatten_metrics(report)
    if metrics:
        print("\n| Metric | Value |")
        print("| --- | ---: |")
        for key, val in metrics:
            print(f"| `{key}` | {val:.2f} ms |")

    if report.get("plan_checks"):
        passed = sum(1 for v in report["plan_checks"].values() if v["passed"])
        total = len(report["plan_checks"])
        print(f"\n**EXPLAIN QUERY PLAN checks**: {passed}/{total} passed")
        for name, check in report["plan_checks"].items():
            if not check["passed"]:
                print(f"- FAIL `{name}`: {'; '.join(check['failures'])}")

    rq = report.get("retrieval_quality")
    if rq:
        print(
            f"\n**Retrieval & Snippet Quality (Dim 3)**: {rq['cases_passed']}/{rq['cases_total']} passed | "
            f"Recall={rq['recall_rate']*100:.1f}% | Top-1={rq['top1_rate']*100:.1f}% | MRR={rq['mrr']:.3f} | "
            f"SnippetHit={rq['snippet_hit_rate']*100:.1f}% | BudgetOK={rq['snippet_budget_rate']*100:.1f}%"
        )
        for c in rq["cases"]:
            if not c["passed"]:
                print(f"- FAIL `{c['name']}`: {c}")


def print_comparison_markdown(base: dict[str, Any], cand: dict[str, Any]) -> None:
    base_map = dict(flatten_metrics(base))
    print(f"\n### A/B Comparison ({cand['suite']})")
    print(f"- Baseline: `{base['binary']}`")
    print(f"- Candidate: `{cand['binary']}`\n")
    print("| Metric | Baseline (ms) | Candidate (ms) | Speedup |")
    print("| --- | ---: | ---: | ---: |")
    for key, cand_val in flatten_metrics(cand):
        base_val = base_map.get(key)
        if base_val is None:
            continue
        speedup = base_val / max(cand_val, 0.01)
        print(f"| `{key}` | {base_val:.2f} | {cand_val:.2f} | **{speedup:.2f}x** |")


def main() -> int:
    parser = argparse.ArgumentParser(description="Reproducible multi-dimension benchmark harness for trace-index.")
    parser.add_argument("--bin", dest="binary", default="./target/release/trace-index", help="Candidate trace-index binary")
    parser.add_argument("--baseline", default=None, help="Optional baseline binary for A/B comparison")
    parser.add_argument("--suite", choices=("synthetic", "live", "retrieval"), default="synthetic")
    parser.add_argument("--scale", choices=tuple(SCALE_PRESETS.keys()), default="small", help="Synthetic corpus scale preset")
    parser.add_argument("--sessions", type=int, default=None, help="Override synthetic session count")
    parser.add_argument("--loops", type=int, default=None, help="Override synthetic loops per session")
    parser.add_argument("--iterations", type=int, default=5, help="Query iterations per benchmark (default: 5)")
    parser.add_argument("--db", type=Path, default=None, help="Database path for --suite live")
    parser.add_argument("--live-query", default="trace", help="Search query term used for --suite live template benchmarks")
    parser.add_argument("--append-trace", type=Path, default=None, help="Optional trace file for isolated --suite live append test")
    parser.add_argument("--background-qos", action="store_true", help="Run live append test under macOS taskpolicy -b")
    parser.add_argument("--fail-on-regression", action="store_true", help="Exit non-zero if any plan or retrieval check fails")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional path to write JSON benchmark report")
    args = parser.parse_args()

    preset_sessions, preset_loops = SCALE_PRESETS[args.scale]
    sessions = args.sessions if args.sessions is not None else preset_sessions
    loops = args.loops if args.loops is not None else preset_loops

    if args.suite == "retrieval":
        cand = {"suite": "retrieval", "binary": args.binary, "retrieval_quality": run_retrieval_quality_suite(args.binary)}
        base = (
            {"suite": "retrieval", "binary": args.baseline, "retrieval_quality": run_retrieval_quality_suite(args.baseline)}
            if args.baseline
            else None
        )
    elif args.suite == "synthetic":
        with tempfile.TemporaryDirectory(prefix="ti-bench-corpus-") as corpus_tmp:
            corpus_dir = Path(corpus_tmp)
            corpus = generate_synthetic_corpus(corpus_dir, sessions, loops)
            cand = run_synthetic_suite(args.binary, corpus_dir, corpus, args.iterations)
            base = run_synthetic_suite(args.baseline, corpus_dir, corpus, args.iterations) if args.baseline else None
    else:
        if args.db is None:
            parser.error("--suite live requires --db <path>")
        cand = run_live_suite(
            args.binary,
            args.db.expanduser(),
            args.iterations,
            args.append_trace,
            args.background_qos,
            sample_query=args.live_query,
        )
        base = (
            run_live_suite(
                args.baseline,
                args.db.expanduser(),
                args.iterations,
                args.append_trace,
                args.background_qos,
                sample_query=args.live_query,
            )
            if args.baseline
            else None
        )

    if base is not None and args.suite != "retrieval":
        print_comparison_markdown(base, cand)
        payload: dict[str, Any] = {"baseline": base, "candidate": cand}
    else:
        print_single_markdown(cand)
        payload = cand

    if args.json_out is not None:
        args.json_out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    failures = check_regressions(cand)
    if args.fail_on_regression and failures:
        print("\nRegressions detected:", file=sys.stderr)
        for f in failures:
            print(f"  - {f}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
