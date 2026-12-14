//! Local Antigravity CLI conversation transcript projection.

use std::collections::VecDeque;
use std::path::Path;

use serde_json::Value;

use crate::adapters::projection::{
    self, BoundedText, ItemDetail, ItemProjection, LoopProjection, RecordFacts, SessionProjection,
    ToolOutputFacts, native_type,
};
use crate::adapters::semantic::{self, basis};
use crate::adapters::timestamp::parse_timestamp_ms;
use crate::domain::{Model, ReasoningRepresentation, Usage};
use crate::shell::syntax::lang;

/// Returns true when `path` is an Antigravity conversation directory
/// (`.../brain/<conversation-uuid>`).
///
/// Discovery uses this to jump straight to `.system_generated/logs` instead of
/// recursively walking thousands of per-step artifact directories.
pub(crate) fn conversation_dir(path: &Path) -> bool {
    let Some(parent_name) = path.parent().and_then(Path::file_name) else {
        return false;
    };
    if parent_name != "brain" {
        return false;
    }
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(super::is_uuid)
}

/// The producer places its conversation UUID in the transcript locator, not
/// in each payload. The exact layout also excludes chunk copies and artifacts.
pub(crate) fn transcript(path: &Path) -> Option<(String, bool)> {
    let full = match path.file_name()?.to_str()? {
        "transcript_full.jsonl" => true,
        "transcript.jsonl" => false,
        _ => return None,
    };
    let logs = path.parent()?;
    let generated = logs.parent()?;
    let conversation = generated.parent()?;
    if logs.file_name()? != "logs"
        || generated.file_name()? != ".system_generated"
        || !conversation_dir(conversation)
    {
        return None;
    }
    let id = conversation.file_name()?.to_str()?;
    Some((id.to_ascii_lowercase(), full))
}

pub(crate) fn is_step(value: &Value) -> bool {
    value.get("step_index").and_then(Value::as_u64).is_some()
        && string(value, "source").is_some()
        && string(value, "type").is_some()
        && string(value, "status").is_some()
        && timestamp(value).is_some()
}

pub(crate) fn record_facts(value: &Value) -> RecordFacts {
    RecordFacts {
        ts_ms: timestamp(value),
        native_type: native_type(
            string(value, "source").unwrap_or("unknown"),
            string(value, "type"),
        ),
        parse_status: "ok",
        parse_error: None,
    }
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn timestamp(value: &Value) -> Option<i64> {
    string(value, "created_at").and_then(parse_timestamp_ms)
}

/// Maximum negative clock jitter tolerated when pairing a `MODEL/GENERIC`
/// tool result with a preceding `PLANNER_RESPONSE` tool call.
const MAX_PAIRING_CLOCK_SKEW_MS: i64 = 5_000;

/// Pending tool call emitted by the most recent `PLANNER_RESPONSE` step.
///
/// Stored per raw `tool_calls` array slot (including unnamed entries with
/// `call_id: None`) so positional pairing with subsequent `MODEL/GENERIC`
/// steps never drifts when an entry omits `name`.
#[derive(Debug, Clone)]
struct PendingToolCall {
    call_id: Option<String>,
    tool_name: Option<String>,
    called_at: Option<i64>,
}

#[derive(Debug)]
pub(crate) struct AntigravityProjector {
    session: SessionProjection,
    max_text_bytes: usize,
    /// The active Loop observed a model step whose accounting was absent, so
    /// its total is unknown rather than the sum of the remaining steps.
    usage_incomplete: bool,
    active_loop_has_planner: bool,
    pending_calls: VecDeque<PendingToolCall>,
}

/// Accounting observed in the appended tail before its first new `USER_INPUT`,
/// destined for the existing tail Loop.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeadingUsage {
    /// No accounting-bearing step was appended to the existing tail Loop.
    #[default]
    None,
    /// Complete per-step accounting to add to the stored Loop total.
    Add(Usage),
    /// A model step without accounting makes the Loop total unknown.
    Incomplete,
}

