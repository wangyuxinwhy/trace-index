use serde_json::{Value, json};

use super::*;
use crate::adapters::adapter::{AdapterKind, detect};

fn header() -> Value {
    json!({"type":"session","version":4,"id":"test-session","cwd":"/workspace","createdAt":1000})
}
#[allow(clippy::needless_pass_by_value)]
fn event(kind: &str, data: Value) -> Value {
    json!({"type":kind,"seq":9999,"time":1234,"data":data})
}
#[allow(clippy::needless_pass_by_value)]
fn project(events: Vec<Value>) -> SessionProjection {
    project_with_header(header(), events)
}
#[allow(clippy::needless_pass_by_value)]
fn project_with_header(hdr: Value, events: Vec<Value>) -> SessionProjection {
    let mut projector = DshProjector::new(1024);
    projector.push(0, &hdr);
    for (i, value) in events.iter().enumerate() {
        projector.push(i as u64 + 1, value);
    }
    projector.finish().pop().unwrap()
}
fn human(text: &str) -> Value {
    event(
        "user/message",
        json!({"source":{"kind":"user"},"content":[{"type":"text","text":text}]}),
    )
}
fn assistant(finish: Option<&str>, usage: Option<Value>) -> Value {
    let mut data = json!({"turn":1,"message":{"source":{"kind":"model","model":"physical-model"},"content":[
        {"type":"reasoning","text":"check"},{"type":"text","text":"answer"},
        {"type":"tool-call","id":"call","name":"bash","arguments":"{}"}
    ]},"stream":[]});
    if let Some(finish) = finish {
        data["stream"] = json!([{"chunk":{"type":"finish","reason":{"kind":finish}}}]);
    }
    if let Some(usage) = usage {
        data["usage"] = usage;
    }
    event("assistant/message", data)
}

