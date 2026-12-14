//! `WorkBuddy` and `CodeBuddy` JSONL adapter.
//!
//! These clients persist `OpenAI` Responses-style events directly. A user
//! message opens a Loop, function calls and results stay in that Loop, and the
//! last completed assistant text is a heuristic final-answer candidate. A
//! completed message is not evidence that the outer execution succeeded.

use std::path::Path;

use serde_json::Value;

use crate::adapters::projection::{
    self, BoundedText, ItemDetail, ItemProjection, LoopProjection, RecordFacts, SessionProjection,
    ToolOutputFacts,
};
use crate::adapters::semantic::{self, basis};
use crate::adapters::timestamp::parse_timestamp_ms;

const USER_QUERY_OPEN: &str = "<user_query>";
const USER_QUERY_CLOSE: &str = "</user_query>";

pub(crate) fn is_trace_path(path: &Path) -> bool {
    let parts: Vec<_> = path.components().collect();
    parts.windows(2).any(|pair| {
        matches!(
            pair[0].as_os_str().to_str(),
            Some(".workbuddy" | ".workbuddy-ai" | ".codebuddy")
        ) && pair[1].as_os_str() == "projects"
    })
}

pub(crate) fn is_record(value: &Value) -> bool {
    if string(value, "sessionId").is_none_or(str::is_empty) {
        return false;
    }
    match string(value, "type").unwrap_or("") {
        "message" => value.get("content").and_then(Value::as_array).is_some(),
        "reasoning" | "function_call" | "function_call_result" => true,
        // Claude also writes title records, using `customTitle`. A shared
        // type name alone must not select this projector for the whole Source.
        "ai-title" | "custom-title" | "topic" => {
            value.get("customTitle").is_none() && title_text(value).is_some()
        }
        // Other shared control records require the native project path.
        _ => false,
    }
}

pub(crate) fn record_facts(value: &Value) -> RecordFacts {
    let kind = string(value, "type").unwrap_or("unknown");
    let refinement = match kind {
        "message" => string(value, "role"),
        "function_call" | "function_call_result" => string(value, "name"),
        _ => None,
    };
    RecordFacts {
        ts_ms: timestamp_ms(value),
        native_type: projection::native_type(kind, refinement),
        parse_status: "ok",
        parse_error: None,
    }
}

#[derive(Debug)]
struct LoopBuilder {
    start_seq: u64,
    items: Vec<ItemProjection>,
    model: Option<String>,
    last_assistant: Option<usize>,
}

impl LoopBuilder {
    fn new(start_seq: u64) -> Self {
        Self {
            start_seq,
            items: Vec::new(),
            model: None,
            last_assistant: None,
        }
    }

    fn push(&mut self, item: ItemProjection) -> usize {
        self.items.push(item);
        self.items.len() - 1
    }

    fn finish(mut self) -> LoopProjection {
        if let Some(index) = self.last_assistant {
            semantic::AGENT_FINAL_ANSWER.clone_into(&mut self.items[index].semantic_role);
            basis::NO_MARKER.clone_into(&mut self.items[index].basis);
        }
        LoopProjection {
            native_id: None,
            start_seq: self.start_seq,
            end_record_seq: None,
            outcome: None,
            model: self.model.map(|id| crate::domain::Model {
                id,
                effort: None,
                context_window: None,
            }),
            usage: None,
            items: self.items,
        }
    }
}

#[derive(Debug)]
struct SessionBuilder {
    session_uuid: String,
    start_seq: u64,
    started_at: Option<i64>,
    cwd: Option<String>,
    title: Option<String>,
    title_rank: u8,
    items: Vec<ItemProjection>,
    loops: Vec<LoopProjection>,
    active_loop: Option<LoopBuilder>,
}

impl SessionBuilder {
    fn new(session_uuid: String, start_seq: u64, ts_ms: Option<i64>, cwd: Option<String>) -> Self {
        Self {
            session_uuid,
            start_seq,
            started_at: ts_ms,
            cwd,
            title: None,
            title_rank: 0,
            items: Vec::new(),
            loops: Vec::new(),
            active_loop: None,
        }
    }

    fn push(&mut self, item: ItemProjection) {
        if let Some(turn) = self.active_loop.as_mut() {
            turn.push(item);
        } else {
            self.items.push(item);
        }
    }

