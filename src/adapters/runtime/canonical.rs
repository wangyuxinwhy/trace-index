//! Canonical JSONL interchange adapter (`trace-index/v1`).
//!
//! Enables external exporters, converters, and custom Agent Runtimes to write
//! standard JSONL files directly into the Trace Index five-object domain model
//! without masquerading as another Runtime's native wire protocol.
//!
//! # Wire contract (`trace-index/v1`)
//!
//! Each line is one JSON object carrying `"type"` and an optional `"ts"`
//! (either RFC 3339 string or integer epoch milliseconds):
//!
//! - `session`: opening header carrying `"format": "trace-index/v1"`, a valid
//!   `"runtime"` slug (e.g. `"custom-ide"`, `"my-agent"`), and a non-empty `"id"`.
//!   Optional fields: `"name"`, `"cwd"`, `"forked_from"`, `"delegated_from"`.
//! - `session_info`: optional metadata update (`"name"`, `"cwd"`).
//! - `loop_start`: opens an explicit Loop (`"id"`, `"model"` optional).
//! - `loop_end`: closes the active Loop (`"outcome"` in
//!   `completed | interrupted | failed`, `"model"`, `"usage"` optional).
//! - `item`: publishes one Item carrying `"role"` from the public
//!   `SemanticRole` vocabulary plus role-appropriate fields (`"text"`,
//!   `"has_images"`, `"call_id"`, `"name"`, `"args"`, `"cmd"`, `"cmd_lang"`,
//!   `"workdir"`, `"output"`, `"exit_code"`, `"failed"`, `"duration_ms"`,
//!   `"truncated"`, `"output_tokens"`, `"representation"`,
//!   `"linked_session_id"`, `"scope"`, `"evidence"`).
//!
//! Missing optional fields remain absent; nothing is inferred or fabricated.

use serde_json::Value;

use crate::adapters::adapter::is_valid_runtime_name;
use crate::adapters::projection::{
    self, BoundedText, ItemDetail, ItemProjection, LoopProjection, RecordFacts, SessionProjection,
    ToolOutputFacts,
};
use crate::adapters::semantic::{self, basis};
use crate::adapters::timestamp::parse_timestamp_ms;
use crate::domain::{LoopOutcome, Model, ReasoningRepresentation, Usage};

/// Format discriminant stamped on `trace-index/v1` canonical session headers.
pub(crate) const FORMAT_V1: &str = "trace-index/v1";

/// Capability identifier published in `schema capabilities`.
pub(crate) const CAPABILITY_ID: &str = "canonical-trace-v1";

/// Returns `true` when `value` is a `trace-index/v1` canonical opening header.
pub(crate) fn is_header(value: &Value) -> bool {
    string(value, "format") == Some(FORMAT_V1) && string(value, "type") == Some("session")
}

/// Extracts physical record timing and two-level native type metadata.
pub(crate) fn record_facts(value: &Value) -> RecordFacts {
    let kind = string(value, "type").unwrap_or("unknown");
    let refinement = (kind == "item").then(|| string(value, "role")).flatten();
    RecordFacts {
        ts_ms: parse_ts(value.get("ts")),
        native_type: projection::native_type(kind, refinement),
        parse_status: "ok",
        parse_error: None,
    }
}

#[derive(Debug)]
struct LoopBuilder {
    native_id: Option<String>,
    start_seq: u64,
    end_record_seq: Option<u64>,
    outcome: Option<LoopOutcome>,
    model: Option<Model>,
    usage: Option<Usage>,
    items: Vec<ItemProjection>,
    /// True when opened by an explicit `loop_start` record rather than
    /// implicit item grouping.
    explicit: bool,
}

impl LoopBuilder {
    fn new(
        start_seq: u64,
        native_id: Option<String>,
        model: Option<Model>,
        explicit: bool,
    ) -> Self {
        Self {
            native_id,
            start_seq,
            end_record_seq: None,
            outcome: None,
            model,
            usage: None,
            items: Vec::new(),
            explicit,
        }
    }

    fn finish(self) -> LoopProjection {
        LoopProjection {
            native_id: self.native_id,
            start_seq: self.start_seq,
            end_record_seq: self.end_record_seq,
            outcome: self.outcome,
            model: self.model,
            usage: self.usage,
            items: self.items,
        }
    }
}

