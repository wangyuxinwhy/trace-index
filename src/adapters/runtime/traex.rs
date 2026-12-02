//! `TraeX` trace adapter.
//!
//! `TraeX` persists the Codex rollout protocol plus `history_mutation` records.
//! The Codex projector remains the single implementation of the shared wire
//! contract; this wrapper translates TraeX-only mutations into that contract.

use std::path::Path;

use serde_json::{Value, json};

use super::codex::CodexProjector;
use crate::adapters::projection::{RecordFacts, SessionProjection};

pub(crate) fn is_trace_path(path: &Path) -> bool {
    let rendered = path.to_string_lossy().replace('\\', "/");
    rendered.contains("/.trae/cli/sessions/") || rendered.contains("/.trae/cli/archived_sessions/")
}

pub(crate) fn is_header(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("session_meta")
        && value
            .pointer("/payload/model_provider")
            .and_then(Value::as_str)
            .is_some_and(|provider| provider.eq_ignore_ascii_case("trae"))
}

pub(crate) fn record_facts(value: &Value) -> RecordFacts {
    super::codex::record_facts(value)
}

#[derive(Debug)]
pub(crate) struct TraexProjector {
    inner: CodexProjector,
}

impl TraexProjector {
    pub(crate) fn new(max_text_bytes: usize) -> Self {
        Self {
            inner: CodexProjector::new(max_text_bytes),
        }
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        if value.get("type").and_then(Value::as_str) != Some("history_mutation") {
            self.inner.push(seq, value);
            return;
        }
        let Some(payload) = value.get("payload") else {
            return;
        };
        if payload.get("operation").and_then(Value::as_str) != Some("append") {
            // `replace` repeats the authoritative history. Replaying it would
            // duplicate every Item already projected from earlier records.
            return;
        }
        let timestamp = value.get("timestamp").cloned().unwrap_or(Value::Null);
        for item in payload
            .get("items")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let synthetic = json!({
                "timestamp": timestamp,
                "type": "response_item",
                "payload": item,
            });
            self.inner.push(seq, &synthetic);
        }

        // Newer TraeX versions persist the visible request in
        // `display_completions` rather than an `event_msg/user_message` twin.
        for completion in payload
            .get("display_completions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let kind = completion.get("type").and_then(Value::as_str);
            let text = completion
                .get("text")
                .or_else(|| completion.get("content"))
                .and_then(Value::as_str);
            if kind == Some("UserMessage")
                && let Some(text) = text
            {
                let synthetic = json!({
                    "timestamp": timestamp,
                    "type": "event_msg",
                    "payload": {"type": "user_message", "message": text},
                });
                self.inner.push(seq, &synthetic);
            }
        }
    }

    pub(crate) fn can_skip_prefix_record(&self, bytes: &[u8]) -> bool {
        self.inner.can_skip_prefix_record(bytes)
    }

    pub(crate) fn drain_completed(&mut self) -> Vec<SessionProjection> {
        self.inner.drain_completed()
    }

    pub(crate) fn finish(self) -> Vec<SessionProjection> {
        self.inner.finish()
    }
}
