//! `DeepSeek` Harness v4 append-only session events.
//!
//! Event names, source kinds, and content blocks follow DSH's `core/session`,
//! `llm/message`, `compaction`, `subagent`, and shell tool contracts. Native
//! `seq` is not a physical line number: every projection witness uses the
//! reader's sequence, including the session header.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::adapters::projection::{
    self, BoundedText, ItemDetail, ItemProjection, LoopProjection, RecordFacts, SessionProjection,
    ToolOutputFacts,
};
use crate::adapters::semantic::{self, basis};
use crate::domain::{LoopOutcome, Model, ReasoningRepresentation};

pub(crate) fn is_header(value: &Value) -> bool {
    value["type"] == "session"
        && value["version"] == 4
        && value["createdAt"].is_i64()
        && value["id"].as_str().is_some_and(|s| !s.is_empty())
        && value.get("cwd").is_none_or(Value::is_string)
}

pub(crate) fn record_facts(value: &Value) -> RecordFacts {
    RecordFacts {
        ts_ms: value["time"]
            .as_i64()
            .or_else(|| value["createdAt"].as_i64()),
        native_type: value["type"].as_str().unwrap_or("unknown").to_owned(),
        parse_status: "ok",
        parse_error: None,
    }
}

#[derive(Debug, Clone, Copy)]
struct ItemLocation {
    loop_index: Option<usize>,
    item_index: usize,
}

#[derive(Debug)]
struct PendingCompaction {
    location: ItemLocation,
    compaction_id: Option<String>,
}

#[derive(Debug)]
struct PendingDelegation {
    location: ItemLocation,
    label: Option<String>,
}

#[derive(Debug)]
pub(crate) struct DshProjector {
    max_text_bytes: usize,
    sessions: Vec<SessionProjection>,
    session: Option<SessionProjection>,
    active: Option<usize>,
    has_request: bool,
    model: Option<Model>,
    usage_incomplete: bool,
    shell_calls: HashSet<String>,
    delegation_calls: HashMap<String, ItemLocation>,
    teammate_delegations: HashMap<String, ItemLocation>,
    unlinked_delegations: Vec<PendingDelegation>,
    pending_compaction: Option<PendingCompaction>,
}

impl DshProjector {
    pub(crate) fn new(max_text_bytes: usize) -> Self {
        Self {
            max_text_bytes,
            sessions: Vec::new(),
            session: None,
            active: None,
            has_request: false,
            model: None,
            usage_incomplete: false,
            shell_calls: HashSet::new(),
            delegation_calls: HashMap::new(),
            teammate_delegations: HashMap::new(),
            unlinked_delegations: Vec::new(),
            pending_compaction: None,
        }
    }

    pub(crate) fn drain_completed(&mut self) -> Vec<SessionProjection> {
        std::mem::take(&mut self.sessions)
    }

    pub(crate) fn finish(mut self) -> Vec<SessionProjection> {
        if let Some(session) = self.session.take() {
            self.sessions.push(session);
        }
        self.sessions
    }

    fn active_turn_index(&self, data: &Value) -> Option<usize> {
        let index = self.active?;
        let turn = self.session.as_ref()?.loops.get(index)?;
        // Records without turn metadata may belong to the active execution;
        // an explicit different turn must never acquire its membership.
        if let Some(id) = data.get("turn") {
            let id = id.as_u64()?.to_string();
            if turn.native_id.as_deref() != Some(id.as_str()) {
                return None;
            }
        }
        Some(index)
    }

    fn turn_mut(&mut self, data: &Value) -> Option<&mut LoopProjection> {
        let index = self.active_turn_index(data)?;
        self.session.as_mut()?.loops.get_mut(index)
    }

    fn item_mut(&mut self, location: ItemLocation) -> Option<&mut ItemProjection> {
        let session = self.session.as_mut()?;
        match location.loop_index {
            Some(loop_index) => session
                .loops
                .get_mut(loop_index)?
                .items
                .get_mut(location.item_index),
            None => session.items.get_mut(location.item_index),
        }
    }