#[derive(Debug)]
struct SessionBuilder {
    runtime: Option<String>,
    session_uuid: String,
    identity_confirmed: bool,
    start_seq: u64,
    started_at: Option<i64>,
    cwd: Option<String>,
    title: Option<String>,
    forked_from_native_id: Option<String>,
    forked_from_record_seq: Option<u64>,
    delegated_from_native_id: Option<String>,
    delegated_from_record_seq: Option<u64>,
    items: Vec<ItemProjection>,
    loops: Vec<LoopProjection>,
    active_loop: Option<LoopBuilder>,
}

impl SessionBuilder {
    fn new(seq: u64) -> Self {
        Self {
            runtime: None,
            session_uuid: String::new(),
            identity_confirmed: false,
            start_seq: seq,
            started_at: None,
            cwd: None,
            title: None,
            forked_from_native_id: None,
            forked_from_record_seq: None,
            delegated_from_native_id: None,
            delegated_from_record_seq: None,
            items: Vec::new(),
            loops: Vec::new(),
            active_loop: None,
        }
    }

    fn close_loop(&mut self) {
        if let Some(active) = self.active_loop.take() {
            self.loops.push(active.finish());
        }
    }

    fn finish(mut self) -> SessionProjection {
        self.close_loop();
        SessionProjection {
            runtime: self.runtime,
            session_uuid: self.session_uuid,
            identity_confirmed: self.identity_confirmed,
            start_seq: self.start_seq,
            started_at: self.started_at,
            cwd: self.cwd,
            forked_from_native_id: self.forked_from_native_id,
            forked_from_locator: None,
            forked_from_record_seq: self.forked_from_record_seq,
            delegated_from_native_id: self.delegated_from_native_id,
            delegated_from_record_seq: self.delegated_from_record_seq,
            title: self.title,
            items: self.items,
            loops: self.loops,
        }
    }
}

/// Stateful projector for `trace-index/v1` canonical JSONL sources.
#[derive(Debug)]
pub(crate) struct CanonicalProjector {
    max_text_bytes: usize,
    sessions: Vec<SessionProjection>,
    session: Option<SessionBuilder>,
}

impl CanonicalProjector {
    pub(crate) fn new(max_text_bytes: usize) -> Self {
        Self {
            max_text_bytes,
            sessions: Vec::new(),
            session: None,
        }
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        let ts_ms = parse_ts(value.get("ts"));
        match string(value, "type") {
            Some("session") => self.session_header(seq, value, ts_ms),
            Some("session_info") => self.session_info(value),
            Some("loop_start") => self.loop_start(seq, value),
            Some("loop_end") => self.loop_end(seq, value),
            Some("item") => self.item(seq, value, ts_ms),
            _ => {}
        }
    }

    pub(crate) fn drain_completed(&mut self) -> Vec<SessionProjection> {
        std::mem::take(&mut self.sessions)
    }

    pub(crate) fn finish(mut self) -> Vec<SessionProjection> {
        if let Some(session) = self.session.take() {
            self.sessions.push(session.finish());
        }
        self.sessions
    }

    fn session_header(&mut self, seq: u64, value: &Value, ts_ms: Option<i64>) {
        let declared_id = non_empty_string(value, "id");
        let declared_runtime =
            non_empty_string(value, "runtime").filter(|rt| is_valid_runtime_name(rt));

        if let Some(current) = self.session.as_mut()
            && current.identity_confirmed
            && declared_id == Some(current.session_uuid.as_str())
            && declared_runtime == current.runtime.as_deref()
        {
            if let Some(name) = non_empty_string(value, "name") {
                current.title = Some(name.to_owned());
            }
            if let Some(cwd) = non_empty_string(value, "cwd") {
                current.cwd = Some(cwd.to_owned());
            }
            return;
        }

        if let Some(previous) = self.session.take() {
            self.sessions.push(previous.finish());
        }

        let mut session = SessionBuilder::new(seq);
        if let (Some(runtime), Some(id)) = (declared_runtime, declared_id) {
            session.runtime = Some(runtime.to_owned());
            id.clone_into(&mut session.session_uuid);
            session.identity_confirmed = true;
        }
        session.started_at = ts_ms;
        session.title = non_empty_string(value, "name").map(str::to_owned);
        session.cwd = non_empty_string(value, "cwd").map(str::to_owned);
        if let Some(parent) = non_empty_string(value, "forked_from") {
            session.forked_from_native_id = Some(parent.to_owned());
            session.forked_from_record_seq = Some(seq);
        }
        if let Some(parent) = non_empty_string(value, "delegated_from") {
            session.delegated_from_native_id = Some(parent.to_owned());
            session.delegated_from_record_seq = Some(seq);
        }
        self.session = Some(session);
    }