/// Incremental tail projection emitted by [`AntigravityTailProjector`] for
/// Records appended after a cryptographically verified indexed prefix.
#[derive(Debug, Default)]
pub(crate) struct AntigravityTailDelta {
    /// Latest model observed in `PLANNER_RESPONSE` steps before the first new
    /// `USER_INPUT` in the tail (applies to the existing tail Loop when one
    /// exists in storage).
    pub(crate) leading_loop_model: Option<Model>,
    /// Accounting from steps before the first new `USER_INPUT` in the tail.
    pub(crate) leading_usage: LeadingUsage,
    /// Items emitted before the first new `USER_INPUT` in the tail (append to
    /// the existing tail Loop, or as Session-level Items if no Loop exists).
    pub(crate) leading_items: Vec<ItemProjection>,
    /// New Loops opened by `USER_INPUT` steps in the appended tail.
    pub(crate) new_loops: Vec<LoopProjection>,
    /// True when the appended tail observed a `MODEL/GENERIC` step before any
    /// `PLANNER_RESPONSE` in the tail, requiring a prefix replay to pair it
    /// against its calling `PLANNER_RESPONSE`.
    pub(crate) requires_prefix_replay: bool,
}

/// Tail-only Antigravity projector for append-only updates.
///
/// Antigravity projection is append-only for completed turns: when a tail
/// starts at a turn boundary (no leading `MODEL/GENERIC` before the first
/// `PLANNER_RESPONSE`), projecting only newly appended Records produces a delta
/// that commits bit-identically to a full prefix replay. Mid-turn tails set
/// `requires_prefix_replay` and fall back cleanly to transactional replay.
#[derive(Debug)]
pub(crate) struct AntigravityTailProjector {
    delta: AntigravityTailDelta,
    max_text_bytes: usize,
    usage_incomplete: bool,
    active_loop_has_planner: bool,
    pending_calls: VecDeque<PendingToolCall>,
    seen_planner_in_tail: bool,
}

trait StepTarget {
    fn open_loop(&mut self, projected_loop: LoopProjection);
    fn has_active_loop(&self) -> bool;
    fn active_loop_has_planner(&self) -> bool;
    fn set_active_loop_model(&mut self, model: Model);
    fn push_item(&mut self, item: ItemProjection);
    /// `None` reports a model step whose accounting is absent.
    fn account(&mut self, sample: Option<Usage>);
    fn clear_pending_calls(&mut self);
    fn push_pending_call(&mut self, call: PendingToolCall);
    fn pop_pending_call(&mut self) -> Option<PendingToolCall>;
    fn note_planner_step(&mut self);
    /// Returns `true` when a leading `GENERIC` step cannot be paired without
    /// prefix state and the tail projector must fall back to full replay.
    fn needs_prefix_for_generic(&mut self) -> bool;
    /// Returns `true` when a `SYSTEM_MESSAGE` arrives in a tail before any new
    /// Loop has opened, requiring prefix replay to decide Loop boundaries.
    fn needs_prefix_for_system_message(&mut self) -> bool;
}

fn accumulate(total: &mut Option<Usage>, incomplete: &mut bool, sample: Option<Usage>) {
    match sample {
        Some(sample) if !*incomplete => *total = Some(projection::add_usage(*total, sample)),
        Some(_) => {}
        None => {
            *incomplete = true;
            *total = None;
        }
    }
}

impl StepTarget for AntigravityProjector {
    fn open_loop(&mut self, projected_loop: LoopProjection) {
        self.session.loops.push(projected_loop);
        self.usage_incomplete = false;
        self.active_loop_has_planner = false;
    }

    fn has_active_loop(&self) -> bool {
        !self.session.loops.is_empty()
    }

    fn active_loop_has_planner(&self) -> bool {
        self.active_loop_has_planner
    }

    fn set_active_loop_model(&mut self, model: Model) {
        if let Some(active) = self.session.loops.last_mut() {
            active.model = Some(model);
        }
    }

    fn push_item(&mut self, item: ItemProjection) {
        if let Some(active) = self.session.loops.last_mut() {
            active.items.push(item);
        } else {
            self.session.items.push(item);
        }
    }

    fn account(&mut self, sample: Option<Usage>) {
        // Steps before the first input belong to no Loop.
        if let Some(active) = self.session.loops.last_mut() {
            accumulate(&mut active.usage, &mut self.usage_incomplete, sample);
        }
    }

    fn clear_pending_calls(&mut self) {
        self.pending_calls.clear();
    }

    fn push_pending_call(&mut self, call: PendingToolCall) {
        self.pending_calls.push_back(call);
    }

    fn pop_pending_call(&mut self) -> Option<PendingToolCall> {
        self.pending_calls.pop_front()
    }

    fn note_planner_step(&mut self) {
        if !self.session.loops.is_empty() {
            self.active_loop_has_planner = true;
        }
    }

    fn needs_prefix_for_generic(&mut self) -> bool {
        false
    }

    fn needs_prefix_for_system_message(&mut self) -> bool {
        false
    }
}