#[test]
fn detects_v4_before_pi_accepts_omitted_cwd_and_rejects_invalid_dsh_headers() {
    assert_eq!(
        detect(&serde_json::to_vec(&header()).unwrap()).unwrap(),
        AdapterKind::Dsh
    );
    // Valid `_no-cwd` DSH v4 header omits `cwd`.
    let no_cwd = json!({"type":"session","version":4,"id":"no-cwd-session","createdAt":1000});
    assert_eq!(
        detect(&serde_json::to_vec(&no_cwd).unwrap()).unwrap(),
        AdapterKind::Dsh
    );
    let projected = project_with_header(no_cwd, vec![]);
    assert_eq!(projected.session_uuid, "no-cwd-session");
    assert!(projected.cwd.is_none());

    for (key, value) in [
        ("version", json!(3)),
        ("createdAt", Value::Null),
        ("id", json!("")),
        ("cwd", Value::Null),
        ("cwd", json!(42)),
    ] {
        let mut h = header();
        h[key] = value;
        assert!(detect(&serde_json::to_vec(&h).unwrap()).is_err(), "{h}");
    }
    assert_eq!(
        detect(br#"{"type":"session","id":"pi","cwd":"/repo","version":3}"#).unwrap(),
        AdapterKind::Pi
    );
    assert_eq!(record_facts(&header()).ts_ms, Some(1000));
    let e = event("tool/call", json!({}));
    assert_eq!(record_facts(&e).native_type, "tool/call");
    assert_eq!(record_facts(&e).ts_ms, Some(1234));
}

#[test]
fn boundaries_metadata_and_human_roles_use_physical_witnesses() {
    let s = project(vec![
        event("model/selection", json!({"model":"selected"})),
        event("session/title", json!({"title":"Example"})),
        event("turn/start", json!({"turn":7})),
        human("opening"),
        human("correction"),
        event("turn/end", json!({"turn":8,"reason":{"kind":"completed"}})),
        event("turn/end", json!({"turn":7,"reason":{"kind":"completed"}})),
        human("next opening"),
        event("turn/start", json!({"turn":8})),
        human("new turn"),
    ]);
    assert_eq!(s.session_uuid, "test-session");
    assert!(s.identity_confirmed);
    assert_eq!(s.cwd.as_deref(), Some("/workspace"));
    assert_eq!(s.started_at, Some(1000));
    assert_eq!(s.title.as_deref(), Some("Example"));
    assert_eq!(s.loops.len(), 2);
    let turn = &s.loops[0];
    assert_eq!(turn.native_id.as_deref(), Some("7"));
    assert_eq!(turn.start_seq, 3);
    assert_eq!(turn.end_record_seq, Some(7));
    assert_eq!(turn.outcome, Some(LoopOutcome::Completed));
    assert_eq!(turn.model.as_ref().unwrap().id, "selected");
    assert!(turn.usage.is_none());
    assert_eq!(turn.items[0].semantic_role, semantic::HUMAN_REQUEST);
    assert_eq!(turn.items[1].semantic_role, semantic::HUMAN_STEERING);
    assert_eq!(s.loops[1].items[0].semantic_role, semantic::HUMAN_REQUEST);
    assert!(s.loops[1].end_record_seq.is_none());
    assert_eq!(
        s.items.last().unwrap().semantic_role,
        semantic::HUMAN_REQUEST
    );
    assert_eq!(turn.items[0].record_seq, 4);
}

#[test]
fn runtime_injections_and_control_records_never_become_human_requests_or_raw_json_dumps() {
    let kinds = [
        "agent/inbox/spliced",
        "approval/asked",
        "approval/decided",
        "approval/policy",
        "command/done",
        "command/run",
        "compaction/end",
        "compaction/prune",
        "compaction/start",
        "deliverables/presented",
        "goal/change",
        "job/registered",
        "job/settled",
        "llm/retry",
        "llm/retry-started",
        "model/selection",
        "permission/preset",
        "request/context",
        "sandbox/mode",
        "session/end-seed",
        "session/title-llm-request",
        "step/end",
        "step/start",
        "subagent/catalog",
        "subagent/descriptor",
        "todo/write",
        "workspace/changes",
        "future/event",
    ];
    let mut events = vec![event("turn/start", json!({"turn":1}))];
    for kind in kinds {
        events.push(event(
            kind,
            json!({"message":{"role":"user","content":[{"type":"text","text":"injected"}]},"content":[{"type":"text","text":"injected"}],"header":{"messages":[{"role":"user"}]}}),
        ));
    }
    // Empty system/message and opaque developer/message must stay physical Records.
    events.push(event(
        "system/message",
        json!({"turn":1,"step":1,"message":{"role":"system","content":[]}}),
    ));
    events.push(event(
        "developer/message",
        json!({"turn":1,"step":1,"message":{"role":"developer","content":[{"type":"tool-addition","toolName":"extra_tool"}]}}),
    ));
    events.push(event(
        "request/header",
        json!({"header":{"config":{"provider":"deepseek","model":"m1","reasoningEffort":"high"},"tools":[{"name":"bash","description":"huge schema","parameters":{}}]}}),
    ));
    for source in [
        json!({"kind":"goal"}),
        json!({"kind":"agent","form":"relay"}),
        json!({"kind":"skill","form":"instructions"}),
        json!({"kind":"context","form":"snapshot"}),
        json!({"kind":"tools","form":"catalog"}),
        Value::Null,
    ] {
        events.push(event(
            "user/message",
            json!({"source":source,"content":[{"type":"text","text":"context"}]}),
        ));
    }
    let s = project(events);
    let all_items: Vec<_> = s
        .items
        .iter()
        .chain(s.loops.iter().flat_map(|l| &l.items))
        .collect();
    assert!(
        all_items
            .iter()
            .all(|i| i.semantic_role.starts_with("runtime.") && !i.searchable)
    );
    // Inbox splices, model/selection, request/context, and empty system/message emit no Items.
    // Only developer/message (1) + request/header with tools (1) + 6 synthetic user/messages = 8.
    assert_eq!(all_items.len(), 8);
    assert_eq!(
        all_items[0].preview.as_ref().unwrap().text.as_deref(),
        Some("tool updates: +extra_tool")
    );
    assert_eq!(
        all_items[1].preview.as_ref().unwrap().text.as_deref(),
        Some("tools: bash")
    );
    assert!(
        all_items
            .iter()
            .any(|i| i.semantic_role == semantic::RUNTIME_INSTRUCTIONS)
    );
    assert!(
        all_items
            .iter()
            .any(|i| i.semantic_role == semantic::RUNTIME_INTERNAL_CONTEXT)
    );
}

#[test]
fn assistant_blocks_finish_interruption_and_empty_reasoning_preserve_invariants() {
    for (finish, role, heuristic) in [
        (Some("stop"), semantic::AGENT_FINAL_ANSWER, false),
        (Some("tool-calls"), semantic::AGENT_COMMENTARY, false),
        (None, semantic::AGENT_COMMENTARY, true),
    ] {
        let s = project(vec![
            event("turn/start", json!({"turn":1})),
            assistant(finish, None),
        ]);
        let items = &s.loops[0].items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].semantic_role, semantic::AGENT_REASONING);
        assert!(matches!(
            items[0].detail,
            ItemDetail::Reasoning {
                representation: ReasoningRepresentation::Full
            }
        ));
        assert_eq!(items[1].semantic_role, role);
        assert_eq!(semantic::basis_is_heuristic(&items[1].basis), heuristic);
        assert_eq!(s.loops[0].model.as_ref().unwrap().id, "physical-model");
    }
    let mut a = assistant(Some("stop"), None);
    a["data"]["interrupted"] = json!(true);
    let s = project(vec![a]);
    assert_eq!(s.items[1].semantic_role, semantic::AGENT_COMMENTARY);

    // Empty or missing reasoning text becomes Unavailable with preview=None.
    let empty_reasoning = event(
        "assistant/message",
        json!({"turn":1,"message":{"source":{"kind":"model","model":"m"},"content":[
            {"type":"reasoning","text":""},
            {"type":"reasoning"},
            {"type":"text","text":"done"}
        ]},"stream":[{"chunk":{"type":"finish","reason":{"kind":"stop"}}}]}),
    );
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        empty_reasoning,
    ]);
    let items = &s.loops[0].items;
    assert_eq!(items.len(), 3);
    for idx in [0, 1] {
        assert_eq!(items[idx].semantic_role, semantic::AGENT_REASONING);
        assert!(items[idx].preview.is_none());
        assert!(matches!(
            items[idx].detail,
            ItemDetail::Reasoning {
                representation: ReasoningRepresentation::Unavailable
            }
        ));
    }
}