    fn emit(&mut self, item: ItemProjection, data: &Value) -> Option<ItemLocation> {
        if let Some(loop_index) = self.active_turn_index(data) {
            let items = &mut self.session.as_mut()?.loops[loop_index].items;
            items.push(item);
            Some(ItemLocation {
                loop_index: Some(loop_index),
                item_index: items.len() - 1,
            })
        } else {
            let items = &mut self.session.as_mut()?.items;
            items.push(item);
            Some(ItemLocation {
                loop_index: None,
                item_index: items.len() - 1,
            })
        }
    }

    fn item(
        &self,
        seq: u64,
        value: &Value,
        role: &str,
        why: &str,
        text: Option<&str>,
        detail: ItemDetail,
    ) -> ItemProjection {
        ItemProjection {
            seq,
            record_seq: seq,
            secondary_seqs: Vec::new(),
            ts_ms: record_facts(value).ts_ms,
            semantic_role: role.to_owned(),
            basis: why.to_owned(),
            preview: text.map(|s| BoundedText::bounded(s, self.max_text_bytes)),
            detail,
            linked_session_native_id: None,
            searchable: semantic::is_conversation(role),
        }
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        let kind = value["type"].as_str().unwrap_or("");
        let data = &value["data"];
        if kind == "session" {
            self.begin_session(seq, value);
            return;
        }
        if self.session.is_none() {
            return;
        }
        if kind != "user/message" && kind != "compaction/summary" {
            self.pending_compaction = None;
        }
        match kind {
            "session/title" => {
                if let Some(title) = data["title"].as_str() {
                    self.session.as_mut().unwrap().title = Some(title.to_owned());
                }
            }
            "turn/start" => {
                let Some(id) = data["turn"].as_u64() else {
                    return;
                };
                let session = self.session.as_mut().unwrap();
                session.loops.push(LoopProjection {
                    native_id: Some(id.to_string()),
                    start_seq: seq,
                    end_record_seq: None,
                    outcome: None,
                    model: self.model.clone(),
                    usage: None,
                    items: Vec::new(),
                });
                self.active = Some(session.loops.len() - 1);
                self.has_request = false;
                self.usage_incomplete = false;
            }
            "turn/end" => {
                if data["turn"].as_u64().is_none() {
                    return;
                }
                if let Some(turn) = self.turn_mut(data) {
                    turn.end_record_seq = Some(seq);
                    turn.outcome = match data["reason"]["kind"].as_str() {
                        Some("completed") => Some(LoopOutcome::Completed),
                        Some("aborted" | "interrupted" | "forked") => {
                            Some(LoopOutcome::Interrupted)
                        }
                        Some("error" | "blocked" | "max-tokens") => Some(LoopOutcome::Failed),
                        _ => None,
                    };
                    self.active = None;
                }
            }
            "model/selection" => {
                self.update_model(
                    data,
                    data["model"].as_str(),
                    data["reasoningEffort"].as_str(),
                    None,
                );
            }
            "request/context" => {
                self.update_model(
                    data,
                    data["model"].as_str(),
                    None,
                    data["contextWindow"].as_u64(),
                );
            }
            "request/header" => self.request_header(seq, value),
            "user/message" => self.user(seq, value),
            "system/message" => self.system_message(seq, value),
            "developer/message" => self.developer_message(seq, value),
            "assistant/message" => {
                self.account(data);
                self.assistant(seq, value);
            }
            "assistant/attempt" => self.account(data),
            "tool/call" => self.call(seq, value),
            "tool/result" => self.result(seq, value),
            "team/member" => self.team_member(data),
            "subagent/catalog" => self.subagent_catalog(data),
            "compaction/summary" => self.compaction_summary(seq, value),
            // Lifecycle/control/inbox events remain physical Records without
            // fabricating redundant timeline Items.
            _ => {}
        }
    }

