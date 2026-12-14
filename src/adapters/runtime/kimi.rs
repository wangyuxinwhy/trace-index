//! Legacy Python Kimi CLI wire recordings and model-context fallback.
//!
//! Producer contracts in the kimi-cli 1.52.0 distribution: `kimi_cli/wire/{file,types}.py`, `soul/{context,kimisoul}.py`,
//! and `subagents/store.py`. The context file can be rewritten after compaction;
//! it is an alternative source, never a second witness stream for the wire log.

use std::path::Path;

use serde_json::Value;

use crate::adapters::projection::{
    self, BoundedText, ItemDetail, ItemProjection, LoopProjection, RecordFacts, SessionProjection,
    ToolOutputFacts,
};
use crate::adapters::semantic::{self, basis};
use crate::domain::{ReasoningRepresentation, Usage};
use crate::shell::syntax::lang;

pub(crate) fn session_dir(path: &Path) -> bool {
    let Some(workspace) = path.parent() else {
        return false;
    };
    workspace
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|n| n == "sessions")
        && workspace
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        && path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(super::is_uuid)
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Locator<'a> {
    session: &'a str,
    agent: Option<&'a str>,
    pub(crate) wire: bool,
}

pub(crate) fn transcript(path: &Path) -> Option<Locator<'_>> {
    let wire = match path.file_name()?.to_str()? {
        "wire.jsonl" => true,
        "context.jsonl" => false,
        _ => return None,
    };
    let dir = path.parent()?;
    let (session, agent) = if session_dir(dir) {
        (dir, None)
    } else {
        let agents = dir.parent()?;
        if agents.file_name()? != "subagents" || !session_dir(agents.parent()?) {
            return None;
        }
        (agents.parent()?, Some(dir.file_name()?.to_str()?))
    };
    Some(Locator {
        session: session.file_name()?.to_str()?,
        agent,
        wire,
    })
}

impl Locator<'_> {
    pub(crate) fn native_id(&self) -> String {
        let session = self.session.to_ascii_lowercase();
        match self.agent {
            Some(agent) => format!("{session}/subagents/{agent}"),
            None => session,
        }
    }

    pub(crate) fn recognizes(&self, value: &Value) -> bool {
        if self.wire {
            return value["type"] == "metadata"
                && value["protocol_version"]
                    .as_str()
                    .and_then(|v| v.strip_prefix("1."))
                    .is_some_and(|minor| {
                        !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())
                    });
        }
        match value["role"].as_str() {
            Some("_system_prompt" | "system") => value["content"].is_string(),
            Some("_checkpoint") => value["id"].is_u64(),
            Some("_usage") => value["token_count"].is_u64(),
            Some("user" | "assistant" | "tool") => {
                value["content"].is_string()
                    || value["content"].is_array()
                    || value["tool_calls"].is_array()
            }
            _ => false,
        }
    }
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "Kimi records POSIX seconds as a float"
)]
fn timestamp(value: &Value) -> Option<i64> {
    let ms = (value["timestamp"].as_f64()? * 1000.).floor();
    (ms.is_finite() && (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&ms))
        .then_some(ms as i64)
}

pub(crate) fn record_facts(value: &Value) -> RecordFacts {
    let message = &value["message"];
    let kind = message["type"]
        .as_str()
        .or(value["role"].as_str())
        .or(value["type"].as_str())
        .unwrap_or("unknown");
    let payload = &message["payload"];
    let sub = match kind {
        "ContentPart" => payload["type"].as_str(),
        "SubagentEvent" => payload["event"]["type"].as_str(),
        _ => None,
    };
    RecordFacts {
        ts_ms: timestamp(value),
        native_type: projection::native_type(kind, sub),
        parse_status: "ok",
        parse_error: None,
    }
}

/// Step status includes both token-bearing observations and unrelated UI updates.
/// Only publish a Loop total when every observed model step supplied its usage.
#[derive(Debug, Default)]
struct TokenCounts {
    step: Option<Usage>,
    started: bool,
    incomplete: bool,
    total: Option<Usage>,
}

impl TokenCounts {
    fn finish_step(&mut self) {
        if self.started {
            if let Some(usage) = self.step.take() {
                self.total = Some(projection::add_usage(self.total, usage));
            } else {
                self.incomplete = true;
            }
        }
        self.started = false;
    }
}