#[test]
fn model_metadata_merges_request_header_selection_and_context_without_wiping() {
    let s = project(vec![
        event(
            "request/header",
            json!({"header":{"config":{"provider":"deepseek","model":"deepseek-flash","reasoningEffort":"high"}}}),
        ),
        event(
            "request/context",
            json!({"provider":"deepseek","model":"deepseek-flash","contextWindow":128_000}),
        ),
        event("turn/start", json!({"turn":1})),
        assistant(Some("stop"), None),
        event("turn/end", json!({"turn":1,"reason":{"kind":"completed"}})),
        event("turn/start", json!({"turn":2})),
        event(
            "model/selection",
            json!({"provider":"deepseek","model":"deepseek-flash","reasoningEffort":"medium"}),
        ),
        event("turn/end", json!({"turn":2,"reason":{"kind":"completed"}})),
        event("turn/start", json!({"turn":3})),
        event(
            "request/header",
            json!({"header":{"config":{"provider":"deepseek","model":"deepseek-other"}}}),
        ),
        event("turn/end", json!({"turn":3,"reason":{"kind":"completed"}})),
    ]);
    // Turn 1 inherits deepseek-flash + high + 128000, then assistant switches to physical-model (clears stale effort/window).
    assert_eq!(
        s.loops[0].model,
        Some(Model {
            id: "physical-model".to_owned(),
            effort: None,
            context_window: None,
        })
    );
    // Turn 2 updates effort to medium while preserving context_window=128000 for deepseek-flash.
    assert_eq!(
        s.loops[1].model,
        Some(Model {
            id: "deepseek-flash".to_owned(),
            effort: Some("medium".to_owned()),
            context_window: Some(128_000),
        })
    );
    // Turn 3 switches to a different model id without effort/contextWindow: stale values are cleared.
    assert_eq!(
        s.loops[2].model,
        Some(Model {
            id: "deepseek-other".to_owned(),
            effort: None,
            context_window: None,
        })
    );
}