    fn session_info(&mut self, value: &Value) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        if let Some(name) = non_empty_string(value, "name") {
            session.title = Some(name.to_owned());
        }
        if let Some(cwd) = non_empty_string(value, "cwd") {
            session.cwd = Some(cwd.to_owned());
        }
    }

    fn loop_start(&mut self, seq: u64, value: &Value) {
        let session = self.session.get_or_insert_with(|| SessionBuilder::new(seq));
        session.close_loop();
        let native_id = non_empty_string(value, "id").map(str::to_owned);
        let model = value.get("model").and_then(parse_model);
        session.active_loop = Some(LoopBuilder::new(seq, native_id, model, true));
    }

    fn loop_end(&mut self, seq: u64, value: &Value) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let Some(active) = session.active_loop.as_mut() else {
            return;
        };
        active.end_record_seq = Some(seq);
        if let Some(outcome) = string(value, "outcome").and_then(parse_outcome) {
            active.outcome = Some(outcome);
        }
        if let Some(model) = value.get("model").and_then(parse_model) {
            active.model = Some(model);
        }
        if let Some(usage) = value.get("usage").and_then(parse_usage) {
            active.usage = Some(usage);
        }
        session.close_loop();
    }

    fn item(&mut self, seq: u64, value: &Value, ts_ms: Option<i64>) {
        let item = self.build_item(seq, value, ts_ms);
        let semantic_role = item.semantic_role.clone();
        let session = self.session.get_or_insert_with(|| SessionBuilder::new(seq));
        let explicit_session_scope = string(value, "scope") == Some("session");
        let is_runtime_role = semantic_role.starts_with("runtime.");
        if explicit_session_scope || (is_runtime_role && session.active_loop.is_none()) {
            session.items.push(item);
            return;
        }
        if semantic_role == semantic::HUMAN_REQUEST
            && session
                .active_loop
                .as_ref()
                .is_some_and(|active| !active.explicit)
        {
            session.close_loop();
        }
        let active = session
            .active_loop
            .get_or_insert_with(|| LoopBuilder::new(seq, None, None, false));
        active.items.push(item);
    }

    fn build_item(&self, seq: u64, value: &Value, ts_ms: Option<i64>) -> ItemProjection {
        let raw_role = string(value, "role").unwrap_or(semantic::RUNTIME_UNKNOWN);
        let basis_str = if string(value, "evidence") == Some("heuristic") {
            basis::DECLARED_HEURISTIC
        } else {
            basis::RECORD_KIND
        };
        let has_images = value
            .get("has_images")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let text = non_empty_string(value, "text");
        let linked = non_empty_string(value, "linked_session_id").map(str::to_owned);

        let (semantic_role, preview, detail, searchable, linked_session_native_id) = match raw_role
        {
            semantic::HUMAN_REQUEST
            | semantic::HUMAN_STEERING
            | semantic::AGENT_COMMENTARY
            | semantic::AGENT_FINAL_ANSWER => (
                raw_role,
                text.map(|t| self.blob(t)),
                ItemDetail::Message { has_images },
                true,
                None,
            ),
            semantic::SUBAGENT_ACTIVITY => (
                semantic::SUBAGENT_ACTIVITY,
                text.map(|t| self.blob(t)),
                ItemDetail::Message { has_images },
                false,
                linked,
            ),
            semantic::SUBAGENT_REPORT => (
                semantic::SUBAGENT_REPORT,
                text.map(|t| self.blob(t)),
                ItemDetail::Message { has_images },
                true,
                linked,
            ),
            semantic::RUNTIME_INSTRUCTIONS
            | semantic::RUNTIME_CONTEXT
            | semantic::RUNTIME_COMPACTION
            | semantic::RUNTIME_NOTICE
            | semantic::RUNTIME_STATE
            | semantic::RUNTIME_UNKNOWN => (
                raw_role,
                text.map(|t| self.blob(t)),
                ItemDetail::Message { has_images },
                false,
                None,
            ),
            semantic::AGENT_REASONING => (
                semantic::AGENT_REASONING,
                text.map(|t| self.blob(t)),
                ItemDetail::Reasoning {
                    representation: parse_reasoning_representation(value, text.is_some()),
                },
                true,
                None,
            ),
            semantic::AGENT_TOOL_CALL | "agent.tool_call.shell" => (
                semantic::AGENT_TOOL_CALL,
                None,
                self.build_tool_call(seq, raw_role, value),
                false,
                None,
            ),
            semantic::AGENT_DELEGATION => (
                semantic::AGENT_DELEGATION,
                text.map(|t| self.blob(t)),
                self.build_delegation_detail(value, has_images),
                true,
                linked,
            ),
            semantic::TOOL_OUTPUT => (
                semantic::TOOL_OUTPUT,
                None,
                self.build_tool_output(seq, value, text),
                false,
                None,
            ),
            _ => (
                semantic::RUNTIME_UNKNOWN,
                text.map(|t| self.blob(t)),
                ItemDetail::Message { has_images },
                false,
                None,
            ),
        };

        ItemProjection {
            seq,
            record_seq: seq,
            secondary_seqs: Vec::new(),
            ts_ms,
            semantic_role: semantic_role.to_owned(),
            basis: basis_str.to_owned(),
            preview,
            detail,
            searchable,
            linked_session_native_id,
        }
    }

    fn build_tool_call(&self, seq: u64, raw_role: &str, value: &Value) -> ItemDetail {
        let call_id =
            non_empty_string(value, "call_id").map_or_else(|| format!("seq-{seq}"), str::to_owned);
        let cmd = non_empty_string(value, "cmd").map(str::to_owned);
        let is_shell = (raw_role == "agent.tool_call.shell"
            || string(value, "cmd_lang") == Some(crate::shell::syntax::lang::SHELL))
            && cmd.is_some();
        ItemDetail::ToolCall {
            call_id,
            cmd_lang: is_shell.then_some(crate::shell::syntax::lang::SHELL),
            name: non_empty_string(value, "name").map(str::to_owned),
            cmd,
            workdir: non_empty_string(value, "workdir").map(str::to_owned),
            args: value
                .get("args")
                .and_then(|raw| format_args(raw, self.max_text_bytes)),
            syntax: None,
        }
    }

    fn build_delegation_detail(&self, value: &Value, has_images: bool) -> ItemDetail {
        if let Some(call_id) = non_empty_string(value, "call_id").map(str::to_owned) {
            ItemDetail::ToolCall {
                call_id,
                cmd_lang: None,
                name: non_empty_string(value, "name").map(str::to_owned),
                cmd: None,
                workdir: non_empty_string(value, "workdir").map(str::to_owned),
                args: value
                    .get("args")
                    .and_then(|raw| format_args(raw, self.max_text_bytes)),
                syntax: None,
            }
        } else {
            ItemDetail::Message { has_images }
        }
    }

    fn build_tool_output(&self, seq: u64, value: &Value, text: Option<&str>) -> ItemDetail {
        let call_id =
            non_empty_string(value, "call_id").map_or_else(|| format!("seq-{seq}"), str::to_owned);
        let output = non_empty_string(value, "output")
            .or(text)
            .map(|t| self.blob(t));
        ItemDetail::ToolOutput {
            call_id,
            output,
            facts: ToolOutputFacts {
                exit_code: value.get("exit_code").and_then(Value::as_i64),
                nonzero_exit: value.get("failed").and_then(Value::as_bool),
                duration_ms: value.get("duration_ms").and_then(Value::as_u64),
                output_tokens: value.get("output_tokens").and_then(Value::as_u64),
                truncated: value.get("truncated").and_then(Value::as_bool),
            },
        }
    }

    fn blob(&self, text: &str) -> BoundedText {
        BoundedText::bounded(text, self.max_text_bytes)
    }
}