#[derive(Debug)]
pub(crate) struct KimiProjector {
    session: SessionProjection,
    wire: bool,
    active: bool,
    max_bytes: usize,
    /// Index within the active item list. Other calls' results can arrive
    /// between this call header and its unkeyed argument fragments.
    call: Option<usize>,
    final_candidates: Vec<usize>,
    usage: TokenCounts,
}

#[derive(Clone, Copy)]
struct Record {
    seq: u64,
    ts: Option<i64>,
    limit: usize,
}

impl Record {
    fn item(self, role: &str, why: &str, text: Option<&str>, detail: ItemDetail) -> ItemProjection {
        ItemProjection {
            seq: self.seq,
            record_seq: self.seq,
            secondary_seqs: Vec::new(),
            ts_ms: self.ts,
            semantic_role: role.to_owned(),
            basis: why.to_owned(),
            preview: text.map(|s| BoundedText::bounded(s, self.limit)),
            detail,
            linked_session_native_id: None,
            searchable: semantic::is_conversation(role),
        }
    }
}

impl KimiProjector {
    pub(crate) fn new(locator: Locator<'_>, max_bytes: usize) -> Self {
        Self {
            session: SessionProjection {
                runtime: None,
                session_uuid: locator.native_id(),
                identity_confirmed: false,
                start_seq: 0,
                started_at: None,
                cwd: None,
                title: None,
                forked_from_native_id: None,
                forked_from_locator: None,
                forked_from_record_seq: None,
                delegated_from_native_id: locator
                    .agent
                    .map(|_| locator.session.to_ascii_lowercase()),
                delegated_from_record_seq: None,
                items: Vec::new(),
                loops: Vec::new(),
            },
            wire: locator.wire,
            active: false,
            max_bytes,
            call: None,
            final_candidates: Vec::new(),
            usage: TokenCounts::default(),
        }
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        let r = Record {
            seq,
            ts: timestamp(value),
            limit: self.max_bytes,
        };
        // A wire metadata line alone may be a partially created recording.
        if self.wire
            && !(value["message"]["type"].is_string()
                && value["message"]["payload"].is_object()
                && r.ts.is_some())
        {
            return;
        }
        if !self.session.identity_confirmed {
            self.session.identity_confirmed = true;
            self.session.start_seq = seq;
            if self.session.delegated_from_native_id.is_some() {
                self.session.delegated_from_record_seq = Some(seq);
            }
        }
        if self.wire {
            self.wire_event(r, &value["message"]);
        } else {
            self.context(r, value);
        }
    }

    fn items(&mut self) -> &mut Vec<ItemProjection> {
        if self.active {
            &mut self.session.loops.last_mut().expect("active loop").items
        } else {
            &mut self.session.items
        }
    }

    fn begin(&mut self, seq: u64) {
        self.close(None);
        self.session.loops.push(LoopProjection {
            native_id: None,
            start_seq: seq,
            end_record_seq: None,
            outcome: None,
            model: None,
            usage: None,
            items: Vec::new(),
        });
        self.active = true;
    }

    fn close(&mut self, end: Option<u64>) {
        self.finish_call();
        if self.active {
            let turn = self.session.loops.last_mut().expect("active loop");
            turn.end_record_seq = end;
            if let Some(seq) = end {
                for index in &self.final_candidates {
                    let item = &mut turn.items[*index];
                    semantic::AGENT_FINAL_ANSWER.clone_into(&mut item.semantic_role);
                    basis::PHASE_FALLBACK_TASK_COMPLETE.clone_into(&mut item.basis);
                    item.secondary_seqs.push(seq);
                }
            }
            self.usage.finish_step();
            if !self.usage.incomplete {
                turn.usage = self.usage.total;
            }
        }
        self.active = false;
        self.usage = TokenCounts::default();
        self.final_candidates.clear();
    }