impl StepTarget for AntigravityTailProjector {
    fn open_loop(&mut self, projected_loop: LoopProjection) {
        self.delta.new_loops.push(projected_loop);
        self.usage_incomplete = false;
        self.active_loop_has_planner = false;
    }

    fn has_active_loop(&self) -> bool {
        !self.delta.new_loops.is_empty()
    }

    fn active_loop_has_planner(&self) -> bool {
        self.active_loop_has_planner
    }

    fn set_active_loop_model(&mut self, model: Model) {
        if let Some(active) = self.delta.new_loops.last_mut() {
            active.model = Some(model);
        } else {
            self.delta.leading_loop_model = Some(model);
        }
    }

    fn push_item(&mut self, item: ItemProjection) {
        if let Some(active) = self.delta.new_loops.last_mut() {
            active.items.push(item);
        } else {
            self.delta.leading_items.push(item);
        }
    }

    fn account(&mut self, sample: Option<Usage>) {
        if let Some(active) = self.delta.new_loops.last_mut() {
            accumulate(&mut active.usage, &mut self.usage_incomplete, sample);
            return;
        }
        self.delta.leading_usage = match (self.delta.leading_usage, sample) {
            (LeadingUsage::Incomplete, _) | (_, None) => LeadingUsage::Incomplete,
            (LeadingUsage::None, Some(sample)) => LeadingUsage::Add(sample),
            (LeadingUsage::Add(total), Some(sample)) => {
                LeadingUsage::Add(projection::add_usage(Some(total), sample))
            }
        };
    }

    fn clear_pending_calls(&mut self) {
        self.pending_calls.clear();
    }

    fn push_pending_call(&mut self, call: PendingToolCall) {
        self.pending_calls.push_back(call);
    }

    fn pop_pending_call(&mut self) -> Option<PendingToolCall> {
        self.pending_calls.pop_front()
    }

    fn note_planner_step(&mut self) {
        self.seen_planner_in_tail = true;
        if !self.delta.new_loops.is_empty() {
            self.active_loop_has_planner = true;
        }
    }

    fn needs_prefix_for_generic(&mut self) -> bool {
        if !self.seen_planner_in_tail {
            self.delta.requires_prefix_replay = true;
            return true;
        }
        false
    }

    fn needs_prefix_for_system_message(&mut self) -> bool {
        if self.delta.new_loops.is_empty() {
            self.delta.requires_prefix_replay = true;
            return true;
        }
        false
    }
}

impl AntigravityTailProjector {
    pub(crate) fn new(max_text_bytes: usize) -> Self {
        Self {
            delta: AntigravityTailDelta::default(),
            max_text_bytes,
            usage_incomplete: false,
            active_loop_has_planner: false,
            pending_calls: VecDeque::new(),
            seen_planner_in_tail: false,
        }
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        if !is_step(value) {
            return;
        }
        let max_text_bytes = self.max_text_bytes;
        project_step(self, seq, value, max_text_bytes);
    }

    pub(crate) fn finish(self) -> AntigravityTailDelta {
        self.delta
    }
}

impl AntigravityProjector {
    pub(crate) fn new(session_uuid: String, max_text_bytes: usize) -> Self {
        Self {
            session: SessionProjection {
                runtime: None,
                session_uuid,
                identity_confirmed: false,
                start_seq: 0,
                started_at: None,
                cwd: None,
                forked_from_native_id: None,
                forked_from_locator: None,
                forked_from_record_seq: None,
                delegated_from_native_id: None,
                delegated_from_record_seq: None,
                title: None,
                items: Vec::new(),
                loops: Vec::new(),
            },
            max_text_bytes,
            usage_incomplete: false,
            active_loop_has_planner: false,
            pending_calls: VecDeque::new(),
        }
    }

    pub(crate) fn finish(self) -> SessionProjection {
        self.session
    }