    fn continuing(&mut self) {
        if let Some(turn) = self.active_loop.as_mut() {
            turn.last_assistant = None;
        }
    }

    fn close_loop(&mut self) {
        if let Some(turn) = self.active_loop.take() {
            self.loops.push(turn.finish());
        }
    }

    fn finish(mut self) -> SessionProjection {
        self.close_loop();
        SessionProjection {
            runtime: None,
            session_uuid: self.session_uuid,
            identity_confirmed: true,
            start_seq: self.start_seq,
            started_at: self.started_at,
            cwd: self.cwd,
            forked_from_native_id: None,
            forked_from_locator: None,
            forked_from_record_seq: None,
            delegated_from_native_id: None,
            delegated_from_record_seq: None,
            title: self.title,
            items: self.items,
            loops: self.loops,
        }
    }
}

#[derive(Debug)]
pub(crate) struct WorkbuddyProjector {
    max_text_bytes: usize,
    sessions: Vec<SessionProjection>,
    session: Option<SessionBuilder>,
}

impl WorkbuddyProjector {
    pub(crate) fn new(max_text_bytes: usize) -> Self {
        Self {
            max_text_bytes,
            sessions: Vec::new(),
            session: None,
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

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        let ts_ms = timestamp_ms(value);
        self.ensure_session(seq, value, ts_ms);
        if self.session.is_none() {
            return;
        }
        match string(value, "type").unwrap_or("unknown") {
            "message" => self.message(seq, value, ts_ms),
            "reasoning" => self.reasoning(seq, value, ts_ms),
            "function_call" => self.tool_call(seq, value, ts_ms),
            "function_call_result" => self.tool_output(seq, value, ts_ms),
            "custom-title" => self.title(value, 3),
            "ai-title" => self.title(value, 2),
            "topic" => self.title(value, 1),
            _ => {}
        }
    }

    fn ensure_session(&mut self, seq: u64, value: &Value, ts_ms: Option<i64>) {
        let Some(id) = string(value, "sessionId").filter(|id| !id.is_empty()) else {
            return;
        };
        let changes = self
            .session
            .as_ref()
            .is_some_and(|session| session.session_uuid != id);
        if changes && let Some(session) = self.session.take() {
            self.sessions.push(session.finish());
        }
        if self.session.is_none() {
            self.session = Some(SessionBuilder::new(
                id.to_owned(),
                seq,
                ts_ms,
                string(value, "cwd").map(str::to_owned),
            ));
        }
        let session = self.session.as_mut().expect("session ensured");
        if session.cwd.is_none() {
            session.cwd = string(value, "cwd").map(str::to_owned);
        }
        if session.started_at.is_none() {
            session.started_at = ts_ms;
        }
    }

    fn message(&mut self, seq: u64, value: &Value, ts_ms: Option<i64>) {
        let role = string(value, "role").unwrap_or("unknown");
        let text = content_text(value);
        if let Some(runtime_role) = runtime_message_role(value) {
            if role == "assistant" {
                self.session.as_mut().expect("session ensured").continuing();
            }
            if let Some(text) = text.or_else(|| {
                value
                    .pointer("/providerData/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }) {
                self.push_runtime(seq, ts_ms, runtime_role, basis::META_FLAG, &text);
            }
            return;
        }
        let has_images = value
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    matches!(
                        string(part, "type"),
                        Some("input_image" | "image" | "image_url")
                    )
                })
            });
        if role == "user" {
            self.user_message(seq, ts_ms, text.as_deref(), has_images);
            return;
        }
        if matches!(role, "system" | "developer") {
            if let Some(text) = text {
                self.push_runtime(
                    seq,
                    ts_ms,
                    semantic::RUNTIME_INSTRUCTIONS,
                    basis::RECORD_KIND,
                    &text,
                );
            }
            return;
        }
        if role != "assistant" {
            return;
        }
        let session = self.session.as_mut().expect("session ensured");
        session.continuing();
        let model = value
            .pointer("/providerData/model")
            .or_else(|| value.pointer("/providerData/requestModelId"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(turn) = session.active_loop.as_mut() {
            turn.model = model.or_else(|| turn.model.take());
        }
        if text.is_none() && !has_images {
            return;
        }
        let item = ItemProjection {
            seq,
            record_seq: seq,
            secondary_seqs: Vec::new(),
            ts_ms,
            semantic_role: semantic::AGENT_COMMENTARY.to_owned(),
            basis: basis::RECORD_KIND.to_owned(),
            preview: text
                .as_deref()
                .map(|text| bounded(text, self.max_text_bytes)),
            detail: ItemDetail::Message { has_images },
            linked_session_native_id: None,
            searchable: true,
        };
        if let Some(turn) = session.active_loop.as_mut() {
            let index = turn.push(item);
            if string(value, "status") == Some("completed") {
                turn.last_assistant = Some(index);
            }
        } else {
            session.items.push(item);
        }
    }

    fn user_message(&mut self, seq: u64, ts_ms: Option<i64>, text: Option<&str>, has_images: bool) {
        if text.is_none() && !has_images {
            return;
        }
        let (context, request) = split_user_query(text.unwrap_or(""));
        let session = self.session.as_mut().expect("session ensured");
        if session.active_loop.is_some() {
            session.close_loop();
        }
        session.active_loop = Some(LoopBuilder::new(seq));
        if let Some(context) = context.filter(|text| !text.trim().is_empty()) {
            let preview = bounded(&context, self.max_text_bytes);
            session.push(ItemProjection {
                seq,
                record_seq: seq,
                secondary_seqs: Vec::new(),
                ts_ms,
                semantic_role: semantic::RUNTIME_INTERNAL_CONTEXT.to_owned(),
                basis: basis::TAG_PREFIX.to_owned(),
                preview: Some(preview),
                detail: ItemDetail::Message { has_images: false },
                linked_session_native_id: None,
                searchable: false,
            });
        }
        let preview = bounded(request, self.max_text_bytes);
        session.push(ItemProjection {
            seq,
            record_seq: seq,
            secondary_seqs: Vec::new(),
            ts_ms,
            semantic_role: semantic::HUMAN_REQUEST.to_owned(),
            basis: semantic::compose_basis(basis::WIRE_ROLE_USER, basis::FIRST_IN_LOOP),
            preview: Some(preview),
            detail: ItemDetail::Message { has_images },
            linked_session_native_id: None,
            searchable: true,
        });
    }

    fn reasoning(&mut self, seq: u64, value: &Value, ts_ms: Option<i64>) {
        self.session.as_mut().expect("session ensured").continuing();
        let Some(text) = value.get("rawContent").and_then(text_from_value) else {
            return;
        };
        let preview = bounded(&text, self.max_text_bytes);
        self.session
            .as_mut()
            .expect("session ensured")
            .push(ItemProjection {
                seq,
                record_seq: seq,
                secondary_seqs: Vec::new(),
                ts_ms,
                semantic_role: semantic::AGENT_REASONING.to_owned(),
                basis: basis::RECORD_KIND.to_owned(),
                preview: Some(preview),
                detail: ItemDetail::Reasoning {
                    representation: crate::domain::ReasoningRepresentation::Full,
                },
                linked_session_native_id: None,
                searchable: false,
            });
    }

    fn tool_call(&mut self, seq: u64, value: &Value, ts_ms: Option<i64>) {
        self.session.as_mut().expect("session ensured").continuing();
        let name = string(value, "name").map(str::to_owned);
        let call_id = string(value, "callId")
            .or_else(|| string(value, "call_id"))
            .map_or_else(|| format!("seq-{seq}"), str::to_owned);
        let arguments = value.get("arguments");
        let args = arguments.and_then(argument_text);
        let cmd = arguments.and_then(command_text);
        // Only the known Bash tool declares shell syntax. Generic tool names
        // and a `command` member alone do not establish the input language.
        let is_shell = name.as_deref() == Some("Bash");
        let cwd = string(value, "cwd").map(str::to_owned);
        self.session
            .as_mut()
            .expect("session ensured")
            .push(ItemProjection {
                seq,
                record_seq: seq,
                secondary_seqs: Vec::new(),
                ts_ms,
                semantic_role: semantic::AGENT_TOOL_CALL.to_owned(),
                basis: basis::RECORD_KIND.to_owned(),
                preview: None,
                detail: ItemDetail::ToolCall {
                    call_id,
                    name,
                    cmd,
                    cmd_lang: is_shell.then_some(crate::shell::syntax::lang::SHELL),
                    workdir: cwd,
                    args: args.and_then(|args| {
                        projection::complete_arguments(&args, self.max_text_bytes)
                    }),
                    syntax: None,
                },
                linked_session_native_id: None,
                searchable: false,
            });
    }

    fn tool_output(&mut self, seq: u64, value: &Value, ts_ms: Option<i64>) {
        self.session.as_mut().expect("session ensured").continuing();
        let call_id = string(value, "callId")
            .or_else(|| string(value, "call_id"))
            .map_or_else(|| format!("seq-{seq}"), str::to_owned);
        let output = value.get("output").and_then(text_from_value);
        let exit_code = value
            .pointer("/providerData/toolResult/rawResponse/exitCode")
            .and_then(Value::as_i64);
        // A Runtime-reported tool error may happen before a process starts.
        // Keep that failure separate from the optional process exit code.
        let tool_error = value
            .pointer("/providerData/toolResult/error")
            .and_then(Value::as_str)
            .is_some_and(|error| !error.trim().is_empty());
        let blob = output
            .as_deref()
            .map(|text| bounded(text, self.max_text_bytes));
        self.session
            .as_mut()
            .expect("session ensured")
            .push(ItemProjection {
                seq,
                record_seq: seq,
                secondary_seqs: Vec::new(),
                ts_ms,
                semantic_role: semantic::TOOL_OUTPUT.to_owned(),
                basis: basis::RECORD_KIND.to_owned(),
                preview: None,
                detail: ItemDetail::ToolOutput {
                    call_id,
                    output: blob,
                    facts: ToolOutputFacts {
                        exit_code,
                        nonzero_exit: if tool_error {
                            Some(true)
                        } else {
                            exit_code.map(|code| code != 0)
                        },
                        ..ToolOutputFacts::default()
                    },
                },
                linked_session_native_id: None,
                searchable: false,
            });
    }

    fn push_runtime(&mut self, seq: u64, ts_ms: Option<i64>, role: &str, why: &str, text: &str) {
        let item = ItemProjection {
            seq,
            record_seq: seq,
            secondary_seqs: Vec::new(),
            ts_ms,
            semantic_role: role.to_owned(),
            basis: why.to_owned(),
            preview: Some(bounded(text, self.max_text_bytes)),
            detail: ItemDetail::Message { has_images: false },
            linked_session_native_id: None,
            searchable: false,
        };
        let session = self.session.as_mut().expect("session ensured");
        if let Some(turn) = session.active_loop.as_mut() {
            turn.push(item);
        } else {
            session.items.push(item);
        }
    }

    fn title(&mut self, value: &Value, rank: u8) {
        let title = title_text(value);
        let session = self.session.as_mut().expect("session ensured");
        if rank >= session.title_rank
            && let Some(title) = title
        {
            session.title = Some(title.to_owned());
            session.title_rank = rank;
        }
    }
}

fn bounded(text: &str, max_text_bytes: usize) -> BoundedText {
    BoundedText::bounded(text, max_text_bytes)
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn title_text(value: &Value) -> Option<&str> {
    string(value, "title")
        .or_else(|| string(value, "content"))
        .or_else(|| string(value, "text"))
}

fn timestamp_ms(value: &Value) -> Option<i64> {
    match value.get("timestamp") {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.parse().ok().or_else(|| parse_timestamp_ms(text)),
        _ => None,
    }
}

fn content_text(value: &Value) -> Option<String> {
    value.get("content").and_then(text_from_value)
}

fn text_from_value(value: &Value) -> Option<String> {
    let mut pieces = Vec::new();
    collect_text(value, &mut pieces);
    (!pieces.is_empty()).then(|| pieces.join("\n"))
}

fn collect_text(value: &Value, pieces: &mut Vec<String>) {
    match value {
        Value::String(text) => pieces.push(text.clone()),
        Value::Array(values) => {
            for value in values {
                collect_text(value, pieces);
            }
        }
        Value::Object(object) => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                pieces.push(text.to_owned());
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn split_user_query(text: &str) -> (Option<String>, &str) {
    // Only unwrap a complete envelope, optionally preceded by the Runtime's
    // reminder blocks. Tags quoted inside ordinary prose remain Human input.
    let mut remainder = text.trim_start();
    while let Some(after_name) = remainder.strip_prefix("<system-reminder") {
        if !after_name.starts_with('>')
            && !after_name.chars().next().is_some_and(char::is_whitespace)
        {
            return (None, text);
        }
        let Some(end) = remainder.find("</system-reminder>") else {
            return (None, text);
        };
        remainder = remainder[end + "</system-reminder>".len()..].trim_start();
    }
    if !remainder.starts_with(USER_QUERY_OPEN) {
        return (None, text);
    }
    let open = text.len() - remainder.len();
    let start = open + USER_QUERY_OPEN.len();
    let Some(relative_end) = text[start..].rfind(USER_QUERY_CLOSE) else {
        return (None, text);
    };
    let end = start + relative_end;
    if !text[end + USER_QUERY_CLOSE.len()..].trim().is_empty() {
        return (None, text);
    }
    let context = format!("{}{}", &text[..open], &text[end + USER_QUERY_CLOSE.len()..]);
    (Some(context), text[start..end].trim())
}

fn runtime_message_role(value: &Value) -> Option<&'static str> {
    let flag = |key: &str| {
        value
            .pointer(&format!("/providerData/{key}"))
            .and_then(Value::as_bool)
            == Some(true)
    };
    if ["isCompactInternal", "isCompacted", "isSummary"]
        .iter()
        .any(|key| flag(key))
        || value.pointer("/providerData/agent").and_then(Value::as_str) == Some("compact")
    {
        Some(semantic::RUNTIME_COMPACTION)
    } else if flag("skipRun")
        || value
            .pointer("/providerData/error")
            .is_some_and(Value::is_object)
    {
        Some(semantic::RUNTIME_NOTICE)
    } else if flag("isMeta") {
        Some(semantic::RUNTIME_INTERNAL_CONTEXT)
    } else {
        None
    }
}

fn argument_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Null => None,
        _ => serde_json::to_string(value).ok(),
    }
}

fn command_text(value: &Value) -> Option<String> {
    let parsed;
    let object = if let Some(object) = value.as_object() {
        object
    } else {
        parsed = serde_json::from_str::<Value>(value.as_str()?).ok()?;
        parsed.as_object()?
    };
    match object.get("command")? {
        Value::String(command) => Some(command.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{WorkbuddyProjector, split_user_query, timestamp_ms};

    #[test]
    fn unwraps_the_visible_user_query() {
        assert_eq!(
            split_user_query(
                "<system-reminder>x</system-reminder>\n<user_query>do it</user_query>"
            ),
            (
                Some("<system-reminder>x</system-reminder>\n".to_owned()),
                "do it"
            )
        );
    }

    #[test]
    fn query_wrapping_preserves_nested_literals_and_trailing_context() {
        assert_eq!(
            split_user_query(
                "<system-reminder>context</system-reminder><user_query>explain <user_query>x</user_query></user_query>\n"
            ),
            (
                Some("<system-reminder>context</system-reminder>\n".to_owned()),
                "explain <user_query>x</user_query>"
            )
        );
        for text in [
            "Explain <user_query>x</user_query> markup",
            "<user_query>x</user_query> trailing prose",
            "<system-reminder-example>x</system-reminder><user_query>x</user_query>",
        ] {
            assert_eq!(split_user_query(text), (None, text));
        }
        assert_eq!(
            split_user_query("<user_query>unfinished"),
            (None, "<user_query>unfinished")
        );
    }

    #[test]
    fn missing_identity_does_not_create_a_session_or_loop() {
        let mut projector = WorkbuddyProjector::new(100);
        projector.push(
            0,
            &json!({"type":"message","role":"user","content":[{"text":"unattributed"}]}),
        );
        assert!(projector.finish().is_empty());
        let mut projector = WorkbuddyProjector::new(100);
        projector.push(
            0,
            &json!({"type":"ai-title","sessionId":"s","title":"Title"}),
        );
        projector.push(1, &json!({"type":"message","sessionId":"s","cwd":"/repo","timestamp":42,"role":"assistant","status":"completed","content":[{"text":"before request"}]}));
        let sessions = projector.finish();
        assert_eq!(sessions[0].cwd.as_deref(), Some("/repo"));
        assert_eq!(sessions[0].started_at, Some(42));
        assert!(sessions[0].loops.is_empty());
        assert_eq!(sessions[0].items[0].semantic_role, "agent.commentary");
    }

    #[test]
    fn accepts_epoch_and_rfc3339_timestamps() {
        assert_eq!(timestamp_ms(&json!({"timestamp": 42})), Some(42));
        assert!(timestamp_ms(&json!({"timestamp": "2026-12-02T00:00:00Z"})).is_some());
    }
}
