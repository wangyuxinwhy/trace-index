//! Local Antigravity CLI conversation transcript projection.

use std::path::Path;

use serde_json::Value;

use crate::adapters::projection::{
    self, BoundedText, ItemDetail, ItemProjection, LoopProjection, RecordFacts, SessionProjection,
    native_type,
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
        .is_some_and(is_uuid)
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

fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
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

#[derive(Debug)]
pub(crate) struct AntigravityProjector {
    session: SessionProjection,
    max_text_bytes: usize,
    /// The active Loop observed a model step whose accounting was absent, so
    /// its total is unknown rather than the sum of the remaining steps.
    usage_incomplete: bool,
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
}

/// Tail-only Antigravity projector for append-only updates.
///
/// Antigravity projection is strictly append-only (no cross-Loop mutations, no
/// `call_id` pairing, and no dual-track UI pairing), so projecting only newly
/// appended Records produces a delta that commits bit-identically to a full
/// prefix replay.
#[derive(Debug)]
pub(crate) struct AntigravityTailProjector {
    delta: AntigravityTailDelta,
    max_text_bytes: usize,
    usage_incomplete: bool,
}

trait StepTarget {
    fn open_loop(&mut self, projected_loop: LoopProjection);
    fn set_active_loop_model(&mut self, model: Model);
    fn push_item(&mut self, item: ItemProjection);
    /// `None` reports a model step whose accounting is absent.
    fn account(&mut self, sample: Option<Usage>);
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
}

impl StepTarget for AntigravityTailProjector {
    fn open_loop(&mut self, projected_loop: LoopProjection) {
        self.delta.new_loops.push(projected_loop);
        self.usage_incomplete = false;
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
}

impl AntigravityTailProjector {
    pub(crate) fn new(max_text_bytes: usize) -> Self {
        Self {
            delta: AntigravityTailDelta::default(),
            max_text_bytes,
            usage_incomplete: false,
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
        }
    }

    pub(crate) fn finish(self) -> SessionProjection {
        self.session
    }

    /// Returns true when an already-indexed prefix line provably cannot affect
    /// Antigravity projection, avoiding full JSON DOM allocation on ignored
    /// `GENERIC` steps during incremental append scans.
    ///
    /// `CHECKPOINT` steps are intentionally not skipped because they may carry
    /// model token accounting that contributes to the active Loop's `usage`.
    pub(crate) fn can_skip_prefix_record(&self, bytes: &[u8]) -> bool {
        if !self.session.identity_confirmed {
            return false;
        }
        // Antigravity writes top-level metadata (`step_index`, `source`,
        // `type`, `status`, `created_at`) before any free-text payload keys.
        // Inspect only the metadata prefix before the first payload key so we
        // never scan multi-kilobyte `content` or `thinking` strings and cannot
        // match text inside a payload value.
        let head = &bytes[..bytes.len().min(256)];
        let meta_end = earliest_subslice(
            head,
            &[
                b"\"content\"",
                b"\"thinking\"",
                b"\"tool_calls\"",
                b"\"error\"",
                b"\"media\"",
            ],
        )
        .unwrap_or(head.len());
        let meta = &head[..meta_end];
        !contains_subslice(meta, b"\\u")
            && (contains_subslice(meta, b"\"type\":\"GENERIC\"")
                || contains_subslice(meta, b"\"type\": \"GENERIC\""))
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        if !is_step(value) {
            return;
        }
        if !self.session.identity_confirmed {
            self.session.identity_confirmed = true;
            self.session.start_seq = seq;
        }
        let max_text_bytes = self.max_text_bytes;
        project_step(self, seq, value, max_text_bytes);
    }
}

fn project_step(target: &mut impl StepTarget, seq: u64, value: &Value, max_text_bytes: usize) {
    let step = Step {
        seq,
        value,
        max_text_bytes,
    };
    match (string(value, "source"), string(value, "type")) {
        (Some("USER_EXPLICIT"), Some("USER_INPUT")) => {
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
        (Some("SYSTEM" | "SYSTEM_SDK"), Some("SYSTEM_MESSAGE"))
            if string(value, "content").is_some() =>
        {
            target.push_item(step.message(semantic::RUNTIME_UNKNOWN, basis::NATIVE_SUBTYPE));
        }
        (Some("SYSTEM"), Some("ERROR_MESSAGE")) => {
            let mut item = step.message(semantic::RUNTIME_NOTICE, basis::NATIVE_SUBTYPE);
            if item.preview.is_none() {
                item.preview = step.blob("error");
            }
            target.push_item(item);
        }
        // Compaction checkpoints remain physical Records (no Item), but when
        // they report model token counts those tokens belong to the active Loop.
        (Some("SYSTEM"), Some("CHECKPOINT")) if has_any_usage_field(value) => {
            target.account(step_usage(value));
        }
        // Generic display rows and token-free checkpoints have no reliable call
        // identity or explicit readable-summary contract in this Source.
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
    if string(step.value, "content").is_some() {
        target
            .push_item(step.message(semantic::AGENT_COMMENTARY, basis::PHASE_FALLBACK_COMMENTARY));
    }
    if let Some(calls) = step.value.get("tool_calls").and_then(Value::as_array) {
        for (position, call) in calls.iter().enumerate() {
            if let Some(name) = string(call, "name") {
                target.push_item(step.tool_call(position, call, name));
            }
        }
    }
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
            ui_seq: None,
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

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn earliest_subslice(haystack: &[u8], needles: &[&[u8]]) -> Option<usize> {
    needles
        .iter()
        .filter_map(|needle| {
            haystack
                .windows(needle.len())
                .position(|window| window == *needle)
        })
        .min()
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
    fn prefix_skip_skips_generic_but_never_skips_checkpoint() {
        let mut projector = AntigravityProjector::new("session-1".to_owned(), 4096);
        projector.push(
            0,
            &step(0, "USER_EXPLICIT", "USER_INPUT", &json!({"content": "hi"})),
        );
        let generic = br#"{"step_index":1,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-02T12:00:01Z","content":"ok"}"#;
        let checkpoint = br#"{"step_index":2,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-02T12:00:02Z","input_tokens":10,"cache_read_tokens":20,"output_tokens":5}"#;
        assert!(projector.can_skip_prefix_record(generic));
        assert!(!projector.can_skip_prefix_record(checkpoint));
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
}