fn parse_reasoning_representation(value: &Value, has_text: bool) -> ReasoningRepresentation {
    match string(value, "representation") {
        Some("summary") => ReasoningRepresentation::Summary,
        Some("full") => ReasoningRepresentation::Full,
        _ if has_text => ReasoningRepresentation::Full,
        _ => ReasoningRepresentation::Unavailable,
    }
}

fn parse_ts(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(ms) = value.as_i64() {
        return Some(ms);
    }
    value.as_str().and_then(parse_timestamp_ms)
}

fn parse_outcome(text: &str) -> Option<LoopOutcome> {
    match text {
        "completed" => Some(LoopOutcome::Completed),
        "interrupted" => Some(LoopOutcome::Interrupted),
        "failed" => Some(LoopOutcome::Failed),
        _ => None,
    }
}

fn parse_model(value: &Value) -> Option<Model> {
    let id = non_empty_string(value, "id")?.to_owned();
    let effort = non_empty_string(value, "effort").map(str::to_owned);
    let context_window = value.get("context_window").and_then(Value::as_u64);
    Some(Model {
        id,
        effort,
        context_window,
    })
}

fn parse_usage(value: &Value) -> Option<Usage> {
    let input = value.get("input").and_then(Value::as_u64)?;
    let output = value.get("output").and_then(Value::as_u64)?;
    let cached = value.get("cached").and_then(Value::as_u64);
    let cache_write = value.get("cache_write").and_then(Value::as_u64);
    let reasoning = value.get("reasoning").and_then(Value::as_u64);
    Some(Usage {
        input,
        cached,
        cache_write,
        output,
        reasoning,
    })
}