    fn wire_event(&mut self, r: Record, message: &Value) {
        let p = &message["payload"];
        match message["type"].as_str().unwrap_or("") {
            "TurnBegin" if p["user_input"].is_string() || p["user_input"].is_array() => {
                self.begin(r.seq);
                self.input(r, &p["user_input"], false, basis::RECORD_KIND);
            }
            "SteerInput" if self.active => {
                self.final_candidates.clear();
                self.input(r, &p["user_input"], true, basis::RECORD_KIND);
            }
            "TurnEnd" => self.close(Some(r.seq)),
            "StepBegin" | "StepRetry" | "StepInterrupted" => {
                self.finish_call();
                self.final_candidates.clear();
                if message["type"] == "StepRetry" {
                    self.usage.step = None;
                }
                if self.active && message["type"] == "StepBegin" {
                    self.usage.finish_step();
                    self.usage.started = true;
                }
            }
            "StatusUpdate" if self.usage.started && p["token_usage"].is_object() => {
                let usage = &p["token_usage"];
                self.usage.step = projection::normalized_usage(
                    usage["input_other"].as_u64(),
                    usage["input_cache_read"].as_u64(),
                    usage["input_cache_creation"].as_u64(),
                    usage["output"].as_u64(),
                    None,
                    false,
                );
            }
            "ContentPart" => self.content_part(r, p),
            "ToolCall" => self.tool_call(r, p),
            "ToolCallPart" => self.arguments_part(r, p),
            "ToolResult" if p["return_value"].is_object() => {
                self.final_candidates.clear();
                let result = &p["return_value"];
                let mut text = Vec::new();
                if let Some(msg) = result["message"].as_str().filter(|s| !s.is_empty()) {
                    text.push(msg);
                }
                text.extend(text_parts(&result["output"]));
                self.output(
                    r,
                    &p["tool_call_id"],
                    &text.join("\n"),
                    result["is_error"].as_bool(),
                );
            }
            // SubagentEvent relays the child wire. Its own Source owns those steps.
            _ => {}
        }
    }

    fn input(&mut self, r: Record, content: &Value, steering: bool, why: &str) {
        let role = if self.session.delegated_from_native_id.is_some() {
            semantic::AGENT_DELEGATION
        } else if steering {
            semantic::HUMAN_STEERING
        } else {
            semantic::HUMAN_REQUEST
        };
        let text = joined_text(content);
        let images = has_images(content);
        if text.is_none() && !images {
            return;
        }
        let mut item = r.item(
            role,
            why,
            text.as_deref(),
            ItemDetail::Message { has_images: images },
        );
        if role == semantic::AGENT_DELEGATION {
            item.linked_session_native_id = Some(self.session.session_uuid.clone());
        }
        self.items().push(item);
    }

    fn content_part(&mut self, r: Record, p: &Value) {
        match p["type"].as_str() {
            Some("text") => {
                if let Some(text) = p["text"].as_str().filter(|s| !s.is_empty()) {
                    let index = self.items().len();
                    self.items().push(r.item(
                        semantic::AGENT_COMMENTARY,
                        basis::PHASE_FALLBACK_COMMENTARY,
                        Some(text),
                        ItemDetail::Message { has_images: false },
                    ));
                    if self.active && self.wire {
                        self.final_candidates.push(index);
                    }
                }
            }
            Some("think") => {
                self.final_candidates.clear();
                let text = p["think"].as_str().filter(|s| !s.is_empty());
                let mut item = r.item(
                    semantic::AGENT_REASONING,
                    basis::BLOCK_TYPE,
                    text,
                    ItemDetail::Reasoning {
                        representation: ReasoningRepresentation::Full,
                    },
                );
                if item
                    .preview
                    .as_ref()
                    .and_then(|p| p.text.as_deref())
                    .is_none_or(str::is_empty)
                {
                    item.detail = ItemDetail::Reasoning {
                        representation: ReasoningRepresentation::Unavailable,
                    };
                    item.preview = None;
                }
                self.items().push(item);
            }
            _ => {}
        }
    }

    fn tool_call(&mut self, r: Record, p: &Value) {
        self.finish_call();
        self.final_candidates.clear();
        let (Some(id), Some(name)) = (
            p["id"].as_str().filter(|s| !s.is_empty()),
            p["function"]["name"].as_str(),
        ) else {
            return;
        };
        let args = projection::complete_arguments(
            p["function"]["arguments"].as_str().unwrap_or(""),
            self.max_bytes,
        );
        self.call = Some(self.items().len());
        self.items().push(r.item(
            semantic::AGENT_TOOL_CALL,
            basis::BLOCK_TYPE,
            None,
            ItemDetail::ToolCall {
                call_id: id.to_owned(),
                name: Some(name.to_owned()),
                args,
                cmd: None,
                cmd_lang: None,
                workdir: None,
                syntax: None,
            },
        ));
    }