#[test]
fn usage_sums_disjoint_buckets_and_failed_attempts_without_usage_preserve_committed_usage() {
    let all = json!({"inputTokens":10,"cacheReadTokens":20,"cacheWriteTokens":3,"outputTokens":7,"reasoningTokens":2,"totalTokens":40});
    let u = normalize_usage(&all).unwrap();
    assert_eq!(
        (u.input, u.output, u.cached, u.cache_write, u.reasoning),
        (33, 7, Some(20), Some(3), Some(2))
    );
    let missing =
        normalize_usage(&json!({"inputTokens":10,"outputTokens":7,"totalTokens":40})).unwrap();
    assert_eq!(missing.input, 33);
    assert_eq!(missing.cached, None);
    assert_eq!(missing.cache_write, None);
    assert_eq!(missing.reasoning, None);
    assert!(normalize_usage(&json!({"inputTokens":10,"outputTokens":7})).is_none());
    for bad in [
        json!({"inputTokens":-1,"outputTokens":2}),
        json!({"inputTokens":1,"outputTokens":2,"totalTokens":2}),
        json!({"inputTokens":1,"outputTokens":2,"totalTokens":3,"reasoningTokens":3}),
        json!({"inputTokens":1,"outputTokens":2,"cacheReadTokens":null,"totalTokens":3}),
        json!({"inputTokens":u64::MAX,"outputTokens":2,"cacheReadTokens":1}),
    ] {
        assert!(normalize_usage(&bad).is_none(), "{bad}");
    }
    let mut fallback = assistant(Some("stop"), None);
    fallback["data"]["stream"] = json!([{"chunk":{"type":"usage","usage":all}}]);
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        assistant(Some("stop"), Some(all.clone())),
        fallback,
    ]);
    assert_eq!(s.loops[0].usage.unwrap().input, 66);

    // Failed/retried attempt with no usage chunk does NOT wipe out committed Loop usage.
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        event(
            "assistant/attempt",
            json!({"turn":1,"step":1,"stream":[{"chunk":{"type":"finish","reason":{"kind":"error"}}}]}),
        ),
        assistant(Some("stop"), Some(all.clone())),
    ]);
    assert_eq!(s.loops[0].usage.unwrap().input, 33);

    // An explicitly malformed/inconsistent usage payload invalidates the Loop aggregate.
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        assistant(Some("stop"), Some(all)),
        event(
            "assistant/attempt",
            json!({"turn":1,"step":2,"stream":[{"chunk":{"type":"usage","usage":{"inputTokens":10,"outputTokens":2,"totalTokens":1}}}]}),
        ),
    ]);
    assert!(s.loops[0].usage.is_none());
}

#[test]
fn tool_outputs_correlate_bash_and_pwsh_markers_and_deduplicate_compaction() {
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        event(
            "tool/call",
            json!({"callId":"c","name":"bash","arguments":"{\"command\":\"printf ok | cat\",\"workdir\":\"/tmp\"}"}),
        ),
        event(
            "tool/result",
            json!({"message":{"toolCallId":"c","isError":false,"content":[{"type":"text","text":"oops\n[exit code: 9]"}]}}),
        ),
        event(
            "tool/result",
            json!({"message":{"toolCallId":"c","content":[{"type":"text","text":"success without exit marker"}]}}),
        ),
        event(
            "tool/result",
            json!({"message":{"toolCallId":"c","isError":false,"content":[{"type":"text","text":"partial\n[timed out after 30000ms]\n[killed by signal: SIGKILL]"}]}}),
        ),
        event(
            "tool/call",
            json!({"callId":"p","name":"pwsh","arguments":"{\"command\":\"exit 5\"}"}),
        ),
        event(
            "tool/result",
            json!({"message":{"toolCallId":"p","isError":false,"content":[{"type":"text","text":"boom\n[exit code: 5]"}]}}),
        ),
        event(
            "tool/call",
            json!({"callId":"other","name":"read","arguments":"{}"}),
        ),
        event(
            "tool/result",
            json!({"message":{"toolCallId":"other","isError":true,"content":[{"type":"text","text":"[exit code: 8]"}]}}),
        ),
        event(
            "compaction/summary",
            json!({"compactionId":"cmp-1","summary":[{"type":"text","text":"retained summary"}]}),
        ),
        event(
            "user/message",
            json!({"source":{"kind":"compact-checkpoint","compactionId":"cmp-1"},"content":[{"type":"text","text":"retained summary"}]}),
        ),
    ]);
    let items = &s.loops[0].items;
    let ItemDetail::ToolCall {
        call_id,
        cmd,
        cmd_lang,
        workdir,
        ..
    } = &items[0].detail
    else {
        panic!()
    };
    assert_eq!(call_id, "c");
    assert_eq!(cmd.as_deref(), Some("printf ok | cat"));
    assert_eq!(*cmd_lang, Some("shell"));
    assert_eq!(workdir.as_deref(), Some("/tmp"));
    for (index, exit, failed) in [
        (1, Some(9), Some(true)),
        (2, None, None),
        (3, None, Some(true)),
        (5, Some(5), Some(true)),
        (7, None, Some(true)),
    ] {
        let ItemDetail::ToolOutput { facts, .. } = &items[index].detail else {
            panic!()
        };
        assert_eq!(facts.exit_code, exit, "index={index}");
        assert_eq!(facts.nonzero_exit, failed, "index={index}");
    }
    // Compaction summary + immediate compact-checkpoint produce ONE Item citing both records.
    assert_eq!(items.len(), 9);
    assert_eq!(items[8].semantic_role, semantic::RUNTIME_COMPACTION);
    assert_eq!(items[8].record_seq, 10);
    assert_eq!(items[8].secondary_seqs, [11]);
    assert_eq!(
        items[8].preview.as_ref().unwrap().text.as_deref(),
        Some("retained summary")
    );
}

