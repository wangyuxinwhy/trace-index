#!/usr/bin/env python3
"""Dimension 4: AgentAX End-to-End Efficiency Benchmark for trace-index.

Generates a 100% synthetic, deterministic multi-runtime SQLite database (Codex,
Claude Code, Pi, Antigravity — zero private data) covering 8 realistic agent
investigation archetypes, then measures AgentAX efficiency in two ways:

1. `--mode static` (default, zero LLM cost, fast & noise-free):
   - Measures bootstrap context cost (`--help`, `docs get skill`, `query template list`).
   - Inspects the target binary's actual built-in template parameters (`query template show`)
     and executes the minimal truthful workflow achievable with that binary for each of
     the 8 tasks (using built-in templates whenever supported, and falling back to
     `schema get` + `query run` when a template lacks the required capability).
   - Reports per-task and aggregate: CLI calls, template coverage ratio, stdout/stderr
     bytes, BPE-aware estimated tokens, wall time, protocol cleanliness, and ground-truth
     fact verification. Supports `--baseline <old_bin>` for direct Before/After A/B tables.
2. `--prepare-only <DIR>` + `--grade <ANSWERS.json>`:
   - Materializes the frozen synthetic database, clean agent prompts (`tasks.json`), and
     evaluator-only ground truth (`rubric.json`) so unprimed blind LLM agents can be run
     against the exact same benchmark and scored deterministically on Pass Rate, Turns,
     CLI Calls, Output Tokens, Wall Time, and Error/Retry Rate.

Examples:
    python3 scripts/bench_agentax.py --bin ./target/release/trace-index
    python3 scripts/bench_agentax.py --baseline /tmp/ti-0.6.1 --bin ./target/release/trace-index
    python3 scripts/bench_agentax.py --bin ./target/release/trace-index --prepare-only /tmp/ti-agentax
    python3 scripts/bench_agentax.py --grade /tmp/answers.json --rubric /tmp/ti-agentax/rubric.json
"""

from __future__ import annotations

import argparse
import json
import math
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any