    fn arguments_part(&mut self, r: Record, p: &Value) {
        let (Some(index), Some(part)) = (
            self.call,
            p["arguments_part"].as_str().filter(|s| !s.is_empty()),
        ) else {
            return;
        };
        let item = &mut self.items()[index];
        let ItemDetail::ToolCall { args, .. } = &mut item.detail else {
            unreachable!()
        };
        if let Some(buf) = args {
            if buf.len().saturating_add(part.len()) <= r.limit {
                buf.push_str(part);
            } else {
                *args = None;
            }
        }
        item.secondary_seqs.push(r.seq);
    }

    fn finish_call(&mut self) {
        let Some(index) = self.call.take() else {
            return;
        };
        let item = &mut self.items()[index];
        let ItemDetail::ToolCall {
            args,
            cmd,
            cmd_lang,
            name,
            ..
        } = &mut item.detail
        else {
            unreachable!()
        };
        let Some(parsed) = args
            .as_ref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            *args = None;
            return;
        };
        if name.as_deref() == Some("Shell")
            && let Some(command) = parsed["command"].as_str()
        {
            *cmd = Some(command.to_owned());
            *cmd_lang = Some(lang::SHELL);
        }
    }

    fn output(&mut self, r: Record, id: &Value, text: &str, failed: Option<bool>) {
        let Some(call_id) = id.as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        self.items().push(r.item(
            semantic::TOOL_OUTPUT,
            basis::RECORD_KIND,
            None,
            ItemDetail::ToolOutput {
                call_id: call_id.to_owned(),
                output: (!text.is_empty()).then(|| BoundedText::bounded(text, r.limit)),
                facts: ToolOutputFacts {
                    nonzero_exit: failed,
                    ..Default::default()
                },
            },
        ));
    }

    fn context(&mut self, r: Record, v: &Value) {
        let content = &v["content"];
        match v["role"].as_str().unwrap_or("") {
            "_system_prompt" | "system" => self.items().push(r.item(
                semantic::RUNTIME_INSTRUCTIONS,
                basis::WIRE_ROLE_SYSTEM,
                joined_text(content).as_deref(),
                ItemDetail::Message { has_images: false },
            )),
            "user" if content.is_string() || content.is_array() => {
                let parts = text_parts(content);
                if let Some((role, text)) = context_injection(&parts) {
                    self.items().push(r.item(
                        role,
                        basis::TAG_PREFIX,
                        Some(&text),
                        ItemDetail::Misc,
                    ));
                } else if parts.iter().any(|p| !p.is_empty()) || has_images(content) {
                    self.begin(r.seq);
                    self.input(r, content, false, basis::WIRE_ROLE_USER);
                }
            }
            "assistant" => {
                if let Some(text) = content.as_str().filter(|s| !s.is_empty()) {
                    self.items().push(r.item(
                        semantic::AGENT_COMMENTARY,
                        basis::PHASE_FALLBACK_COMMENTARY,
                        Some(text),
                        ItemDetail::Message { has_images: false },
                    ));
                }
                for part in content.as_array().into_iter().flatten() {
                    self.content_part(r, part);
                }
                for call in v["tool_calls"].as_array().into_iter().flatten() {
                    self.tool_call(r, call);
                    self.finish_call();
                }
            }
            "tool" => self.output(r, &v["tool_call_id"], &text_parts(content).join("\n"), None),
            _ => {}
        }
    }

    pub(crate) fn finish(mut self) -> SessionProjection {
        self.close(None);
        self.session
    }
}

fn text_parts(content: &Value) -> Vec<&str> {
    if let Some(s) = content.as_str() {
        return vec![s];
    }
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["type"] == "text")
        .filter_map(|p| p["text"].as_str())
        .collect()
}

fn joined_text(content: &Value) -> Option<String> {
    let text = text_parts(content).join("\n");
    (!text.is_empty()).then_some(text)
}

fn has_images(content: &Value) -> bool {
    content
        .as_array()
        .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image_url"))
}