    fn begin_session(&mut self, seq: u64, value: &Value) {
        if !is_header(value) {
            return;
        }
        if let Some(session) = self.session.take() {
            self.sessions.push(session);
        }
        let parent_session = value["parentSession"].as_str().filter(|s| !s.is_empty());
        let is_seeded = value["isSeeded"].as_bool().unwrap_or(false);
        let is_subagent = value["origin"].as_str() == Some("subagent");
        let (forked_from_native_id, forked_from_record_seq) = if is_seeded {
            (
                parent_session.map(str::to_owned),
                parent_session.map(|_| seq),
            )
        } else {
            (None, None)
        };
        let (delegated_from_native_id, delegated_from_record_seq) = if is_subagent {
            (
                parent_session.map(str::to_owned),
                parent_session.map(|_| seq),
            )
        } else {
            (None, None)
        };
        self.session = Some(SessionProjection {
            runtime: None,
            session_uuid: value["id"].as_str().unwrap().to_owned(),
            identity_confirmed: true,
            start_seq: seq,
            started_at: value["createdAt"].as_i64(),
            cwd: value["cwd"].as_str().map(str::to_owned),
            forked_from_native_id,
            forked_from_locator: None,
            forked_from_record_seq,
            delegated_from_native_id,
            delegated_from_record_seq,
            title: None,
            items: Vec::new(),
            loops: Vec::new(),
        });
        self.active = None;
        self.model = None;
        self.has_request = false;
        self.usage_incomplete = false;
        self.shell_calls.clear();
        self.delegation_calls.clear();
        self.teammate_delegations.clear();
        self.unlinked_delegations.clear();
        self.pending_compaction = None;
    }

    fn update_model(
        &mut self,
        data: &Value,
        id: Option<&str>,
        effort: Option<&str>,
        context_window: Option<u64>,
    ) {
        let Some(id) = id.filter(|s| !s.is_empty()) else {
            return;
        };
        let effort = effort.filter(|s| !s.is_empty());
        let session_model = merge_model(self.model.as_ref(), id, effort, context_window);
        self.model = Some(session_model.clone());
        if let Some(turn) = self.turn_mut(data) {
            let base = turn.model.as_ref().or(Some(&session_model));
            turn.model = Some(merge_model(
                base,
                id,
                effort.or(session_model.effort.as_deref()),
                context_window.or(session_model.context_window),
            ));
        }
    }

    fn request_header(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let header = &data["header"];
        let config = &header["config"];
        self.update_model(
            data,
            config["model"].as_str(),
            config["reasoningEffort"].as_str(),
            None,
        );
        let names: Vec<_> = blocks(&header["tools"])
            .filter_map(|tool| tool["name"].as_str())
            .filter(|name| !name.is_empty())
            .collect();
        if !names.is_empty() {
            let summary = format!("tools: {}", names.join(", "));
            let item = self.item(
                seq,
                value,
                semantic::RUNTIME_TOOL_CATALOG,
                basis::RECORD_KIND,
                Some(&summary),
                ItemDetail::Misc,
            );
            self.emit(item, data);
        }
    }

    fn system_message(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let Some(text) = content_text(&data["message"]["content"]) else {
            return;
        };
        let item = self.item(
            seq,
            value,
            semantic::RUNTIME_INSTRUCTIONS,
            basis::RECORD_KIND,
            Some(&text),
            ItemDetail::Misc,
        );
        self.emit(item, data);
    }

    fn developer_message(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let content = &data["message"]["content"];
        let text = content_text(content).or_else(|| developer_tool_updates(content));
        let Some(text) = text else {
            return;
        };
        let item = self.item(
            seq,
            value,
            semantic::RUNTIME_INSTRUCTIONS,
            basis::RECORD_KIND,
            Some(&text),
            ItemDetail::Misc,
        );
        self.emit(item, data);
    }

    fn compaction_summary(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let text = content_text(&data["summary"]);
        let item = self.item(
            seq,
            value,
            semantic::RUNTIME_COMPACTION,
            basis::RECORD_KIND,
            text.as_deref(),
            ItemDetail::Misc,
        );
        if let Some(location) = self.emit(item, data) {
            self.pending_compaction = Some(PendingCompaction {
                location,
                compaction_id: data["compactionId"].as_str().map(str::to_owned),
            });
        }
    }