    /// Antigravity projects `MODEL/GENERIC` steps as heuristic `tool.output`
    /// items and `CHECKPOINT` steps for Loop accounting, so prefix records
    /// cannot be skipped during full replay. Normal append-only updates bypass
    /// prefix replay altogether via [`AntigravityTailProjector`].
    #[allow(
        clippy::unused_self,
        reason = "matches the Adapter projector prefix-skip interface"
    )]
    pub(crate) fn can_skip_prefix_record(&self, _bytes: &[u8]) -> bool {
        false
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        if !is_step(value) {
            return;
        }
        if !self.session.identity_confirmed {
            self.session.identity_confirmed = true;
            self.session.start_seq = seq;
        }
        self.session.started_at = self.session.started_at.or_else(|| timestamp(value));
        if self.session.delegated_from_native_id.is_none()
            && !self.active_loop_has_planner
            && self.session.loops.len() <= 1
            && string(value, "source") == Some("SYSTEM")
            && string(value, "type") == Some("SYSTEM_MESSAGE")
            && let Some(parent_uuid) = string(value, "content")
                .and_then(|text| parse_delegated_parent_uuid(text, &self.session.session_uuid))
        {
            self.session.delegated_from_native_id = Some(parent_uuid);
            self.session.delegated_from_record_seq = Some(seq);
        }
        let max_text_bytes = self.max_text_bytes;
        project_step(self, seq, value, max_text_bytes);
    }
}

fn parse_delegated_parent_uuid(content: &str, self_uuid: &str) -> Option<String> {
    let rest = content.split("sender=").nth(1)?;
    let token = rest.split_whitespace().next()?;
    // Background task wakeups carry `<self_uuid>/task-N`; Swarm board notices
    // carry `sender=system`. Only a bare conversation UUID names a parent.
    if token.contains('/') || token == self_uuid || !is_uuid_like(token) {
        return None;
    }
    Some(token.to_owned())
}

fn is_uuid_like(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(idx, &b)| match idx {
        8 | 13 | 18 | 23 => b == b'-',
        _ => b.is_ascii_hexdigit(),
    })
}

fn project_step(target: &mut impl StepTarget, seq: u64, value: &Value, max_text_bytes: usize) {
    let step = Step {
        seq,
        value,
        max_text_bytes,
    };
    match (string(value, "source"), string(value, "type")) {
        (Some("USER_EXPLICIT"), Some("USER_INPUT")) => {
            target.clear_pending_calls();
            // The persisted log gives an explicit input but omits the
            // outer execution id and terminal event. Partition on input
            // for navigation, marking the request classification heuristic.
            target.open_loop(LoopProjection {
                native_id: None,
                start_seq: seq,
                end_record_seq: None,
                outcome: None,
                model: None,
                usage: None,
                items: vec![step.message(semantic::HUMAN_REQUEST, basis::NO_MARKER)],
            });
        }
        (Some("MODEL"), Some("PLANNER_RESPONSE")) => project_planner_response(target, &step),
        (Some("MODEL"), Some("GENERIC")) => project_generic_tool_output(target, &step),
        (Some(source @ ("SYSTEM" | "SYSTEM_SDK")), Some("SYSTEM_MESSAGE"))
            if string(value, "content").is_some() =>
        {
            if target.needs_prefix_for_system_message() {
                return;
            }
            let item = step.message(semantic::RUNTIME_NOTICE, basis::NATIVE_SUBTYPE);
            let opens_loop = !target.has_active_loop()
                || (source == "SYSTEM_SDK" && target.active_loop_has_planner());
            if opens_loop {
                target.clear_pending_calls();
                target.open_loop(LoopProjection {
                    native_id: None,
                    start_seq: seq,
                    end_record_seq: None,
                    outcome: None,
                    model: None,
                    usage: None,
                    items: vec![item],
                });
            } else {
                target.push_item(item);
            }
        }
        (Some("SYSTEM"), Some("ERROR_MESSAGE")) => {
            let mut item = step.message(semantic::RUNTIME_NOTICE, basis::NATIVE_SUBTYPE);
            if item.preview.is_none() {
                item.preview = step.blob("error");
            }
            target.push_item(item);
        }
        // Compaction checkpoints account model tokens when present and publish
        // their compaction summary text as `runtime.compaction_summary`.
        (Some("SYSTEM"), Some("CHECKPOINT")) => {
            if has_any_usage_field(value) {
                target.account(step_usage(value));
            }
            if let Some(summary) = step.blob("content") {
                let mut item = step.item(
                    semantic::RUNTIME_COMPACTION,
                    basis::NATIVE_SUBTYPE,
                    Some(summary),
                    ItemDetail::Message { has_images: false },
                );
                item.searchable = false;
                target.push_item(item);
            }
        }
        // Non-model display rows remain physical Records.
        _ => {}
    }
}

fn has_any_usage_field(value: &Value) -> bool {
    ["input_tokens", "cache_read_tokens", "output_tokens"]
        .into_iter()
        .any(|key| value.get(key).is_some_and(|field| !field.is_null()))
}