#[test]
fn fork_subagent_lineage_delegations_and_reports_link_native_session_ids() {
    let forked_subagent = project_with_header(
        json!({
            "type":"session","version":4,"id":"child-1","cwd":"/workspace",
            "createdAt":1000,"parentSession":"parent-1","isSeeded":true,"origin":"subagent"
        }),
        vec![
            event("turn/start", json!({"turn":1})),
            // Incoming relay from our own parent stays runtime.notice (no session link).
            event(
                "user/message",
                json!({"source":{"kind":"agent-message","form":"relay","senderSessionId":"parent-1"},"content":[{"type":"text","text":"steer child"}]}),
            ),
        ],
    );
    assert_eq!(
        forked_subagent.forked_from_native_id.as_deref(),
        Some("parent-1")
    );
    assert_eq!(forked_subagent.forked_from_record_seq, Some(0));
    assert_eq!(
        forked_subagent.delegated_from_native_id.as_deref(),
        Some("parent-1")
    );
    assert_eq!(forked_subagent.delegated_from_record_seq, Some(0));
    assert_eq!(
        forked_subagent.loops[0].items[0].semantic_role,
        semantic::RUNTIME_NOTICE
    );
    assert!(
        forked_subagent.loops[0].items[0]
            .linked_session_native_id
            .is_none()
    );

    let parent = project(vec![
        event("turn/start", json!({"turn":1})),
        event(
            "tool/call",
            json!({"turn":1,"callId":"d1","name":"spawn_teammate","arguments":"{\"name\":\"reviewer\",\"description\":\"Audit adapter\",\"prompt\":\"Review the adapter\"}"}),
        ),
        event(
            "team/member",
            json!({"version":2,"teamId":"test-session","member":{"id":"child-team-1","name":"reviewer","phase":"provisioning"}}),
        ),
        event(
            "tool/call",
            json!({"turn":1,"callId":"d2","name":"subagent","arguments":"{\"description\":\"Check docs\",\"prompt\":\"Verify docs\"}"}),
        ),
        event(
            "tool/result",
            json!({"turn":1,"message":{"toolCallId":"d2","isError":false,"content":[{"type":"text","text":"started subagent child-sub-2"}]}}),
        ),
        event(
            "user/message",
            json!({"source":{"kind":"agent-message","form":"relay","senderSessionId":"child-team-1"},"content":[{"type":"text","text":"findings ready"}]}),
        ),
        event(
            "user/message",
            json!({"source":{"kind":"subagent-settled","form":"notice","summary":"done","senderSessionId":"child-sub-2"},"content":[{"type":"text","text":"docs verified"}]}),
        ),
    ]);
    let items = &parent.loops[0].items;
    assert_eq!(items[0].semantic_role, semantic::AGENT_DELEGATION);
    assert_eq!(
        items[0].linked_session_native_id.as_deref(),
        Some("child-team-1")
    );
    assert_eq!(items[1].semantic_role, semantic::AGENT_DELEGATION);
    assert_eq!(
        items[1].linked_session_native_id.as_deref(),
        Some("child-sub-2")
    );
    assert_eq!(items[2].semantic_role, semantic::TOOL_OUTPUT);
    assert_eq!(items[3].semantic_role, semantic::SUBAGENT_REPORT);
    assert_eq!(
        items[3].linked_session_native_id.as_deref(),
        Some("child-team-1")
    );
    assert_eq!(items[4].semantic_role, semantic::SUBAGENT_REPORT);
    assert_eq!(
        items[4].linked_session_native_id.as_deref(),
        Some("child-sub-2")
    );
}