    fn user(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let source = &data["source"];
        let source_kind = source["kind"].as_str();
        let has_images = blocks(&data["content"]).any(|b| b["type"] == "image");

        if source_kind == Some("compact-checkpoint") {
            self.compact_checkpoint(seq, value);
            return;
        }
        self.pending_compaction = None;

        if matches!(source_kind, Some("subagent-settled" | "agent-message")) {
            self.subagent_message(seq, value, source_kind, has_images);
            return;
        }

        // A user-role surface can be synthetic (goal rounds, skills, notices).
        // Only the producer's explicit human source establishes authorship.
        if source_kind != Some("user") {
            let role = match source["form"].as_str() {
                Some("instructions") => semantic::RUNTIME_INSTRUCTIONS,
                Some("catalog") => semantic::RUNTIME_TOOL_CATALOG,
                Some("snapshot") => semantic::RUNTIME_STATE,
                Some("notice" | "relay") => semantic::RUNTIME_NOTICE,
                _ => semantic::RUNTIME_INTERNAL_CONTEXT,
            };
            let text = content_text(&data["content"]);
            let item = self.item(
                seq,
                value,
                role,
                basis::RECORD_KIND,
                text.as_deref(),
                ItemDetail::Message { has_images },
            );
            self.emit(item, data);
            return;
        }

        let in_turn = self.active_turn_index(data).is_some();
        let role = if in_turn && self.has_request {
            semantic::HUMAN_STEERING
        } else {
            semantic::HUMAN_REQUEST
        };
        if in_turn {
            self.has_request = true;
        }
        let text = content_text(&data["content"]);
        let item = self.item(
            seq,
            value,
            role,
            basis::RECORD_KIND,
            text.as_deref(),
            ItemDetail::Message { has_images },
        );
        self.emit(item, data);
    }

    fn compact_checkpoint(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let compaction_id = data["source"]["compactionId"].as_str();
        if let Some(pending) = self.pending_compaction.take()
            && (pending.compaction_id.is_none()
                || compaction_id.is_none()
                || pending.compaction_id.as_deref() == compaction_id)
        {
            let replacement_text = content_text(&data["content"]);
            let max_bytes = self.max_text_bytes;
            if let Some(existing) = self.item_mut(pending.location) {
                existing.secondary_seqs = vec![seq];
                if existing.preview.is_none()
                    && let Some(text) = replacement_text.as_deref()
                {
                    existing.preview = Some(BoundedText::bounded(text, max_bytes));
                }
            }
            return;
        }
        let text = content_text(&data["content"]);
        let item = self.item(
            seq,
            value,
            semantic::RUNTIME_COMPACTION,
            basis::RECORD_KIND,
            text.as_deref(),
            ItemDetail::Misc,
        );
        self.emit(item, data);
    }