// Kimi persists checkpoints, reminders and the compactor's result with user role.
fn context_injection(parts: &[&str]) -> Option<(&'static str, String)> {
    const COMPACTION: &str =
        "<system>Previous context has been compacted. Here is the compaction output:</system>";
    let (first, rest) = parts.split_first()?;
    if *first == COMPACTION {
        return Some((semantic::RUNTIME_COMPACTION, rest.join("\n")));
    }
    let text = first.trim();
    if parts.len() == 1
        && ((text.starts_with("<system>") && text.ends_with("</system>"))
            || (text.starts_with("<system-reminder>") && text.ends_with("</system-reminder>")))
    {
        return Some((semantic::RUNTIME_INTERNAL_CONTEXT, text.to_owned()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PARENT: &str =
        "sessions/0123456789abcdef0123456789abcdef/12345678-1234-4321-abcd-1234567890ab";

    #[test]
    fn detection_requires_native_locator_and_matching_opening_shape() {
        let dir = Path::new(PARENT);
        let wire = dir.join("wire.jsonl");
        let context = dir.join("context.jsonl");
        let header = json!({"type":"metadata","protocol_version":"1.10"});
        assert!(transcript(&wire).unwrap().recognizes(&header));
        for version in ["2.0", "1.", "1.x"] {
            assert!(
                !transcript(&wire)
                    .unwrap()
                    .recognizes(&json!({"type":"metadata","protocol_version":version}))
            );
        }
        assert!(!transcript(&context).unwrap().recognizes(&header));
        assert!(transcript(&dir.join("context_1.jsonl")).is_none());
        assert!(transcript(&dir.join("tasks/job/wire.jsonl")).is_none());
        assert!(transcript(Path::new("sessions/project/session/wire.jsonl")).is_none());
    }

    #[test]
    fn fallback_discriminates_injected_context_and_preserves_tools_and_media() {
        let path = Path::new(PARENT).join("context.jsonl");
        let mut projector = KimiProjector::new(transcript(&path).unwrap(), 256);
        for (seq, v) in [
            json!({"role":"_system_prompt","content":"Follow instructions"}),
            json!({"role":"_checkpoint","id":0}),
            json!({"role":"user","content":[{"type":"text","text":"inspect"},{"type":"image_url","image_url":{"url":"image"}}]}),
            json!({"role":"user","content":[{"type":"text","text":"<system-reminder>context</system-reminder>"}]}),
            json!({"role":"user","content":[{"type":"text","text":"<system>Previous context has been compacted. Here is the compaction output:</system>"},{"type":"text","text":"summary"}]}),
            json!({"role":"assistant","content":[{"type":"think","think":"","encrypted":"opaque"},{"type":"text","text":"checking"}],"tool_calls":[{"id":"t","function":{"name":"Other","arguments":"{\"command\":\"pwd\"}"}}]}),
            json!({"role":"tool","tool_call_id":"t","content":[{"type":"text","text":"result"}]}),
            json!({"role":"_usage","token_count":77}),
        ].iter().enumerate() { projector.push(seq as u64, v); }
        let s = projector.finish();
        assert_eq!(s.items[0].semantic_role, semantic::RUNTIME_INSTRUCTIONS);
        assert_eq!(s.loops.len(), 1);
        let turn = &s.loops[0];
        assert!(turn.end_record_seq.is_none() && turn.usage.is_none());
        let items = &turn.items;
        assert_eq!(
            items
                .iter()
                .map(|i| i.semantic_role.as_str())
                .collect::<Vec<_>>(),
            [
                semantic::HUMAN_REQUEST,
                semantic::RUNTIME_INTERNAL_CONTEXT,
                semantic::RUNTIME_COMPACTION,
                semantic::AGENT_REASONING,
                semantic::AGENT_COMMENTARY,
                semantic::AGENT_TOOL_CALL,
                semantic::TOOL_OUTPUT
            ]
        );
        assert_eq!(items[0].basis, basis::WIRE_ROLE_USER);
        assert!(matches!(
            items[0].detail,
            ItemDetail::Message { has_images: true }
        ));
        assert!(matches!(
            items[3].detail,
            ItemDetail::Reasoning {
                representation: ReasoningRepresentation::Unavailable
            }
        ));
        assert!(matches!(
            items[5].detail,
            ItemDetail::ToolCall { cmd: None, .. }
        ));
        assert!(items.iter().all(|item| item.ts_ms.is_none()));
    }
}