#[test]
fn every_native_turn_outcome_and_unknown_closer_preserve_boundary() {
    for (kind, expected) in [
        ("completed", Some(LoopOutcome::Completed)),
        ("aborted", Some(LoopOutcome::Interrupted)),
        ("interrupted", Some(LoopOutcome::Interrupted)),
        ("forked", Some(LoopOutcome::Interrupted)),
        ("error", Some(LoopOutcome::Failed)),
        ("blocked", Some(LoopOutcome::Failed)),
        ("max-tokens", Some(LoopOutcome::Failed)),
        ("extension", None),
    ] {
        let s = project(vec![
            event("turn/start", json!({"turn":1})),
            event("turn/end", json!({"turn":1,"reason":{"kind":kind}})),
        ]);
        assert_eq!(s.loops[0].end_record_seq, Some(2));
        assert_eq!(s.loops[0].outcome, expected);
    }
}

#[test]
fn text_bounds_preserve_digest_and_utf8_and_sessions_do_not_share_state() {
    let mut p = DshProjector::new(4);
    p.push(0, &header());
    p.push(1, &human("中文长文本"));
    let mut h = header();
    h["id"] = json!("second");
    p.push(2, &h);
    let first = p.drain_completed().pop().unwrap();
    let text = first.items[0].preview.as_ref().unwrap();
    assert_eq!(text.text.as_deref(), Some("中"));
    assert_eq!(text.full_bytes, 15);
    assert_eq!(text.hash, *blake3::hash("中文长文本".as_bytes()).as_bytes());
    p.push(3, &human("next"));
    let second = p.finish().pop().unwrap();
    assert_eq!(second.session_uuid, "second");
    assert!(second.loops.is_empty());
    assert!(second.title.is_none());
}

#[test]
fn attempts_use_only_last_usage_chunk_and_different_turn_is_ignored() {
    let usage = json!({"inputTokens":2,"outputTokens":1,"totalTokens":3});
    let attempt = event(
        "assistant/attempt",
        json!({"turn":1,"stream":[
            {"chunk":{"type":"usage","usage":{"inputTokens":100,"outputTokens":100,"totalTokens":200}}},
            {"chunk":{"type":"usage","usage":usage}},
            {"chunk":{"type":"finish","reason":{"kind":"error"}}}
        ]}),
    );
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        attempt,
        assistant(Some("stop"), Some(usage)),
    ]);
    assert_eq!(s.loops[0].usage.unwrap().input, 4);
    assert_eq!(s.loops[0].items.len(), 2); // Attempt streams are not model-visible messages.
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        event("assistant/attempt", json!({"turn":99,"stream":[]})),
        assistant(
            Some("stop"),
            Some(json!({"inputTokens":2,"outputTokens":1,"totalTokens":3})),
        ),
    ]);
    assert_eq!(s.loops[0].usage.unwrap().input, 2);
}

#[test]
fn images_context_models_and_tool_languages_retain_only_declared_facts() {
    let s = project(vec![
        event("turn/start", json!({"turn":1})),
        event(
            "request/context",
            json!({"model":"physical-model","contextWindow":64000}),
        ),
        event(
            "user/message",
            json!({"source":{"kind":"user"},"content":[{"type":"image","attachment":{"id":"image"}}]}),
        ),
        assistant(Some("stop"), None),
        event(
            "tool/call",
            json!({"callId":"p","name":"pwsh","arguments":"{\"command\":\"Write-Output ok\"}"}),
        ),
        event(
            "tool/call",
            json!({"callId":"n","name":"other","arguments":"{\"command\":\"echo looks-like-shell\"}"}),
        ),
        event(
            "tool/call",
            json!({"callId":"b","name":"bash","arguments":"malformed arguments"}),
        ),
    ]);
    let turn = &s.loops[0];
    assert_eq!(turn.model.as_ref().unwrap().context_window, Some(64000));
    assert!(matches!(
        turn.items[0].detail,
        ItemDetail::Message { has_images: true }
    ));
    assert!(turn.items[0].preview.is_none());
    for (index, lang) in [(3, Some("powershell")), (4, None), (5, None)] {
        let ItemDetail::ToolCall {
            cmd_lang, workdir, ..
        } = &turn.items[index].detail
        else {
            panic!()
        };
        assert_eq!(*cmd_lang, lang);
        assert!(workdir.is_none());
    }
}