    fn subagent_message(
        &mut self,
        seq: u64,
        value: &Value,
        source_kind: Option<&str>,
        has_images: bool,
    ) {
        let data = &value["data"];
        let source = &data["source"];
        let sender = source["senderSessionId"].as_str().filter(|s| !s.is_empty());
        if source_kind == Some("subagent-settled") {
            let text = content_text(&data["content"]).or_else(|| {
                source["summary"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            });
            let mut item = self.item(
                seq,
                value,
                semantic::SUBAGENT_REPORT,
                basis::RECORD_KIND,
                text.as_deref(),
                ItemDetail::Message { has_images },
            );
            item.linked_session_native_id = sender.map(str::to_owned);
            self.emit(item, data);
            return;
        }

        let from_parent = sender.is_some()
            && self
                .session
                .as_ref()
                .and_then(|s| s.delegated_from_native_id.as_deref())
                == sender;
        let text = content_text(&data["content"]);
        if sender.is_some() && !from_parent {
            let mut item = self.item(
                seq,
                value,
                semantic::SUBAGENT_REPORT,
                basis::RECORD_KIND,
                text.as_deref(),
                ItemDetail::Message { has_images },
            );
            item.linked_session_native_id = sender.map(str::to_owned);
            self.emit(item, data);
        } else {
            let item = self.item(
                seq,
                value,
                semantic::RUNTIME_NOTICE,
                basis::RECORD_KIND,
                text.as_deref(),
                ItemDetail::Message { has_images },
            );
            self.emit(item, data);
        }
    }

    fn account(&mut self, data: &Value) {
        if self.active_turn_index(data).is_none() {
            return;
        }
        let Some(raw) = data
            .get("usage")
            .or_else(|| last_chunk(data, "usage").and_then(|c| c.get("usage")))
        else {
            // A failed/retried attempt or interrupted prefix that reported no
            // usage must not erase committed usage from other steps in the Loop.
            return;
        };
        let usage = normalize_usage(raw);
        if usage.is_none() {
            self.usage_incomplete = true;
        }
        let incomplete = self.usage_incomplete;
        if let Some(turn) = self.turn_mut(data) {
            turn.usage = if incomplete {
                None
            } else {
                usage.map(|u| projection::add_usage(turn.usage, u))
            };
        }
    }

    fn assistant(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let message = &data["message"];
        if let Some(id) = message["source"]["model"]
            .as_str()
            .filter(|s| !s.is_empty())
        {
            let session_model = self.model.clone();
            if let Some(turn) = self.turn_mut(data) {
                let base = turn
                    .model
                    .as_ref()
                    .filter(|m| m.id == id)
                    .or_else(|| session_model.as_ref().filter(|m| m.id == id));
                turn.model = Some(merge_model(base, id, None, None));
            }
        }
        let finish = last_chunk(data, "finish").and_then(|c| c["reason"]["kind"].as_str());
        for block in blocks(&message["content"]) {
            match block["type"].as_str() {
                Some("reasoning") => {
                    let text = block["text"].as_str().filter(|s| !s.is_empty());
                    let representation = if text.is_some() {
                        ReasoningRepresentation::Full
                    } else {
                        ReasoningRepresentation::Unavailable
                    };
                    let item = self.item(
                        seq,
                        value,
                        semantic::AGENT_REASONING,
                        basis::BLOCK_TYPE,
                        text,
                        ItemDetail::Reasoning { representation },
                    );
                    self.emit(item, data);
                }
                Some("text") => {
                    let (role, why) = if finish == Some("stop") && data["interrupted"] != true {
                        (semantic::AGENT_FINAL_ANSWER, basis::STOP_REASON_END_LOOP)
                    } else if finish.is_some() {
                        (semantic::AGENT_COMMENTARY, basis::STOP_REASON_CONTINUES)
                    } else {
                        (semantic::AGENT_COMMENTARY, basis::PHASE_FALLBACK_COMMENTARY)
                    };
                    let text = block["text"].as_str().filter(|s| !s.is_empty());
                    let item = self.item(
                        seq,
                        value,
                        role,
                        why,
                        text,
                        ItemDetail::Message { has_images: false },
                    );
                    self.emit(item, data);
                }
                // tool-call blocks duplicate the separate authoritative call event.
                _ => {}
            }
        }
    }

    fn call(&mut self, seq: u64, value: &Value) {
        let data = &value["data"];
        let Some(call_id) = data["callId"].as_str() else {
            return;
        };
        let name = data["name"].as_str();
        let raw = data["arguments"].as_str();
        let args: Option<Value> = raw.and_then(|s| serde_json::from_str(s).ok());
        let args = args.as_ref().unwrap_or(&Value::Null);

        if matches!(name, Some("subagent" | "spawn_teammate")) {
            let preview = args["prompt"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| args["description"].as_str().filter(|s| !s.is_empty()))
                .or(raw);
            let detail = ItemDetail::ToolCall {
                call_id: call_id.to_owned(),
                name: name.map(str::to_owned),
                cmd: None,
                cmd_lang: None,
                workdir: args["cwd"].as_str().map(str::to_owned),
                args: raw.and_then(|s| projection::complete_arguments(s, self.max_text_bytes)),
                syntax: None,
            };
            let item = self.item(
                seq,
                value,
                semantic::AGENT_DELEGATION,
                basis::RECORD_KIND,
                preview,
                detail,
            );
            if let Some(location) = self.emit(item, data) {
                self.delegation_calls.insert(call_id.to_owned(), location);
                if name == Some("spawn_teammate")
                    && let Some(member_name) = args["name"].as_str().filter(|s| !s.is_empty())
                {
                    self.teammate_delegations
                        .insert(member_name.to_owned(), location);
                }
                self.unlinked_delegations.push(PendingDelegation {
                    location,
                    label: args["description"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                });
            }
            return;
        }

        // Language comes from the tool contract, never from argument sniffing.
        let cmd_lang = match name {
            Some("bash") => Some(crate::shell::syntax::lang::SHELL),
            Some("pwsh") => Some(crate::shell::syntax::lang::POWERSHELL),
            _ => None,
        };
        let cmd = cmd_lang.and_then(|_| args["command"].as_str());
        if matches!(name, Some("bash" | "pwsh")) {
            self.shell_calls.insert(call_id.to_owned());
        }
        let detail = ItemDetail::ToolCall {
            call_id: call_id.to_owned(),
            name: name.map(str::to_owned),
            cmd: cmd.map(str::to_owned),
            cmd_lang: cmd.and(cmd_lang),
            workdir: args["workdir"].as_str().map(str::to_owned),
            args: raw.and_then(|s| projection::complete_arguments(s, self.max_text_bytes)),
            syntax: None,
        };
        let item = self.item(
            seq,
            value,
            semantic::AGENT_TOOL_CALL,
            basis::RECORD_KIND,
            cmd.or(raw),
            detail,
        );
        self.emit(item, data);
    }

    fn link_delegation(&mut self, location: ItemLocation, child_id: &str) {
        if child_id.is_empty() {
            return;
        }
        if let Some(item) = self.item_mut(location)
            && item.linked_session_native_id.is_none()
        {
            item.linked_session_native_id = Some(child_id.to_owned());
        }
        self.unlinked_delegations.retain(|pending| {
            pending.location.loop_index != location.loop_index
                || pending.location.item_index != location.item_index
        });
    }

    fn team_member(&mut self, data: &Value) {
        let member = &data["member"];
        let Some(child_id) = member["id"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(name) = member["name"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        if let Some(&location) = self.teammate_delegations.get(name) {
            self.link_delegation(location, child_id);
        }
    }

    fn subagent_catalog(&mut self, data: &Value) {
        let Some(child_id) = data["childId"].as_str().filter(|s| !s.is_empty()) else {
            return;
        };
        let label = data["label"].as_str().filter(|s| !s.is_empty());
        let matched_index = label
            .and_then(|label| {
                self.unlinked_delegations
                    .iter()
                    .position(|pending| pending.label.as_deref() == Some(label))
            })
            .or_else(|| {
                let active = self.active;
                self.unlinked_delegations
                    .iter()
                    .position(|pending| pending.location.loop_index == active)
            });
        if let Some(index) = matched_index {
            let location = self.unlinked_delegations.remove(index).location;
            self.link_delegation(location, child_id);
        }
    }

    fn result(&mut self, seq: u64, value: &Value) {
        // Surface replacements (e.g. `compaction/prune` rewriting an earlier
        // `tool/result` for the model view) are not new tool executions; the
        // physical Record remains indexed while the append-origin Item remains
        // the canonical transcript fact.
        if is_surface_replacement(value) {
            return;
        }
        let data = &value["data"];
        let message = &data["message"];
        let Some(call_id) = message["toolCallId"]
            .as_str()
            .or_else(|| message["source"]["callId"].as_str())
        else {
            return;
        };
        let text = content_text(&message["content"]);
        if let Some(&location) = self.delegation_calls.get(call_id)
            && let Some(child_id) = text.as_deref().and_then(delegation_result_child_id)
        {
            self.link_delegation(location, &child_id);
        }
        // Only bash/pwsh tool producers emit the established terminal markers.
        // Missing markers never imply a successful zero exit.
        let (exit_code, abnormal_failure) = if self.shell_calls.contains(call_id) {
            text.as_deref().map_or((None, false), shell_status_markers)
        } else {
            (None, false)
        };
        let failed = match (message["isError"].as_bool(), exit_code, abnormal_failure) {
            (Some(true), _, _) | (_, _, true) => Some(true),
            (_, Some(code), _) => Some(code != 0),
            (reported, None, false) => reported,
        };
        let detail = ItemDetail::ToolOutput {
            call_id: call_id.to_owned(),
            output: text
                .as_deref()
                .map(|s| BoundedText::bounded(s, self.max_text_bytes)),
            facts: ToolOutputFacts {
                exit_code,
                nonzero_exit: failed,
                ..ToolOutputFacts::default()
            },
        };
        let item = self.item(
            seq,
            value,
            semantic::TOOL_OUTPUT,
            if exit_code.is_some() || abnormal_failure {
                basis::TEXT_PREFIX
            } else {
                basis::RECORD_KIND
            },
            text.as_deref(),
            detail,
        );
        self.emit(item, data);
    }
}

fn merge_model(
    existing: Option<&Model>,
    id: &str,
    effort: Option<&str>,
    context_window: Option<u64>,
) -> Model {
    let same = existing.filter(|model| model.id == id);
    Model {
        id: id.to_owned(),
        effort: effort
            .map(str::to_owned)
            .or_else(|| same.and_then(|model| model.effort.clone())),
        context_window: context_window.or_else(|| same.and_then(|model| model.context_window)),
    }
}

fn blocks(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn content_text(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return (!s.is_empty()).then(|| s.to_owned());
    }
    let texts: Vec<_> = blocks(value)
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .filter(|s| !s.is_empty())
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n"))
}

fn developer_tool_updates(value: &Value) -> Option<String> {
    let updates: Vec<String> = blocks(value)
        .filter_map(|block| match block["type"].as_str() {
            Some("tool-addition") => block["toolName"].as_str().map(|name| format!("+{name}")),
            Some("tool-removal") => block["toolName"].as_str().map(|name| format!("-{name}")),
            _ => None,
        })
        .collect();
    (!updates.is_empty()).then(|| format!("tool updates: {}", updates.join(", ")))
}

fn delegation_result_child_id(text: &str) -> Option<String> {
    if let Some(rest) = text.trim().strip_prefix("started subagent ") {
        let id = rest.split_whitespace().next()?;
        if !id.is_empty() {
            return Some(id.to_owned());
        }
    }
    let parsed: Value = serde_json::from_str(text).ok()?;
    parsed["subagentId"]
        .as_str()
        .or_else(|| parsed["member"]["id"].as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn last_chunk<'a>(data: &'a Value, kind: &str) -> Option<&'a Value> {
    data["stream"]
        .as_array()?
        .iter()
        .rev()
        .filter_map(|r| r.get("chunk"))
        .find(|c| c["type"] == kind)
}

// DSH reports disjoint input buckets. An exact provider total can establish
// aggregate input even when a cache subset was omitted; absent cache subsets
// stay absent. Without either source of aggregate truth, usage stays unknown.
fn normalize_usage(value: &Value) -> Option<crate::domain::Usage> {
    let input = value["inputTokens"].as_u64()?;
    let output = value["outputTokens"].as_u64()?;
    let optional = |key: &str| -> Option<Option<u64>> {
        match value.get(key) {
            None => Some(None),
            Some(v) => v.as_u64().map(Some),
        }
    };
    let cached = optional("cacheReadTokens")?;
    let cache_write = optional("cacheWriteTokens")?;
    let reasoning = optional("reasoningTokens")?;
    if reasoning.is_some_and(|r| r > output) {
        return None;
    }
    let known = input
        .checked_add(cached.unwrap_or(0))?
        .checked_add(cache_write.unwrap_or(0))?;
    let input = if let Some(total) = value.get("totalTokens") {
        let prompt = total.as_u64()?.checked_sub(output)?;
        if prompt < known || (cached.is_some() && cache_write.is_some() && prompt != known) {
            return None;
        }
        prompt
    } else {
        cached?;
        cache_write?;
        known
    };
    projection::normalized_usage(
        Some(input),
        cached,
        cache_write,
        Some(output),
        reasoning,
        true,
    )
}

fn is_surface_replacement(value: &Value) -> bool {
    value["surfaceOp"]["op"].as_str() == Some("replace")
}

/// Extracts established terminal status markers appended by DSH's `bash` and
/// `pwsh` tools (including persistent-shell variants). Walks contiguous
/// trailing bracketed marker lines so stacked markers (e.g. sandbox denial +
/// timeout + signal, or timeout + exit code) are all observed without matching
/// ordinary command stdout.
fn shell_status_markers(text: &str) -> (Option<i64>, bool) {
    let mut exit_code = None;
    let mut abnormal = false;
    for line in text.lines().rev() {
        let trimmed = line.trim();
        let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
            break;
        };
        if let Some(code) = inner
            .strip_prefix("exit code: ")
            .or_else(|| inner.strip_prefix("Command finished with exit code "))
            .or_else(|| inner.strip_prefix("shell exited: code "))
            && !code.is_empty()
            && code.bytes().all(|b| b.is_ascii_digit())
            && let Ok(parsed) = code.parse::<i64>()
        {
            exit_code = Some(parsed);
        } else if inner.starts_with("timed out after ")
            || inner.starts_with("killed by signal: ")
            || inner.starts_with("shell killed by signal: ")
        {
            abnormal = true;
        }
    }
    (exit_code, abnormal)
}

#[cfg(test)]
mod tests;