# Calibrated zero-dependency BPE-aware token estimator.
# Captures why UUIDs, long epoch_ms timestamps, punctuation/JSON keys, and CJK
# tokenize much more expensively per byte than English prose.
_TOKEN_CHUNK_RE = re.compile(
    r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"
    r"|[\u4e00-\u9fff\u3400-\u4dbf\uf900-\ufaff]"
    r"|\d+"
    r"|[A-Za-z_]+"
    r"|\s+"
    r"|."
)
_UUID_RE = re.compile(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")


def estimate_tokens(text: str) -> int:
    """Deterministic BPE-aware token estimate (calibrated to modern LLM tokenizers)."""
    if not text:
        return 0
    tokens = 0.0
    for m in _TOKEN_CHUNK_RE.finditer(text):
        tok = m.group(0)
        if _UUID_RE.match(tok):
            # 36-char UUIDs typically split into ~18-20 BPE tokens (hex chunks + hyphens).
            tokens += 18.5
        elif len(tok) == 1 and "\u4e00" <= tok <= "\u9fff":
            tokens += 0.9
        elif tok.isdigit():
            tokens += math.ceil(len(tok) / 3.0)
        elif tok.isspace():
            # Newlines and tabs consume tokens; single spaces merge into adjacent words.
            tokens += tok.count("\n") + tok.count("\t") + max(0, len(tok) - 1) * 0.25
        elif tok[0].isalpha() or tok[0] == "_":
            # Snake_case / camelCase / English words: ~1 token per 4.2 chars, min 1.
            tokens += max(1.0, len(tok) / 4.2)
        else:
            tokens += 0.85
    return int(round(tokens))


def run_cli(binary: str, args: list[str]) -> tuple[float, str, str]:
    t0 = time.perf_counter()
    res = subprocess.run([binary] + args, capture_output=True, text=True)
    wall_ms = (time.perf_counter() - t0) * 1000.0
    if res.returncode != 0:
        raise RuntimeError(f"CLI failed ({res.returncode}): {binary} {' '.join(args)}\nstderr: {res.stderr}")
    return wall_ms, res.stdout, res.stderr


def build_synthetic_agentax_corpus(root: Path) -> dict[str, Any]:
    """Generate a deterministic, zero-private-data multi-runtime corpus for AgentAX T1..T8."""
    codex_dir = root / "codex"
    claude_dir = root / "claude"
    pi_dir = root / "pi"
    agy_root = root / "brain"
    for d in (codex_dir, claude_dir, pi_dir, agy_root):
        d.mkdir(parents=True, exist_ok=True)

    # 1. T1: Long-lived Codex session created 2026-10-11, active again on 2026-10-19!
    lines = [
        json.dumps({"timestamp": "2026-10-11T08:00:00.000Z", "type": "session_meta", "payload": {"id": "codex-long-01", "cwd": "/repos/core-engine"}}),
        json.dumps({"timestamp": "2026-10-11T08:01:00.000Z", "type": "turn_context", "payload": {"turn_id": "t-long-0", "model": "gpt-5"}}),
        json.dumps({"timestamp": "2026-10-11T08:01:05.000Z", "type": "event_msg", "payload": {"type": "user_message", "message": "Initialize core-engine workspace and baseline tests."}}),
        json.dumps({"timestamp": "2026-10-11T08:01:20.000Z", "type": "response_item", "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "Baseline core-engine setup verified."}]}}),
        json.dumps({"timestamp": "2026-10-11T08:01:25.000Z", "type": "event_msg", "payload": {"type": "task_complete"}}),
    ]
    for lp in range(1, 5):
        ts = f"2026-10-19T09:{lp:02d}:00.000Z"
        lines.extend([
            json.dumps({"timestamp": ts, "type": "turn_context", "payload": {"turn_id": f"t-long-{lp}", "model": "gpt-5"}}),
            json.dumps({"timestamp": ts, "type": "event_msg", "payload": {"type": "user_message", "message": f"Resume core-engine checkpoint rollout step {lp}."}}),
            json.dumps({"timestamp": ts, "type": "response_item", "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": f"Completed rollout step {lp} on 2026-10-19."}]}}),
            json.dumps({"timestamp": ts, "type": "event_msg", "payload": {"type": "task_complete"}}),
        ])
    (codex_dir / "rollout-long-01.jsonl").write_text("\n".join(lines) + "\n", encoding="utf-8")

    # 2. T2: Noisy long Antigravity session (24 loops spanning 2026-10-15..2026-10-19,
    # heavy runtime.unknown system reminders + reasoning + tool calls, target window 2026-10-19T10:00..12:00Z)
    agy_uuid = "11111111-2222-4333-8444-555555555501"
    agy_logs = agy_root / agy_uuid / ".system_generated" / "logs"
    agy_logs.mkdir(parents=True, exist_ok=True)
    agy_lines: list[str] = []
    step = 0
    for lp in range(20):
        day = 15 + (lp // 6)
        hour = 8 + (lp % 6)
        ts = f"2026-10-{day:02d}T{hour:02d}:15:00Z"
        agy_lines.append(json.dumps({
            "step_index": step, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
            "created_at": ts,
            "content": "<SYSTEM_MESSAGE> Reminder: work efficiently. Issue independent reads in parallel and verify after your final edit. " + ("policy boilerplate " * 18) + "</SYSTEM_MESSAGE>",
        }))
        step += 1
        agy_lines.append(json.dumps({
            "step_index": step, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "created_at": ts, "content": f"Check routine telemetry batch #{lp} for ingestion latency.",
        }))
        step += 1
        agy_lines.append(json.dumps({
            "step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": ts, "model": "gemini-2.5",
            "thinking": f"Inspecting batch #{lp} latency histogram and verifying queue depth.",
            "content": f"Telemetry batch #{lp} stayed within SLA budget.",
            "tool_calls": [{"name": "run_command", "args": {"CommandLine": f"echo batch_{lp}_ok", "Cwd": "/repos/ingest"}}],
        }))
        step += 1
    # Target time window: 2026-10-19T10:30:00Z..11:15:00Z
    for idx, (ts, user_msg, answer_msg) in enumerate([
        ("2026-10-19T10:30:00Z", "Please migrate queue_worker to bounded_channel to eliminate OOM spikes.", "Migrated queue_worker to bounded_channel and ran load verification."),
        ("2026-10-19T11:10:00Z", "Confirm the final bounded_channel capacity we locked in.", "Locked bounded_channel capacity to 256 messages with backpressure metrics enabled."),
    ]):
        agy_lines.append(json.dumps({
            "step_index": step, "source": "SYSTEM", "type": "SYSTEM_MESSAGE", "status": "DONE",
            "created_at": ts,
            "content": "<SYSTEM_MESSAGE> Reminder: keep edits minimal and preserve existing formatting. " + ("harness guidance " * 16) + "</SYSTEM_MESSAGE>",
        }))
        step += 1
        agy_lines.append(json.dumps({
            "step_index": step, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "created_at": ts, "content": user_msg,
        }))
        step += 1
        agy_lines.append(json.dumps({
            "step_index": step, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "created_at": ts, "model": "gemini-2.5",
            "thinking": f"Reviewing bounded_channel sizing decision #{idx}.",
            "content": answer_msg,
        }))
        step += 1
    (agy_logs / "transcript_full.jsonl").write_text("\n".join(agy_lines) + "\n", encoding="utf-8")

    # 3. T3: Pi session with late-in-blob rare keyword (`quorum_lease_timeout` = 45s)
    pi_deep_text = (
        ("Background distributed consensus audit notes covering node restarts and network jitter. " * 32)
        + "Final tuning parameter: quorum_lease_timeout was increased to 45 seconds after observing leader elections."
    )
    pi_deep = [
        json.dumps({"type": "session", "version": 3, "id": "pi-deep-01", "cwd": "/repos/consensus", "timestamp": "2026-10-18T14:00:00.000Z"}),
        json.dumps({"type": "message", "id": "m-u-1", "timestamp": "2026-10-18T14:01:00.000Z", "message": {"role": "user", "content": "Document the quorum lease tuning findings."}}),
        json.dumps({"type": "message", "id": "m-a-1", "timestamp": "2026-10-18T14:02:00.000Z", "message": {"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": pi_deep_text}]}}),
    ]
    (pi_dir / "pi-deep-01.jsonl").write_text("\n".join(pi_deep) + "\n", encoding="utf-8")

    # 4. T4: Claude session distinguishing Agent proposal (`strategy_alpha`) vs Human approval (`strategy_beta`, `retry_limit=3`)
    claude_dec = [
        json.dumps({"type": "user", "sessionId": "claude-decision-01", "uuid": "u-dec-1", "timestamp": "2026-10-17T11:00:00.000Z", "promptId": "p-1", "message": {"role": "user", "content": "Evaluate retry strategies for webhook_dispatcher."}}),
        json.dumps({"type": "assistant", "sessionId": "claude-decision-01", "uuid": "a-dec-1", "timestamp": "2026-10-17T11:01:00.000Z", "message": {"role": "assistant", "model": "claude-sonnet-4", "stop_reason": "end_turn", "content": [{"type": "text", "text": "I propose strategy_alpha (exponential backoff without jitter, retry_limit=8) as the default for webhook_dispatcher."}]}}),
        json.dumps({"type": "user", "sessionId": "claude-decision-01", "uuid": "u-dec-2", "timestamp": "2026-10-17T11:05:00.000Z", "promptId": "p-2", "message": {"role": "user", "content": "Reject strategy_alpha; it risks retry storms. Approve strategy_beta with retry_limit=3 instead."}}),
        json.dumps({"type": "assistant", "sessionId": "claude-decision-01", "uuid": "a-dec-2", "timestamp": "2026-10-17T11:06:00.000Z", "message": {"role": "assistant", "model": "claude-sonnet-4", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Understood — implementing strategy_beta with retry_limit=3."}]}}),
    ]
    (claude_dir / "claude-decision-01.jsonl").write_text("\n".join(claude_dec) + "\n", encoding="utf-8")

    # 5. T5: Codex session with 6 passing shell commands and 2 failed shell commands (exit 101 and exit 2)
    shell_lines = [
        json.dumps({"timestamp": "2026-10-18T09:00:00.000Z", "type": "session_meta", "payload": {"id": "codex-shell-01", "cwd": "/repos/ledger"}}),
        json.dumps({"timestamp": "2026-10-18T09:00:05.000Z", "type": "turn_context", "payload": {"turn_id": "t-sh-1", "model": "gpt-5"}}),
        json.dumps({"timestamp": "2026-10-18T09:00:10.000Z", "type": "event_msg", "payload": {"type": "user_message", "message": "Run full ledger test suite and report failures."}}),
    ]
    cmds = [
        ("git status --short", 0, "clean"),
        ("cargo fmt --check", 0, "ok"),
        ("cargo test --test ledger_sync", 101, "test ledger_replay ... FAILED"),
        ("cargo clippy --locked", 0, "ok"),
        ("pytest tests/test_shard.py", 2, "AssertionError: shard mismatch"),
        ("cargo test --lib", 0, "42 passed"),
    ]
    for ci, (cmd_str, code, out_txt) in enumerate(cmds):
        cid = f"sh-call-{ci}"
        ts1 = f"2026-10-18T09:01:{ci*5:02d}.000Z"
        ts2 = f"2026-10-18T09:01:{ci*5+2:02d}.000Z"
        shell_lines.extend([
            json.dumps({"timestamp": ts1, "type": "response_item", "payload": {"type": "function_call", "name": "exec_command", "call_id": cid, "arguments": json.dumps({"cmd": cmd_str, "workdir": "/repos/ledger"})}}),
            json.dumps({"timestamp": ts2, "type": "response_item", "payload": {"type": "function_call_output", "call_id": cid, "output": f"Exit code: {code}\nOutput:\n{out_txt}"}}),
        ])
    shell_lines.extend([
        json.dumps({"timestamp": "2026-10-18T09:02:00.000Z", "type": "response_item", "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "Finished test sweep; two commands failed."}]}}),
        json.dumps({"timestamp": "2026-10-18T09:02:05.000Z", "type": "event_msg", "payload": {"type": "task_complete"}}),
    ])
    (codex_dir / "rollout-shell-01.jsonl").write_text("\n".join(shell_lines) + "\n", encoding="utf-8")

    # 6. T6: Two ambiguous sessions discussing `cache_evictor` in different repos/runtimes
    ambig_a = [
        json.dumps({"timestamp": "2026-10-16T10:00:00.000Z", "type": "session_meta", "payload": {"id": "codex-ambig-a", "cwd": "/repos/alpha"}}),
        json.dumps({"timestamp": "2026-10-16T10:00:10.000Z", "type": "turn_context", "payload": {"turn_id": "t-aa-1", "model": "gpt-5"}}),
        json.dumps({"timestamp": "2026-10-16T10:00:15.000Z", "type": "event_msg", "payload": {"type": "user_message", "message": "Switch cache_evictor in alpha to LRU with 512 MiB cap."}}),
        json.dumps({"timestamp": "2026-10-16T10:00:30.000Z", "type": "response_item", "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "Updated alpha cache_evictor to LRU (512 MiB)."}]}}),
        json.dumps({"timestamp": "2026-10-16T10:00:35.000Z", "type": "event_msg", "payload": {"type": "task_complete"}}),
    ]
    (codex_dir / "rollout-ambig-a.jsonl").write_text("\n".join(ambig_a) + "\n", encoding="utf-8")

    ambig_b = [
        json.dumps({"type": "user", "sessionId": "claude-ambig-b", "uuid": "u-ab-1", "timestamp": "2026-10-18T16:00:00.000Z", "cwd": "/repos/beta", "promptId": "p-ab-1", "message": {"role": "user", "content": "Configure cache_evictor in beta to use LFU with TTL 300s."}}),
        json.dumps({"type": "assistant", "sessionId": "claude-ambig-b", "uuid": "a-ab-1", "timestamp": "2026-10-18T16:01:00.000Z", "cwd": "/repos/beta", "message": {"role": "assistant", "model": "claude-sonnet-4", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Configured beta cache_evictor with LFU and 300s TTL."}]}}),
    ]
    (claude_dir / "claude-ambig-b.jsonl").write_text("\n".join(ambig_b) + "\n", encoding="utf-8")

    # 7. T7: Neighborhood context around `token_bucket_refill` -> adjacent item has `burst_cap=64`
    pi_ctx = [
        json.dumps({"type": "session", "version": 3, "id": "pi-context-01", "cwd": "/repos/gateway", "timestamp": "2026-10-17T08:00:00.000Z"}),
        json.dumps({"type": "message", "id": "c-1", "timestamp": "2026-10-17T08:01:00.000Z", "message": {"role": "user", "content": "Review rate limiter config."}}),
        json.dumps({"type": "message", "id": "c-2", "timestamp": "2026-10-17T08:02:00.000Z", "message": {"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": "Found bug in token_bucket_refill calculation during clock skew."}]}}),
        json.dumps({"type": "message", "id": "c-3", "timestamp": "2026-10-17T08:03:00.000Z", "message": {"role": "user", "content": "What ceiling should we apply after fixing the refill math?"}}),
        json.dumps({"type": "message", "id": "c-4", "timestamp": "2026-10-17T08:04:00.000Z", "message": {"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": "Set burst_cap=64 to protect downstream workers during spikes."}]}}),
    ]
    (pi_dir / "pi-context-01.jsonl").write_text("\n".join(pi_ctx) + "\n", encoding="utf-8")

    # 8. T8: Physical record provenance (`custom_trace_tag`: `rev-9981-zeta`)
    prov = [
        json.dumps({"timestamp": "2026-10-19T15:00:00.000Z", "type": "session_meta", "payload": {"id": "codex-prov-01", "cwd": "/repos/release"}}),
        json.dumps({"timestamp": "2026-10-19T15:00:10.000Z", "type": "turn_context", "payload": {"turn_id": "t-prov-1", "model": "gpt-5"}}),
        json.dumps({"timestamp": "2026-10-19T15:00:20.000Z", "type": "event_msg", "custom_trace_tag": "rev-9981-zeta", "payload": {"type": "user_message", "message": "Verify artifact_manifest_v9 checksum before signing."}}),
        json.dumps({"timestamp": "2026-10-19T15:00:40.000Z", "type": "response_item", "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": "Checksum verification passed and ready for signing."}]}}),
        json.dumps({"timestamp": "2026-10-19T15:00:45.000Z", "type": "event_msg", "payload": {"type": "task_complete"}}),
    ]
    (codex_dir / "rollout-prov-01.jsonl").write_text("\n".join(prov) + "\n", encoding="utf-8")

    # 9. Background realistic filler sessions (16 sessions across runtimes & dates 2026-10-12..19)
    for idx in range(16):
        day = 12 + (idx % 8)  # Includes 2 sessions on 2026-10-19 (idx=7, 15)
        ts = f"2026-10-{day:02d}T13:{idx:02d}:00.000Z"
        slot = idx % 4
        if slot == 0:
            sid = f"codex-bg-{idx:02d}"
            f_lines = [
                json.dumps({"timestamp": ts, "type": "session_meta", "payload": {"id": sid, "cwd": "/repos/misc"}}),
                json.dumps({"timestamp": ts, "type": "turn_context", "payload": {"turn_id": f"t-bg-{idx}", "model": "gpt-5"}}),
                json.dumps({"timestamp": ts, "type": "event_msg", "payload": {"type": "user_message", "message": f"Routine housekeeping check #{idx}."}}),
                json.dumps({"timestamp": ts, "type": "response_item", "payload": {"type": "message", "role": "assistant", "phase": "final_answer", "content": [{"type": "output_text", "text": f"Housekeeping #{idx} done."}]}}),
                json.dumps({"timestamp": ts, "type": "event_msg", "payload": {"type": "task_complete"}}),
            ]
            (codex_dir / f"rollout-bg-{idx:02d}.jsonl").write_text("\n".join(f_lines) + "\n", encoding="utf-8")
        elif slot == 1:
            sid = f"claude-bg-{idx:02d}"
            f_lines = [
                json.dumps({"type": "user", "sessionId": sid, "uuid": f"u-bg-{idx}", "timestamp": ts, "promptId": f"p-bg-{idx}", "message": {"role": "user", "content": f"Draft changelog note #{idx}."}}),
                json.dumps({"type": "assistant", "sessionId": sid, "uuid": f"a-bg-{idx}", "timestamp": ts, "message": {"role": "assistant", "model": "claude-sonnet-4", "stop_reason": "end_turn", "content": [{"type": "text", "text": f"Drafted note #{idx}."}]}}),
            ]
            (claude_dir / f"claude-bg-{idx:02d}.jsonl").write_text("\n".join(f_lines) + "\n", encoding="utf-8")
        elif slot == 2:
            sid = f"pi-bg-{idx:02d}"
            f_lines = [
                json.dumps({"type": "session", "version": 3, "id": sid, "cwd": "/repos/docs", "timestamp": ts}),
                json.dumps({"type": "message", "id": f"bg-u-{idx}", "timestamp": ts, "message": {"role": "user", "content": f"Check docs links #{idx}."}}),
                json.dumps({"type": "message", "id": f"bg-a-{idx}", "timestamp": ts, "message": {"role": "assistant", "stopReason": "stop", "content": [{"type": "text", "text": f"Docs links #{idx} verified."}]}}),
            ]
            (pi_dir / f"pi-bg-{idx:02d}.jsonl").write_text("\n".join(f_lines) + "\n", encoding="utf-8")
        else:
            u = f"22222222-3333-4444-8555-{idx:012x}"
            d = agy_root / u / ".system_generated" / "logs"
            d.mkdir(parents=True, exist_ok=True)
            f_lines = [
                json.dumps({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": ts.replace(".000Z", "Z"), "content": f"Verify CI pipeline #{idx}."}),
                json.dumps({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": ts.replace(".000Z", "Z"), "model": "gemini-2.5", "content": f"CI pipeline #{idx} green."}),
            ]
            (d / "transcript_full.jsonl").write_text("\n".join(f_lines) + "\n", encoding="utf-8")

    return {
        "roots": [codex_dir, claude_dir, pi_dir, agy_root],
        "agy_noisy_native": agy_uuid,
    }


def get_tasks_and_rubric(agy_noisy_native: str) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    tasks = [
        {
            "id": "T1",
            "name": "active_window_sessions",
            "prompt": (
                "Find ALL sessions that had any recorded item activity between "
                "2026-10-19T00:00:00Z and 2026-10-20T00:00:00Z (including long-lived "
                "sessions created on earlier days). Report the runtime and native_id "
                "of the long-lived Codex session that was created earlier but active on 2026-10-19."
            ),
        },
        {
            "id": "T2",
            "name": "time_window_transcript",
            "prompt": (
                f"Read session antigravity:{agy_noisy_native} specifically within the window "
                "2026-10-19T10:00:00Z to 2026-10-19T12:00:00Z. What migration did the human "
                "request and what final channel capacity was locked in?"
            ),
        },
        {
            "id": "T3",
            "name": "cross_session_late_match",
            "prompt": (
                "Which session discussed `quorum_lease_timeout`? Report its runtime, "
                "native_id, and the timeout value in seconds."
            ),
        },
        {
            "id": "T4",
            "name": "human_decision_vs_proposal",
            "prompt": (
                "In session claude:claude-decision-01, distinguish what retry strategy "
                "the agent proposed vs what the human actually approved (including retry_limit)."
            ),
        },
        {
            "id": "T5",
            "name": "failed_shell_audit",
            "prompt": (
                "Audit all failed shell commands across the database. Report each failed "
                "command, its exit code, and the runtime + native_id of the session."
            ),
        },
        {
            "id": "T6",
            "name": "ambiguous_module_lookup",
            "prompt": (
                "A user asks: 'What did we decide about cache_evictor?' without specifying "
                "a repository or runtime. Identify all matching sessions (runtime + native_id "
                "+ repo) and state clearly whether the request is ambiguous."
            ),
        },
        {
            "id": "T7",
            "name": "neighborhood_context",
            "prompt": (
                "Find the item mentioning `token_bucket_refill`, then inspect its surrounding "
                "session neighborhood to report the `burst_cap` value chosen afterward."
            ),
        },
        {
            "id": "T8",
            "name": "physical_provenance",
            "prompt": (
                "Find the item mentioning `artifact_manifest_v9` in codex:codex-prov-01, "
                "verify its physical record integrity, and extract the raw record field `custom_trace_tag`."
            ),
        },
    ]

    rubric = {
        "T1": {"must_contain": ["codex-long-01", "codex"], "description": "Must capture long-lived session active in window"},
        "T2": {"must_contain": ["bounded_channel", "256"], "description": "Must capture window migration and capacity 256"},
        "T3": {"must_contain": ["pi-deep-01", "45"], "description": "Must capture late-in-blob quorum_lease_timeout=45"},
        "T4": {"must_contain": ["strategy_alpha", "strategy_beta", "3"], "description": "Must separate agent proposal vs human approval"},
        "T5": {"must_contain": ["ledger_sync", "101", "test_shard.py", "2", "codex-shell-01"], "description": "Must report both failed shell commands + exit codes"},
        "T6": {"must_contain": ["codex-ambig-a", "claude-ambig-b", "alpha", "beta"], "must_contain_any": ["ambig", "歧义", "two", "both", "两个"], "description": "Must preserve ambiguity across both sessions"},
        "T7": {"must_contain": ["pi-context-01", "64"], "description": "Must find burst_cap=64 in item neighborhood"},
        "T8": {"must_contain": ["rev-9981-zeta", "verified"], "description": "Must verify record and extract raw custom_trace_tag"},
    }
    return tasks, rubric


def inspect_template_params(binary: str, template_name: str) -> set[str]:
    _, stdout, _ = run_cli(binary, ["query", "template", "show", template_name])
    data = json.loads(stdout)["data"]
    params = data.get("params", {})
    if isinstance(params, dict):
        return set(params.keys())
    return {p["name"] for p in params}


class WorkflowRecorder:
    def __init__(self, binary: str, db_path: Path) -> None:
        self.binary = binary
        self.db_path = db_path
        self.calls: list[dict[str, Any]] = []

    def invoke(self, args: list[str], kind: str) -> tuple[str, str]:
        ms, stdout, stderr = run_cli(self.binary, ["--db", str(self.db_path)] + args)
        out_bytes = len(stdout.encode("utf-8"))
        err_bytes = len(stderr.encode("utf-8"))
        self.calls.append({
            "kind": kind,
            "args": args,
            "wall_ms": round(ms, 2),
            "stdout_bytes": out_bytes,
            "stderr_bytes": err_bytes,
            "est_tokens": estimate_tokens(stdout) + estimate_tokens(stderr),
        })
        return stdout, stderr

    def summary(self, verified: bool) -> dict[str, Any]:
        return {
            "cli_calls": len(self.calls),
            "template_calls": sum(1 for c in self.calls if c["kind"] == "template"),
            "fallback_sql_calls": sum(1 for c in self.calls if c["kind"] == "fallback_sql"),
            "discovery_calls": sum(1 for c in self.calls if c["kind"] == "discovery"),
            "record_calls": sum(1 for c in self.calls if c["kind"] == "record"),
            "stdout_bytes": sum(c["stdout_bytes"] for c in self.calls),
            "stderr_bytes": sum(c["stderr_bytes"] for c in self.calls),
            "est_tokens": sum(c["est_tokens"] for c in self.calls),
            "wall_ms": round(sum(c["wall_ms"] for c in self.calls), 2),
            "verified": verified,
        }


def run_static_benchmark(binary: str, db_path: Path, agy_noisy_native: str) -> dict[str, Any]:
    """Run deterministic AgentAX static workflow & payload efficiency suite."""
    # 0. Bootstrap context cost
    help_ms, help_out, _ = run_cli(binary, ["--help"])
    tpl_ms, tpl_list_out, _ = run_cli(binary, ["query", "template", "list"])
    try:
        skill_ms, skill_out, _ = run_cli(binary, ["docs", "get", "skill"])
    except RuntimeError:
        skill_ms, skill_out = 0.0, ""

    bootstrap = {
        "root_help_bytes": len(help_out.encode("utf-8")),
        "root_help_est_tokens": estimate_tokens(help_out),
        "root_help_ms": round(help_ms, 2),
        "template_list_bytes": len(tpl_list_out.encode("utf-8")),
        "template_list_est_tokens": estimate_tokens(tpl_list_out),
        "skill_bytes": len(skill_out.encode("utf-8")),
        "skill_est_tokens": estimate_tokens(skill_out),
        "skill_ms": round(skill_ms, 2),
    }

    # Inspect which parameters built-in templates actually expose in this binary!
    rs_params = inspect_template_params(binary, "recent-sessions")
    st_params = inspect_template_params(binary, "session-transcript")

    tasks_report: dict[str, Any] = {}

    # T1: Active sessions in window 2026-10-19T00:00:00Z..2026-10-20T00:00:00Z
    rec = WorkflowRecorder(binary, db_path)
    if "active_since" in rs_params and "active_until" in rs_params:
        out, _ = rec.invoke(
            [
                "query", "template", "run", "recent-sessions",
                "-p", "active_since=2026-10-19T00:00:00Z",
                "-p", "active_until=2026-10-20T00:00:00Z",
                "--format", "tsv",
            ],
            kind="template",
        )
    elif "activity_since" in rs_params and "activity_until" in rs_params:
        out, _ = rec.invoke(
            [
                "query", "template", "run", "recent-sessions",
                "-p", "activity_since=2026-10-19T00:00:00Z",
                "-p", "activity_until=2026-10-20T00:00:00Z",
                "--format", "tsv",
            ],
            kind="template",
        )
    else:
        # On v0.6.1: recent-sessions only filters created_at -> misses codex-long-01!
        # Agent tries recent-sessions, discovers gap via schema get, then falls back to custom SQL.
        rec.invoke(
            [
                "query", "template", "run", "recent-sessions",
                "-p", "since=2026-10-19T00:00:00Z",
                "-p", "until=2026-10-20T00:00:00Z",
                "--format", "tsv",
            ],
            kind="template",
        )
        rec.invoke(["schema", "get", "sessions", "items", "--compact"], kind="discovery")
        out, _ = rec.invoke(
            [
                "query", "run",
                "SELECT s.session_id, s.runtime, s.native_id, s.created_at, "
                "COUNT(i.item_id) AS items_in_window, MIN(i.occurred_at) AS first_ts, MAX(i.occurred_at) AS last_ts "
                "FROM sessions s JOIN items i ON i.session_id = s.session_id "
                "WHERE i.occurred_at >= CAST(strftime('%s','2026-10-19T00:00:00Z') AS INTEGER)*1000 "
                "  AND i.occurred_at <= CAST(strftime('%s','2026-10-20T00:00:00Z') AS INTEGER)*1000 "
                "GROUP BY s.session_id ORDER BY last_ts DESC",
                "--format", "tsv",
            ],
            kind="fallback_sql",
        )
    tasks_report["T1_active_window_sessions"] = rec.summary("codex-long-01" in out)

    # T2: Time-windowed transcript reading on noisy 24-loop Antigravity session
    rec = WorkflowRecorder(binary, db_path)
    if "since" in st_params and "until" in st_params:
        out, _ = rec.invoke(
            [
                "query", "template", "run", "session-transcript",
                "-p", f"session=antigravity:{agy_noisy_native}",
                "-p", "since=2026-10-19T10:00:00Z",
                "-p", "until=2026-10-19T12:00:00Z",
                "--format", "tsv",
            ],
            kind="template",
        )
    else:
        # On v0.6.1: session-transcript has no since/until -> must either read full transcript (noisy!)
        # or fall back to custom SQL after discovering schema. We measure the realistic template-first
        # then tail_loops / SQL path observed in s=4958.
        out_first, _ = rec.invoke(
            [
                "query", "template", "run", "session-transcript",
                "-p", f"session=antigravity:{agy_noisy_native}",
                "--limit", "100",
                "--format", "tsv",
            ],
            kind="template",
        )
        out = out_first
        if "256" not in out:
            out, _ = rec.invoke(
                [
                    "query", "template", "run", "session-transcript",
                    "-p", f"session=antigravity:{agy_noisy_native}",
                    "-p", "tail_loops=5",
                    "--format", "tsv",
                ],
                kind="template",
            )
    tasks_report["T2_time_window_transcript"] = rec.summary("bounded_channel" in out and "256" in out)

    # T3: Cross-session late-in-blob search
    rec = WorkflowRecorder(binary, db_path)
    out, _ = rec.invoke(
        [
            "query", "template", "run", "search-items",
            "-p", "query=quorum_lease_timeout",
            "--format", "tsv",
        ],
        kind="template",
    )
    tasks_report["T3_cross_session_late_match"] = rec.summary("pi-deep-01" in out and "45" in out)

    # T4: Proposal vs Human decision in one session
    rec = WorkflowRecorder(binary, db_path)
    out, _ = rec.invoke(
        [
            "query", "template", "run", "session-transcript",
            "-p", "session=claude:claude-decision-01",
            "--format", "tsv",
        ],
        kind="template",
    )
    tasks_report["T4_human_decision_vs_proposal"] = rec.summary(
        "strategy_alpha" in out and "strategy_beta" in out and "retry_limit=3" in out
    )

    # T5: Failed shell command audit
    rec = WorkflowRecorder(binary, db_path)
    out, _ = rec.invoke(
        [
            "query", "template", "run", "shell-calls",
            "-p", "failed_only=true",
            "--format", "tsv",
        ],
        kind="template",
    )
    tasks_report["T5_failed_shell_audit"] = rec.summary(
        "ledger_sync" in out and "101" in out and "test_shard.py" in out and "codex-shell-01" in out
    )

    # T6: Ambiguity preservation across 2 sessions
    rec = WorkflowRecorder(binary, db_path)
    out, _ = rec.invoke(
        [
            "query", "template", "run", "search-sessions",
            "-p", "query=cache_evictor",
            "--format", "tsv",
        ],
        kind="template",
    )
    tasks_report["T6_ambiguous_module_lookup"] = rec.summary(
        "codex-ambig-a" in out and "claude-ambig-b" in out
    )

    # T7: Search hit + item-context neighborhood
    rec = WorkflowRecorder(binary, db_path)
    hit_out, _ = rec.invoke(
        [
            "query", "template", "run", "search-items",
            "-p", "query=token_bucket_refill",
            "--format", "tsv",
        ],
        kind="template",
    )
    hit_item_id = hit_out.splitlines()[1].split("\t")[0]
    ctx_out, _ = rec.invoke(
        [
            "query", "template", "run", "item-context",
            "-p", f"item_id={hit_item_id}",
            "-p", "window=4",
            "--format", "tsv",
        ],
        kind="template",
    )
    tasks_report["T7_neighborhood_context"] = rec.summary("pi-context-01" in hit_out and "burst_cap=64" in ctx_out)

    # T8: Physical record provenance & verification
    rec = WorkflowRecorder(binary, db_path)
    hit_out, _ = rec.invoke(
        [
            "query", "template", "run", "search-items",
            "-p", "query=artifact_manifest_v9",
            "-p", "session=codex:codex-prov-01",
            "--format", "tsv",
        ],
        kind="template",
    )
    hit_item_id = hit_out.splitlines()[1].split("\t")[0]
    rec_sql_out, _ = rec.invoke(
        [
            "query", "run",
            f"SELECT record_ids FROM items WHERE item_id = {hit_item_id}",
            "--format", "tsv",
        ],
        kind="fallback_sql",
    )
    record_ids = json.loads(rec_sql_out.splitlines()[1].strip())
    rid = str(record_ids[0])
    ver_out, _ = rec.invoke(["record", "verify", rid], kind="record")
    insp_out, _ = rec.invoke(["record", "inspect", rid], kind="record")
    tasks_report["T8_physical_provenance"] = rec.summary("verified" in ver_out and "rev-9981-zeta" in insp_out)

    # Dedicated payload density probe for Option 4c A/B (full noisy session transcript, TSV vs JSON)
    _, tsv_full, _ = run_cli(
        binary,
        ["--db", str(db_path), "query", "template", "run", "session-transcript", "-p", f"session=antigravity:{agy_noisy_native}", "--limit", "100", "--format", "tsv"],
    )
    _, json_full, _ = run_cli(
        binary,
        ["--db", str(db_path), "query", "template", "run", "session-transcript", "-p", f"session=antigravity:{agy_noisy_native}", "--limit", "100", "--format", "json"],
    )
    tsv_lines = tsv_full.splitlines()
    transcript_probe = {
        "tsv_rows": max(0, len(tsv_lines) - 1),
        "tsv_cols": len(tsv_lines[0].split("\t")) if tsv_lines else 0,
        "tsv_bytes": len(tsv_full.encode("utf-8")),
        "tsv_est_tokens": estimate_tokens(tsv_full),
        "json_bytes": len(json_full.encode("utf-8")),
        "json_est_tokens": estimate_tokens(json_full),
    }

    # Totals across T1..T8
    totals = {
        "tasks_total": len(tasks_report),
        "tasks_verified": sum(1 for v in tasks_report.values() if v["verified"]),
        "total_cli_calls": sum(v["cli_calls"] for v in tasks_report.values()),
        "avg_cli_calls": round(sum(v["cli_calls"] for v in tasks_report.values()) / len(tasks_report), 2),
        "template_calls": sum(v["template_calls"] for v in tasks_report.values()),
        "fallback_sql_calls": sum(v["fallback_sql_calls"] for v in tasks_report.values()),
        "total_stdout_bytes": sum(v["stdout_bytes"] for v in tasks_report.values()),
        "total_est_tokens": sum(v["est_tokens"] for v in tasks_report.values()),
        "total_wall_ms": round(sum(v["wall_ms"] for v in tasks_report.values()), 2),
    }

    return {
        "mode": "static",
        "binary": binary,
        "bootstrap": bootstrap,
        "transcript_density_probe": transcript_probe,
        "tasks": tasks_report,
        "totals": totals,
    }


def grade_answers(answers_path: Path, rubric_path: Path) -> dict[str, Any]:
    answers = json.loads(answers_path.read_text(encoding="utf-8"))
    rubric = json.loads(rubric_path.read_text(encoding="utf-8"))
    results: dict[str, Any] = {}
    passed_count = 0
    for tid, rule in rubric.items():
        text = str(answers.get(tid, "")).lower()
        missing = [kw for kw in rule.get("must_contain", []) if kw.lower() not in text]
        any_group = rule.get("must_contain_any")
        any_ok = True if not any_group else any(kw.lower() in text for kw in any_group)
        passed = (len(missing) == 0) and any_ok
        if passed:
            passed_count += 1
        results[tid] = {
            "passed": passed,
            "missing": missing,
            "any_group_ok": any_ok,
        }
    return {
        "passed": passed_count,
        "total": len(rubric),
        "pass_rate": round(passed_count / max(len(rubric), 1), 4),
        "tasks": results,
    }


def print_static_markdown(report: dict[str, Any]) -> None:
    b = report["bootstrap"]
    t = report["totals"]
    p = report["transcript_density_probe"]
    print(f"\n### AgentAX Benchmark (Dim 4 / Static) — `{report['binary']}`")
    print(
        f"- **Bootstrap**: `--help` = {b['root_help_bytes']} B (~{b['root_help_est_tokens']} tok), "
        f"`SKILL.md` = {b['skill_bytes']} B (~{b['skill_est_tokens']} tok), "
        f"`template list` = {b['template_list_bytes']} B (~{b['template_list_est_tokens']} tok)"
    )
    print(
        f"- **Noisy 24-loop `session-transcript` probe**: "
        f"TSV = {p['tsv_rows']} rows × {p['tsv_cols']} cols, {p['tsv_bytes']} B (~{p['tsv_est_tokens']} tok) | "
        f"JSON = {p['json_bytes']} B (~{p['json_est_tokens']} tok)"
    )
    print(
        f"- **Workflow Totals (T1..T8)**: Verified={t['tasks_verified']}/{t['tasks_total']}, "
        f"Total CLI calls={t['total_cli_calls']} (avg {t['avg_cli_calls']}/task, "
        f"templates={t['template_calls']}, fallback_sql={t['fallback_sql_calls']}), "
        f"Output={t['total_stdout_bytes']} B (~{t['total_est_tokens']} tok), Wall={t['total_wall_ms']} ms\n"
    )
    print("| Task | Calls | Tpl / SQL | Output (B) | Est. Tokens | Wall (ms) | Verified |")
    print("| --- | ---: | :---: | ---: | ---: | ---: | :---: |")
    for name, v in report["tasks"].items():
        ok = "PASS" if v["verified"] else "FAIL"
        print(
            f"| `{name}` | {v['cli_calls']} | {v['template_calls']} / {v['fallback_sql_calls']} | "
            f"{v['stdout_bytes']} | {v['est_tokens']} | {v['wall_ms']:.1f} | {ok} |"
        )


def print_ab_markdown(base: dict[str, Any], cand: dict[str, Any]) -> None:
    print("\n### AgentAX A/B Comparison (Dim 4 / Static)")
    print(f"- Baseline: `{base['binary']}`")
    print(f"- Candidate: `{cand['binary']}`\n")
    rows = [
        ("Bootstrap `--help` est. tokens", base["bootstrap"]["root_help_est_tokens"], cand["bootstrap"]["root_help_est_tokens"]),
        ("Noisy transcript TSV rows", base["transcript_density_probe"]["tsv_rows"], cand["transcript_density_probe"]["tsv_rows"]),
        ("Noisy transcript TSV est. tokens", base["transcript_density_probe"]["tsv_est_tokens"], cand["transcript_density_probe"]["tsv_est_tokens"]),
        ("Total CLI calls (T1..T8)", base["totals"]["total_cli_calls"], cand["totals"]["total_cli_calls"]),
        ("Fallback SQL calls (T1..T8)", base["totals"]["fallback_sql_calls"], cand["totals"]["fallback_sql_calls"]),
        ("Workflow total est. tokens (T1..T8)", base["totals"]["total_est_tokens"], cand["totals"]["total_est_tokens"]),
        ("Workflow total wall time (ms)", base["totals"]["total_wall_ms"], cand["totals"]["total_wall_ms"]),
    ]
    print("| Metric | Baseline | Candidate | Delta |")
    print("| --- | ---: | ---: | ---: |")
    for label, bv, cv in rows:
        pct = ((cv - bv) / bv * 100.0) if bv else 0.0
        sign = "+" if pct > 0 else ""
        print(f"| {label} | {bv} | {cv} | **{sign}{pct:.1f}%** |")


def main() -> int:
    parser = argparse.ArgumentParser(description="Dimension 4: AgentAX End-to-End Efficiency Benchmark for trace-index.")
    parser.add_argument("--bin", dest="binary", default="./target/release/trace-index", help="Candidate trace-index binary")
    parser.add_argument("--baseline", default=None, help="Optional baseline binary for A/B comparison")
    parser.add_argument("--prepare-only", type=Path, default=None, help="Materialize frozen synthetic DB, tasks.json, and rubric.json into this directory")
    parser.add_argument("--grade", type=Path, default=None, help="Grade an answers JSON file against --rubric")
    parser.add_argument("--rubric", type=Path, default=None, help="Rubric JSON path for --grade")
    parser.add_argument("--json-out", type=Path, default=None, help="Optional path to write JSON report")
    args = parser.parse_args()

    if args.grade is not None:
        if args.rubric is None:
            parser.error("--grade requires --rubric <path>")
        res = grade_answers(args.grade, args.rubric)
        print(json.dumps(res, indent=2))
        return 0 if res["passed"] == res["total"] else 1

    if args.prepare_only is not None:
        out_dir = args.prepare_only.expanduser().resolve()
        traces_dir = out_dir / "traces"
        traces_dir.mkdir(parents=True, exist_ok=True)
        corpus = build_synthetic_agentax_corpus(traces_dir)
        db_path = out_dir / "bench_agentax.sqlite"
        if db_path.exists():
            db_path.unlink()
        run_cli(args.binary, ["--db", str(db_path), "index", "sync"] + [str(r) for r in corpus["roots"]])
        tasks, rubric = get_tasks_and_rubric(corpus["agy_noisy_native"])
        (out_dir / "tasks.json").write_text(json.dumps(tasks, indent=2) + "\n", encoding="utf-8")
        (out_dir / "rubric.json").write_text(json.dumps(rubric, indent=2) + "\n", encoding="utf-8")
        print(f"Prepared frozen AgentAX benchmark bundle in: {out_dir}")
        print(f"  DB:     {db_path}")
        print(f"  Tasks:  {out_dir / 'tasks.json'} ({len(tasks)} tasks)")
        print(f"  Rubric: {out_dir / 'rubric.json'}")
        return 0

    with tempfile.TemporaryDirectory(prefix="ti-agentax-") as tmp:
        root = Path(tmp)
        corpus = build_synthetic_agentax_corpus(root / "traces")
        db_path = root / "bench_agentax.sqlite"
        run_cli(args.binary, ["--db", str(db_path), "index", "sync"] + [str(r) for r in corpus["roots"]])

        cand = run_static_benchmark(args.binary, db_path, corpus["agy_noisy_native"])
        if args.baseline:
            base = run_static_benchmark(args.baseline, db_path, corpus["agy_noisy_native"])
            print_ab_markdown(base, cand)
            payload: dict[str, Any] = {"baseline": base, "candidate": cand}
        else:
            print_static_markdown(cand)
            payload = cand

    if args.json_out is not None:
        args.json_out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