#[test]
fn tool_result_surface_replacements_are_deduplicated_and_persistent_shell_markers_parse() {
    let mut replaced = event(
        "tool/result",
        json!({
            "turn": 1,
            "step": 1,
            "message": {
                "toolCallId": "c0",
                "isError": false,
                "content": [{"type": "text", "text": "pruned head...[omitted]...tail"}]
            }
        }),
    );
    replaced["surfaceOp"] = json!({"op": "replace", "startSeq": 3, "endSeq": 3});
    replaced["sourceEventSeqs"] = json!([3]);

    let s = project(vec![
        event("turn/start", json!({"turn": 1})),
        event(
            "tool/call",
            json!({"turn": 1, "callId": "c0", "name": "bash", "arguments": "{\"command\":\"echo ok\"}"}),
        ),
        {
            let mut original = event(
                "tool/result",
                json!({
                    "turn": 1,
                    "step": 1,
                    "message": {
                        "toolCallId": "c0",
                        "isError": false,
                        "content": [{"type": "text", "text": "ok\n[Command finished with exit code 0]"}]
                    }
                }),
            );
            original["surfaceOp"] = json!("append");
            original
        },
        event(
            "turn/end",
            json!({"turn": 1, "reason": {"kind": "completed"}}),
        ),
        event("turn/start", json!({"turn": 2})),
        event(
            "compaction/prune",
            json!({"shadowedRange": {"start": 3, "end": 3}, "shadowedSeqs": [3], "shadowedTokenCount": 500}),
        ),
        replaced,
        event(
            "tool/call",
            json!({"turn": 2, "callId": "c1", "name": "bash", "arguments": "{\"command\":\"false\"}"}),
        ),
        event(
            "tool/result",
            json!({"turn": 2, "message": {"toolCallId": "c1", "isError": false, "content": [{"type": "text", "text": "err\n[Command finished with exit code 4]"}]}}),
        ),
        event(
            "tool/call",
            json!({"turn": 2, "callId": "c2", "name": "pwsh", "arguments": "{\"command\":\"exit 2\"}"}),
        ),
        event(
            "tool/result",
            json!({"turn": 2, "message": {"toolCallId": "c2", "isError": false, "content": [{"type": "text", "text": "[shell exited: code 2]"}]}}),
        ),
        event(
            "tool/call",
            json!({"turn": 2, "callId": "c3", "name": "bash", "arguments": "{\"command\":\"kill -TERM $$\"}"}),
        ),
        event(
            "tool/result",
            json!({"turn": 2, "message": {"toolCallId": "c3", "isError": false, "content": [{"type": "text", "text": "[shell killed by signal: SIGTERM]"}]}}),
        ),
    ]);

    // Replacement tool/result must not emit a duplicate session-level or loop-level tool.output.
    assert!(s.items.is_empty());
    assert_eq!(s.loops.len(), 2);
    assert_eq!(s.loops[0].items.len(), 2);
    assert_eq!(s.loops[1].items.len(), 6);

    let ItemDetail::ToolOutput { facts, .. } = &s.loops[0].items[1].detail else {
        panic!("expected loop 0 tool.output");
    };
    assert_eq!(facts.exit_code, Some(0));
    assert_eq!(facts.nonzero_exit, Some(false));

    for (idx, expected_code, expected_failed) in [
        (1, Some(4), Some(true)),
        (3, Some(2), Some(true)),
        (5, None, Some(true)),
    ] {
        let ItemDetail::ToolOutput { facts, .. } = &s.loops[1].items[idx].detail else {
            panic!("expected loop 1 tool.output at {idx}");
        };
        assert_eq!(facts.exit_code, expected_code, "idx={idx}");
        assert_eq!(facts.nonzero_exit, expected_failed, "idx={idx}");
    }
}