/// Extracts per-step token accounting from an Antigravity step.
///
/// Antigravity records uncached `input_tokens` separately from
/// `cache_read_tokens`, alongside `output_tokens`. All three fields must be
/// present so a partial report never understates total input.
fn step_usage(value: &Value) -> Option<Usage> {
    let input = value.get("input_tokens").and_then(Value::as_u64)?;
    let cached = value.get("cache_read_tokens").and_then(Value::as_u64)?;
    let output = value.get("output_tokens").and_then(Value::as_u64)?;
    projection::normalized_usage(Some(input), Some(cached), None, Some(output), None, false)
}

fn project_planner_response(target: &mut impl StepTarget, step: &Step<'_>) {
    target.note_planner_step();
    target.clear_pending_calls();
    target.account(step_usage(step.value));
    if let Some(model) = string(step.value, "model") {
        target.set_active_loop_model(Model {
            id: model.to_owned(),
            effort: None,
            context_window: None,
        });
    }
    if let Some(thinking) = step.blob("thinking") {
        target.push_item(step.item(
            semantic::AGENT_REASONING,
            basis::NATIVE_SUBTYPE,
            Some(thinking),
            ItemDetail::Reasoning {
                representation: ReasoningRepresentation::Full,
            },
        ));
    }
    let status = string(step.value, "status");
    let calls = step.value.get("tool_calls").and_then(Value::as_array);
    let has_tool_calls = calls.is_some_and(|list| !list.is_empty());
    if string(step.value, "content").is_some() {
        let role = if !has_tool_calls && !matches!(status, Some("ERROR" | "CANCELED")) {
            semantic::AGENT_FINAL_ANSWER
        } else {
            semantic::AGENT_COMMENTARY
        };
        target.push_item(step.message(role, basis::PHASE_FALLBACK_COMMENTARY));
    }
    if let Some(error) = step.blob("error") {
        let mut item = step.item(
            semantic::RUNTIME_NOTICE,
            basis::NATIVE_SUBTYPE,
            Some(error),
            ItemDetail::Message { has_images: false },
        );
        item.searchable = false;
        target.push_item(item);
    }
    if let Some(calls) = calls {
        let called_at = timestamp(step.value);
        for (position, call) in calls.iter().enumerate() {
            if let Some(name) = string(call, "name") {
                target.push_pending_call(PendingToolCall {
                    call_id: Some(format!("{}:{position}", step.seq)),
                    tool_name: Some(name.to_owned()),
                    called_at,
                });
                target.push_item(step.tool_call(position, call, name));
            } else {
                // Preserve raw array slot alignment even when an entry omits `name`.
                target.push_pending_call(PendingToolCall {
                    call_id: None,
                    tool_name: None,
                    called_at,
                });
            }
        }
    }
}

/// Projects an Antigravity `MODEL/GENERIC` step as a heuristic `tool.output`
/// Item, pairing positionally against pending `PLANNER_RESPONSE.tool_calls`
/// when timestamps remain monotonic.
fn project_generic_tool_output(target: &mut impl StepTarget, step: &Step<'_>) {
    if target.needs_prefix_for_generic() {
        return;
    }
    let output_ts = timestamp(step.value);
    let paired = target
        .pop_pending_call()
        .filter(|pending| match (pending.called_at, output_ts) {
            (Some(called_at), Some(result_ts)) => {
                result_ts.saturating_add(MAX_PAIRING_CLOCK_SKEW_MS) >= called_at
            }
            _ => true,
        });
    let call_id = paired
        .as_ref()
        .and_then(|pending| pending.call_id.clone())
        .unwrap_or_default();
    let tool_name = paired
        .as_ref()
        .and_then(|pending| pending.tool_name.as_deref());
    let content = string(step.value, "content");
    let status = string(step.value, "status");
    let exit_code = if tool_name == Some("run_command") {
        content.and_then(parse_run_command_exit_code)
    } else {
        None
    };
    let nonzero_exit = if matches!(status, Some("ERROR" | "CANCELED" | "INVALID"))
        || exit_code.is_some_and(|code| code != 0)
    {
        Some(true)
    } else if exit_code == Some(0) && status == Some("DONE") {
        Some(false)
    } else {
        None
    };
    let truncated = content
        .is_some_and(|text| text.contains("The tool's output was truncated due to being too long."))
        .then_some(true);
    let output = step.blob("content").or_else(|| step.blob("error"));
    let mut item = step.item(
        semantic::TOOL_OUTPUT,
        basis::NO_MARKER,
        None,
        ItemDetail::ToolOutput {
            call_id,
            output,
            facts: ToolOutputFacts {
                exit_code,
                nonzero_exit,
                duration_ms: None,
                output_tokens: None,
                truncated,
            },
        },
    );
    item.searchable = false;
    target.push_item(item);
}