fn format_args(value: &Value, max_text_bytes: usize) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let raw = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    projection::complete_arguments(&raw, max_text_bytes)
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn non_empty_string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    string(value, key).filter(|text| !text.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{CanonicalProjector, FORMAT_V1, is_header};
    use crate::adapters::projection::ItemDetail;
    use crate::domain::LoopOutcome;

    #[test]
    fn detects_only_canonical_v1_session_headers() {
        assert!(is_header(&json!({
            "format": FORMAT_V1,
            "type": "session",
            "runtime": "custom-ide",
            "id": "task-1"
        })));
        assert!(!is_header(&json!({
            "type": "session",
            "id": "pi-1",
            "cwd": "/repo"
        })));
        assert!(!is_header(&json!({
            "format": "trace-index/v2",
            "type": "session",
            "runtime": "custom-ide",
            "id": "task-1"
        })));
    }

    #[test]
    fn projects_explicit_loops_empty_messages_tools_and_custom_runtime() {
        let records = [
            json!({
                "format": FORMAT_V1,
                "type": "session",
                "runtime": "custom-ide",
                "id": "task-42",
                "ts": "2026-12-14T10:00:00Z",
                "name": "Refactor auth",
                "delegated_from": "parent-1"
            }),
            json!({"type": "loop_start", "id": "turn-1", "ts": 1_765_706_401_000_i64, "model": {"id": "model-x", "effort": "high"}}),
            json!({"type": "item", "role": "human.request", "ts": 1_765_706_401_100_i64, "text": "Run tests"}),
            json!({"type": "item", "role": "agent.tool_call.shell", "call_id": "c1", "name": "bash", "cmd": "cargo test", "args": {"command": "cargo test"}}),
            json!({"type": "item", "role": "tool.output", "call_id": "c1", "output": "ok", "exit_code": 0, "failed": false}),
            json!({"type": "item", "role": "agent.commentary", "text": ""}),
            json!({"type": "loop_end", "ts": 1_765_706_405_000_i64, "outcome": "completed", "usage": {"input": 100, "output": 20}}),
        ];
        let mut projector = CanonicalProjector::new(64 * 1024);
        for (idx, record) in records.iter().enumerate() {
            projector.push(u64::try_from(idx).unwrap(), record);
        }
        let sessions = projector.finish();
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert!(session.identity_confirmed);
        assert_eq!(session.runtime.as_deref(), Some("custom-ide"));
        assert_eq!(session.session_uuid, "task-42");
        assert_eq!(session.title.as_deref(), Some("Refactor auth"));
        assert_eq!(
            session.delegated_from_native_id.as_deref(),
            Some("parent-1")
        );
        assert_eq!(session.loops.len(), 1);
        let turn = &session.loops[0];
        assert_eq!(turn.native_id.as_deref(), Some("turn-1"));
        assert_eq!(turn.outcome, Some(LoopOutcome::Completed));
        assert_eq!(turn.items.len(), 4);
        // Empty commentary still publishes an Item preserving authorship.
        assert_eq!(turn.items[3].semantic_role, "agent.commentary");
        assert!(turn.items[3].preview.is_none());
        assert!(matches!(
            turn.items[1].detail,
            ItemDetail::ToolCall {
                cmd_lang: Some("shell"),
                ..
            }
        ));
    }

    #[test]
    fn rejects_invalid_or_reserved_runtime_without_confirming_identity() {
        for bad_runtime in ["", "BadCaps", "canonical", "bad/slash", "1numeric"] {
            let mut projector = CanonicalProjector::new(64 * 1024);
            projector.push(
                0,
                &json!({
                    "format": FORMAT_V1,
                    "type": "session",
                    "runtime": bad_runtime,
                    "id": "s1"
                }),
            );
            let sessions = projector.finish();
            assert!(!sessions[0].identity_confirmed, "runtime={bad_runtime:?}");
        }
    }
}