fn parse_run_command_exit_code(content: &str) -> Option<i64> {
    for line in content.lines().take(12) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Command exited with code ")
            && let Some(digits) = rest.strip_suffix('.')
            && let Ok(code) = digits.parse::<i64>()
        {
            return Some(code);
        }
    }
    None
}

struct Step<'a> {
    seq: u64,
    value: &'a Value,
    max_text_bytes: usize,
}

impl Step<'_> {
    fn blob(&self, key: &str) -> Option<BoundedText> {
        string(self.value, key).map(|text| BoundedText::bounded(text, self.max_text_bytes))
    }

    fn item(
        &self,
        role: &str,
        basis: &str,
        preview: Option<BoundedText>,
        detail: ItemDetail,
    ) -> ItemProjection {
        ItemProjection {
            seq: self.seq,
            record_seq: self.seq,
            secondary_seqs: Vec::new(),
            ts_ms: timestamp(self.value),
            semantic_role: role.to_owned(),
            basis: basis.to_owned(),
            preview,
            detail,
            linked_session_native_id: None,
            searchable: semantic::is_conversation(role),
        }
    }

    fn message(&self, role: &str, basis: &str) -> ItemProjection {
        let has_images = self
            .value
            .get("media")
            .and_then(Value::as_array)
            .is_some_and(|media| {
                media.iter().any(|entry| {
                    string(entry, "mime_type").is_some_and(|mime| mime.starts_with("image/"))
                })
            });
        self.item(
            role,
            basis,
            self.blob("content"),
            ItemDetail::Message { has_images },
        )
    }

    fn tool_call(&self, position: usize, call: &Value, name: &str) -> ItemProjection {
        let args = call.get("args").filter(|args| !args.is_null());
        let cmd = args
            .filter(|_| name == "run_command")
            .and_then(|args| string(args, "CommandLine"));
        self.item(
            semantic::AGENT_TOOL_CALL,
            basis::BLOCK_TYPE,
            None,
            ItemDetail::ToolCall {
                // Private storage key; the transcript does not expose a call id.
                call_id: format!("{}:{position}", self.seq),
                name: Some(name.to_owned()),
                cmd: cmd.map(str::to_owned),
                cmd_lang: cmd.map(|_| lang::SHELL),
                workdir: args
                    .filter(|_| name == "run_command")
                    .and_then(|args| string(args, "Cwd"))
                    .map(str::to_owned),
                args: args.and_then(|args| {
                    crate::adapters::projection::complete_arguments(
                        &args.to_string(),
                        self.max_text_bytes,
                    )
                }),
                syntax: None,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{AntigravityProjector, AntigravityTailProjector, LeadingUsage};
    use crate::domain::Usage;

    fn step(step_index: u64, source: &str, kind: &str, extra: &Value) -> Value {
        let mut obj = json!({
            "step_index": step_index,
            "source": source,
            "type": kind,
            "status": "DONE",
            "created_at": "2026-12-02T12:00:00Z"
        });
        obj.as_object_mut()
            .expect("step object")
            .extend(extra.as_object().expect("extra object").clone());
        obj
    }

    #[test]
    fn sums_planner_and_token_bearing_checkpoint_usage_per_loop() {
        let mut projector = AntigravityProjector::new("session-1".to_owned(), 4096);
        // Pre-loop planner response must not affect the first Loop.
        projector.push(
            0,
            &step(
                0,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m0", "input_tokens": 999, "cache_read_tokens": 111, "output_tokens": 50}),
            ),
        );
        projector.push(
            1,
            &step(
                1,
                "USER_EXPLICIT",
                "USER_INPUT",
                &json!({"content": "first"}),
            ),
        );
        projector.push(
            2,
            &step(
                2,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m1", "input_tokens": 100, "cache_read_tokens": 400, "output_tokens": 25}),
            ),
        );
        projector.push(
            3,
            &step(
                3,
                "SYSTEM",
                "CHECKPOINT",
                &json!({"input_tokens": 20, "cache_read_tokens": 300, "output_tokens": 10, "content": "summary"}),
            ),
        );
        projector.push(
            4,
            &step(
                4,
                "SYSTEM",
                "CHECKPOINT",
                &json!({"content": "token-free checkpoint"}),
            ),
        );
        projector.push(
            5,
            &step(
                5,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m1", "input_tokens": 50, "cache_read_tokens": 500, "output_tokens": 15}),
            ),
        );

        let session = projector.finish();
        assert_eq!(session.loops.len(), 1);
        assert_eq!(
            session.loops[0].usage,
            Some(Usage {
                input: (100 + 400) + (20 + 300) + (50 + 500),
                cached: Some(400 + 300 + 500),
                cache_write: None,
                output: 25 + 10 + 15,
                reasoning: None,
            })
        );
    }

    #[test]
    fn incomplete_model_step_nulls_loop_usage_and_resets_on_next_loop() {
        let mut projector = AntigravityProjector::new("session-1".to_owned(), 4096);
        projector.push(
            0,
            &step(
                0,
                "USER_EXPLICIT",
                "USER_INPUT",
                &json!({"content": "first"}),
            ),
        );
        projector.push(
            1,
            &step(
                1,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m1", "input_tokens": 10, "cache_read_tokens": 20, "output_tokens": 5}),
            ),
        );
        projector.push(
            2,
            &step(
                2,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m1", "input_tokens": 10, "output_tokens": 5}),
            ),
        );
        projector.push(
            3,
            &step(
                3,
                "USER_EXPLICIT",
                "USER_INPUT",
                &json!({"content": "second"}),
            ),
        );
        projector.push(
            4,
            &step(
                4,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m2", "input_tokens": 7, "cache_read_tokens": 0, "output_tokens": 3}),
            ),
        );

        let session = projector.finish();
        assert_eq!(session.loops.len(), 2);
        assert_eq!(session.loops[0].usage, None);
        assert_eq!(
            session.loops[1].usage,
            Some(Usage {
                input: 7,
                cached: Some(0),
                cache_write: None,
                output: 3,
                reasoning: None,
            })
        );
    }

    #[test]
    fn projects_generic_steps_as_heuristic_tool_outputs_with_raw_slot_alignment() {
        let mut projector = AntigravityProjector::new("session-1".to_owned(), 4096);
        projector.push(
            0,
            &step(0, "USER_EXPLICIT", "USER_INPUT", &json!({"content": "run"})),
        );
        projector.push(
            1,
            &step(
                1,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({
                    "tool_calls": [
                        {"args": {"ignored": true}},
                        {"name": "run_command", "args": {"CommandLine": "echo hi"}}
                    ]
                }),
            ),
        );
        projector.push(
            2,
            &step(
                2,
                "MODEL",
                "GENERIC",
                &json!({"content": "result for unnamed slot 0"}),
            ),
        );
        projector.push(
            3,
            &step(
                3,
                "MODEL",
                "GENERIC",
                &json!({
                    "content": "Created At: 2026-12-02T12:00:00Z\nCommand exited with code 0.\n\nCommand output:\nhi"
                }),
            ),
        );
        projector.push(
            4,
            &step(
                4,
                "MODEL",
                "GENERIC",
                &json!({"status": "RUNNING", "content": "background task update"}),
            ),
        );

        assert!(!projector.can_skip_prefix_record(b"{\"type\":\"GENERIC\"}"));
        let session = projector.finish();
        let items = &session.loops[0].items;
        // 0: human.request, 1: tool_call(slot 1), 2: tool.output(slot 0, unpaired),
        // 3: tool.output(slot 1, paired), 4: tool.output(extra, unpaired RUNNING)
        assert_eq!(items.len(), 5);
        assert!(matches!(
            &items[2].detail,
            crate::adapters::projection::ItemDetail::ToolOutput { call_id, .. } if call_id.is_empty()
        ));
        assert!(matches!(
            &items[3].detail,
            crate::adapters::projection::ItemDetail::ToolOutput { call_id, facts, .. }
                if call_id == "1:1" && facts.exit_code == Some(0) && facts.nonzero_exit == Some(false)
        ));
        assert!(matches!(
            &items[4].detail,
            crate::adapters::projection::ItemDetail::ToolOutput { call_id, facts, .. }
                if call_id.is_empty() && facts.nonzero_exit.is_none()
        ));
    }

    #[test]
    fn tail_projector_requests_prefix_replay_for_leading_generic() {
        let mut tail = AntigravityTailProjector::new(4096);
        tail.push(
            5,
            &step(
                5,
                "MODEL",
                "GENERIC",
                &json!({"content": "mid-turn output"}),
            ),
        );
        assert!(tail.finish().requires_prefix_replay);
    }

    #[test]
    fn tail_projector_tracks_leading_and_new_loop_usage_independently() {
        let mut tail = AntigravityTailProjector::new(4096);
        tail.push(
            10,
            &step(
                10,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m1", "input_tokens": 10, "cache_read_tokens": 90, "output_tokens": 4}),
            ),
        );
        tail.push(
            11,
            &step(
                11,
                "SYSTEM",
                "CHECKPOINT",
                &json!({"input_tokens": 5, "cache_read_tokens": 100, "output_tokens": 2}),
            ),
        );
        tail.push(
            12,
            &step(
                12,
                "USER_EXPLICIT",
                "USER_INPUT",
                &json!({"content": "next"}),
            ),
        );
        tail.push(
            13,
            &step(
                13,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m2", "input_tokens": 3, "cache_read_tokens": 12, "output_tokens": 1}),
            ),
        );
        let delta = tail.finish();
        assert_eq!(
            delta.leading_usage,
            LeadingUsage::Add(Usage {
                input: 205,
                cached: Some(190),
                cache_write: None,
                output: 6,
                reasoning: None,
            })
        );
        assert_eq!(delta.new_loops.len(), 1);
        assert_eq!(
            delta.new_loops[0].usage,
            Some(Usage {
                input: 15,
                cached: Some(12),
                cache_write: None,
                output: 1,
                reasoning: None,
            })
        );

        let mut incomplete_tail = AntigravityTailProjector::new(4096);
        incomplete_tail.push(
            20,
            &step(
                20,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({"model": "m1", "input_tokens": 10, "cache_read_tokens": 5, "output_tokens": 1}),
            ),
        );
        incomplete_tail.push(
            21,
            &step(21, "MODEL", "PLANNER_RESPONSE", &json!({"model": "m1"})),
        );
        assert_eq!(
            incomplete_tail.finish().leading_usage,
            LeadingUsage::Incomplete
        );
    }

    #[test]
    fn projects_system_message_loops_started_at_delegation_checkpoint_and_final_answer() {
        let mut projector =
            AntigravityProjector::new("11111111-1111-1111-1111-111111111111".to_owned(), 4096);
        projector.push(
            0,
            &step(
                0,
                "SYSTEM",
                "SYSTEM_MESSAGE",
                &json!({
                    "content": "[Message] sender=22222222-2222-2222-2222-222222222222 content=audit this"
                }),
            ),
        );
        projector.push(
            1,
            &step(
                1,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({
                    "model": "gemini-4-neon-high",
                    "input_tokens": 100,
                    "cache_read_tokens": 200,
                    "output_tokens": 30,
                    "content": "all done"
                }),
            ),
        );
        projector.push(
            2,
            &step(
                2,
                "SYSTEM",
                "CHECKPOINT",
                &json!({"content": "# Resuming from a compaction\nsummary"}),
            ),
        );
        projector.push(
            3,
            &step(
                3,
                "SYSTEM_SDK",
                "SYSTEM_MESSAGE",
                &json!({"content": "AgentNet batch 0002"}),
            ),
        );
        projector.push(
            4,
            &step(
                4,
                "MODEL",
                "PLANNER_RESPONSE",
                &json!({
                    "model": "gemini-4-neon-high",
                    "status": "ERROR",
                    "error": "provider timeout",
                    "input_tokens": 10,
                    "cache_read_tokens": 0,
                    "output_tokens": 0
                }),
            ),
        );

        let session = projector.finish();
        assert!(session.started_at.is_some());
        assert_eq!(
            session.delegated_from_native_id.as_deref(),
            Some("22222222-2222-2222-2222-222222222222")
        );
        assert_eq!(session.delegated_from_record_seq, Some(0));
        assert_eq!(session.loops.len(), 2);
        assert_eq!(
            session.loops[0].model.as_ref().map(|m| m.id.as_str()),
            Some("gemini-4-neon-high")
        );
        assert!(session.loops[0].usage.is_some());
        let roles0: Vec<&str> = session.loops[0]
            .items
            .iter()
            .map(|item| item.semantic_role.as_str())
            .collect();
        assert_eq!(
            roles0,
            [
                "runtime.notice",
                "agent.final_answer",
                "runtime.compaction_summary"
            ]
        );
        let roles1: Vec<&str> = session.loops[1]
            .items
            .iter()
            .map(|item| item.semantic_role.as_str())
            .collect();
        assert_eq!(roles1, ["runtime.notice", "runtime.notice"]);
    }
}
