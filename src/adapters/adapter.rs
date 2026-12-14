//! Detects the source runtime and dispatches records to its projector.

use std::path::Path;

use anyhow::{Result, bail};
use serde_json::Value;

use super::projection::{RecordFacts, SessionProjection};
use super::runtime::antigravity::{self, AntigravityProjector};
use super::runtime::canonical::{self, CanonicalProjector};
use super::runtime::claude::ClaudeProjector;
use super::runtime::codex::CodexProjector;
use super::runtime::dsh::{self, DshProjector};
use super::runtime::kimi::{self, KimiProjector};
use super::runtime::pi::{self, PiProjector};
use super::runtime::traex::{self, TraexProjector};
use super::runtime::workbuddy::{self, WorkbuddyProjector};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdapterKind {
    Codex,
    Pi,
    Claude,
    Antigravity,
    Dsh,
    Traex,
    Workbuddy,
    Kimi,
    Canonical,
}

/// Validates a Runtime slug stored in `sessions.runtime` and session metadata.
///
/// Built-in Runtimes and custom Runtimes declared via `trace-index/v1`
/// canonical traces share this rule: 1–64 ASCII bytes, starting with a
/// lowercase letter, followed by lowercase letters, digits, `-`, or `_`,
/// excluding the reserved interchange Adapter name `canonical`.
pub(crate) fn is_valid_runtime_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    name != "canonical"
        && (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_')
}

impl AdapterKind {
    /// Bump when detection rules change so persisted Sources are re-detected
    /// before the size/mtime fast path can reuse their Runtime classification.
    pub(crate) const DETECTION_REVISION: u32 = 2;

    /// Per-Runtime projection revision. Bump for one Runtime when its domain
    /// projection semantics expand so existing Sources of that Runtime
    /// re-project automatically on the next sync without rescanning unrelated
    /// Runtimes.
    pub(crate) const fn projection_revision(self) -> u32 {
        match self {
            Self::Antigravity | Self::Pi => 3,
            Self::Codex | Self::Claude => 2,
            Self::Dsh | Self::Traex | Self::Workbuddy | Self::Kimi | Self::Canonical => 1,
        }
    }

    pub(crate) fn projection_revision_for_name(name: &str) -> u32 {
        match name {
            "antigravity" => Self::Antigravity.projection_revision(),
            "codex" => Self::Codex.projection_revision(),
            "pi" => Self::Pi.projection_revision(),
            "claude" => Self::Claude.projection_revision(),
            _ => 1,
        }
    }

    /// Built-in native Runtime names advertised in `schema capabilities`.
    pub(crate) const ALL_NAMES: &[&str] = &[
        "codex",
        "claude",
        "pi",
        "antigravity",
        "dsh",
        "traex",
        "workbuddy",
        "kimi",
    ];

    /// Every compiled Adapter key stored in `trace_sources.adapter`.
    pub(crate) const ALL_ADAPTERS: &[&str] = &[
        "codex",
        "claude",
        "pi",
        "antigravity",
        "dsh",
        "traex",
        "workbuddy",
        "kimi",
        "canonical",
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Claude => "claude",
            Self::Antigravity => "antigravity",
            Self::Dsh => "dsh",
            Self::Traex => "traex",
            Self::Workbuddy => "workbuddy",
            Self::Kimi => "kimi",
            Self::Canonical => "canonical",
        }
    }
}

#[cfg(test)]
pub(crate) fn detect(bytes: &[u8]) -> Result<AdapterKind> {
    detect_at(bytes, None)
}

pub(crate) fn detect_at(bytes: &[u8], path: Option<&Path>) -> Result<AdapterKind> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
        anyhow::anyhow!("cannot detect trace adapter from malformed JSON: {error}")
    })?;
    let record_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    if let Some(locator) = path.and_then(kimi::transcript) {
        if locator.recognizes(&value) {
            return Ok(AdapterKind::Kimi);
        }
        bail!("unsupported Kimi transcript opening record");
    }
    if path.and_then(antigravity::transcript).is_some() {
        if antigravity::is_step(&value) {
            return Ok(AdapterKind::Antigravity);
        }
        bail!("unsupported Antigravity trace: the first record is not a transcript step");
    }
    if canonical::is_header(&value) {
        return Ok(AdapterKind::Canonical);
    }
    if dsh::is_header(&value) {
        return Ok(AdapterKind::Dsh);
    }
    if traex::is_header(&value) || path.is_some_and(traex::is_trace_path) {
        return Ok(AdapterKind::Traex);
    }
    if record_type == "session"
        && value.get("createdAt").is_none()
        && value.get("id").and_then(Value::as_str).is_some()
        && value.get("cwd").and_then(Value::as_str).is_some()
    {
        return Ok(AdapterKind::Pi);
    }
    if record_type == "message"
        && value.get("id").and_then(Value::as_str).is_some()
        && value.get("message").and_then(Value::as_object).is_some()
    {
        return Ok(AdapterKind::Pi);
    }
    // Claude Code stamps the session on nearly every record, including the
    // control-plane ones a file can open with. Subagent launch and fork
    // context records name the agent instead.
    if workbuddy::is_record(&value)
        || (path.is_some_and(workbuddy::is_trace_path)
            && value.get("sessionId").and_then(Value::as_str).is_some())
    {
        return Ok(AdapterKind::Workbuddy);
    }
    if value.get("sessionId").and_then(Value::as_str).is_some() {
        return Ok(AdapterKind::Claude);
    }
    if (matches!(record_type, "started" | "result")
        && value.get("agentId").and_then(Value::as_str).is_some())
        || super::runtime::claude::fork_context_identity(&value).is_some()
    {
        return Ok(AdapterKind::Claude);
    }
    if matches!(
        record_type,
        "session_meta"
            | "turn_context"
            | "response_item"
            | "event_msg"
            | "world_state"
            | "compacted"
    ) {
        return Ok(AdapterKind::Codex);
    }
    bail!("unsupported trace format: first record type is {record_type:?}")
}

pub(crate) fn record_facts(adapter: AdapterKind, value: &Value) -> RecordFacts {
    match adapter {
        AdapterKind::Codex => super::runtime::codex::record_facts(value),
        AdapterKind::Pi => super::runtime::pi::record_facts(value),
        AdapterKind::Dsh => dsh::record_facts(value),
        AdapterKind::Claude => super::runtime::claude::record_facts(value),
        AdapterKind::Antigravity => antigravity::record_facts(value),
        AdapterKind::Traex => traex::record_facts(value),
        AdapterKind::Workbuddy => workbuddy::record_facts(value),
        AdapterKind::Kimi => kimi::record_facts(value),
        AdapterKind::Canonical => canonical::record_facts(value),
    }
}

/// Runtime-specific stateful projector.
///
/// Projection is per-source rather than per-record: turn membership,
/// dual-track pairing and call/output correlation all need context a single
/// line does not carry.
#[derive(Debug)]
pub(crate) enum Projector {
    // Boxed: a projector holds a whole in-flight session, and the two runtimes
    // carry very different amounts of state.
    Codex(Box<CodexProjector>),
    Pi(Box<PiProjector>),
    Dsh(Box<DshProjector>),
    Claude(Box<ClaudeProjector>),
    Antigravity(Box<AntigravityProjector>),
    Traex(Box<TraexProjector>),
    Workbuddy(Box<WorkbuddyProjector>),
    Kimi(Box<KimiProjector>),
    Canonical(Box<CanonicalProjector>),
}

impl Projector {
    pub(crate) fn new(adapter: AdapterKind, max_text_bytes: usize, path: &Path) -> Result<Self> {
        Ok(match adapter {
            AdapterKind::Codex => Self::Codex(Box::new(CodexProjector::new(max_text_bytes))),
            AdapterKind::Pi => Self::Pi(Box::new(PiProjector::with_swarm_worker(
                max_text_bytes,
                pi::swarm_worker(path),
            ))),
            AdapterKind::Dsh => Self::Dsh(Box::new(DshProjector::new(max_text_bytes))),
            AdapterKind::Claude => Self::Claude(Box::new(ClaudeProjector::new(max_text_bytes))),
            AdapterKind::Antigravity => {
                let Some((id, _)) = antigravity::transcript(path) else {
                    bail!("Antigravity transcript locator has no conversation UUID");
                };
                Self::Antigravity(Box::new(AntigravityProjector::new(id, max_text_bytes)))
            }
            AdapterKind::Kimi => Self::Kimi(Box::new(KimiProjector::new(
                kimi::transcript(path).ok_or_else(|| anyhow::anyhow!("invalid Kimi locator"))?,
                max_text_bytes,
            ))),
            AdapterKind::Traex => Self::Traex(Box::new(TraexProjector::new(max_text_bytes))),
            AdapterKind::Workbuddy => {
                Self::Workbuddy(Box::new(WorkbuddyProjector::new(max_text_bytes)))
            }
            AdapterKind::Canonical => {
                Self::Canonical(Box::new(CanonicalProjector::new(max_text_bytes)))
            }
        })
    }

    pub(crate) fn push(&mut self, seq: u64, value: &Value) {
        match self {
            Self::Codex(projector) => projector.push(seq, value),
            Self::Pi(projector) => projector.push(seq, value),
            Self::Dsh(projector) => projector.push(seq, value),
            Self::Claude(projector) => projector.push(seq, value),
            Self::Antigravity(projector) => projector.push(seq, value),
            Self::Traex(projector) => projector.push(seq, value),
            Self::Workbuddy(projector) => projector.push(seq, value),
            Self::Kimi(projector) => projector.push(seq, value),
            Self::Canonical(projector) => projector.push(seq, value),
        }
    }

    /// Returns true when an already-persisted prefix line provably has no
    /// effect on projection, avoiding full `serde_json::Value` DOM allocation
    /// on large ignored records during incremental appends.
    pub(crate) fn can_skip_prefix_record(&self, bytes: &[u8]) -> bool {
        match self {
            Self::Codex(projector) => projector.can_skip_prefix_record(bytes),
            Self::Antigravity(projector) => projector.can_skip_prefix_record(bytes),
            Self::Traex(projector) => projector.can_skip_prefix_record(bytes),
            Self::Pi(_)
            | Self::Claude(_)
            | Self::Dsh(_)
            | Self::Workbuddy(_)
            | Self::Kimi(_)
            | Self::Canonical(_) => false,
        }
    }

    /// Hands over sessions that are already closed, so a long source is not
    /// held in memory all at once.
    pub(crate) fn drain_completed(&mut self) -> Vec<SessionProjection> {
        match self {
            Self::Codex(projector) => projector.drain_completed(),
            Self::Pi(projector) => projector.drain_completed(),
            Self::Dsh(projector) => projector.drain_completed(),
            Self::Claude(projector) => projector.drain_completed(),
            Self::Antigravity(_) | Self::Kimi(_) => Vec::new(),
            Self::Traex(projector) => projector.drain_completed(),
            Self::Workbuddy(projector) => projector.drain_completed(),
            Self::Canonical(projector) => projector.drain_completed(),
        }
    }

    pub(crate) fn finish(self) -> Vec<SessionProjection> {
        match self {
            Self::Codex(projector) => projector.finish(),
            Self::Pi(projector) => projector.finish(),
            Self::Dsh(projector) => projector.finish(),
            Self::Claude(projector) => projector.finish(),
            Self::Antigravity(projector) => vec![projector.finish()],
            Self::Traex(projector) => projector.finish(),
            Self::Workbuddy(projector) => projector.finish(),
            Self::Kimi(projector) => vec![projector.finish()],
            Self::Canonical(projector) => projector.finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{AdapterKind, detect, record_facts};

    #[test]
    fn detects_codex_and_pi_headers() {
        assert_eq!(
            detect(br#"{"type":"session_meta","payload":{"id":"s"}}"#).unwrap(),
            AdapterKind::Codex
        );
        assert_eq!(
            detect(br#"{"type":"session","id":"s","cwd":"/tmp"}"#).unwrap(),
            AdapterKind::Pi
        );
        assert_eq!(
            detect(br#"{"type":"message","id":"e","message":{"role":"assistant"}}"#).unwrap(),
            AdapterKind::Pi
        );
    }

    #[test]
    fn detects_claude_from_any_opening_record() {
        // Claude Code files open with whatever the session wrote first, so
        // detection rests on the session stamp rather than a header record.
        for opening in [
            br#"{"type":"user","sessionId":"s","uuid":"u","message":{"role":"user"}}"#.as_slice(),
            br#"{"type":"mode","mode":"default","sessionId":"s"}"#.as_slice(),
            br#"{"type":"queue-operation","operation":"add","sessionId":"s"}"#.as_slice(),
            br#"{"type":"file-history-snapshot","sessionId":"s"}"#.as_slice(),
            br#"{"type":"custom-title","sessionId":"s","customTitle":"Session"}"#.as_slice(),
        ] {
            assert_eq!(detect(opening).unwrap(), AdapterKind::Claude);
        }
        // A subagent launch record names the agent instead of the session.
        assert_eq!(
            detect(br#"{"type":"started","key":"v2:a","agentId":"a1"}"#).unwrap(),
            AdapterKind::Claude
        );
    }

    #[test]
    fn detects_workbuddy_shapes_and_uses_native_paths_for_shared_bookkeeping() {
        for opening in [
            br#"{"type":"message","role":"user","sessionId":"s","content":[]}"#.as_slice(),
            br#"{"type":"function_call","sessionId":"s","name":"Bash"}"#.as_slice(),
            br#"{"type":"custom-title","sessionId":"s","title":"Session"}"#.as_slice(),
            br#"{"type":"ai-title","sessionId":"s","content":"Session"}"#.as_slice(),
            br#"{"type":"topic","sessionId":"s","text":"Session"}"#.as_slice(),
        ] {
            assert_eq!(detect(opening).unwrap(), AdapterKind::Workbuddy);
        }
        for root in [".workbuddy", ".workbuddy-ai", ".codebuddy"] {
            let path =
                std::path::PathBuf::from(format!("/home/user/{root}/projects/repo/session.jsonl"));
            for opening in [
                br#"{"type":"file-history-snapshot","sessionId":"s"}"#.as_slice(),
                br#"{"type":"custom-title","sessionId":"s"}"#.as_slice(),
                br#"{"type":"turn-metrics","sessionId":"s"}"#.as_slice(),
            ] {
                assert_eq!(
                    super::detect_at(opening, Some(&path)).unwrap(),
                    AdapterKind::Workbuddy
                );
            }
        }
    }

    #[test]
    fn shared_control_types_alone_do_not_identify_workbuddy() {
        for opening in [
            br#"{"type":"custom-title","sessionId":"s"}"#.as_slice(),
            br#"{"type":"ai-title","sessionId":"s","title":42}"#.as_slice(),
            br#"{"type":"topic","sessionId":"s","content":[]}"#.as_slice(),
            br#"{"type":"turn-metrics","sessionId":"s"}"#.as_slice(),
            br#"{"type":"custom-title","sessionId":"s","customTitle":"Claude title","title":"Ambiguous title"}"#.as_slice(),
        ] {
            assert_eq!(detect(opening).unwrap(), AdapterKind::Claude);
            assert_eq!(
                super::detect_at(
                    opening,
                    Some(std::path::Path::new("/home/user/.claude/projects/repo/session.jsonl"))
                )
                .unwrap(),
                AdapterKind::Claude
            );
        }
        assert!(detect(br#"{"type":"custom-title","title":"Session"}"#).is_err());
        assert_ne!(
            detect(br#"{"type":"custom-title","sessionId":"","title":"Session"}"#).unwrap(),
            AdapterKind::Workbuddy
        );
    }

    #[test]
    fn detects_claude_fork_headers_only_with_structured_identities() {
        assert_eq!(
            detect(br#"{"type":"fork-context-ref","agentId":"child","parentSessionId":"parent"}"#)
                .unwrap(),
            AdapterKind::Claude
        );
        for invalid in [
            br#"{"type":"fork-context-ref","agentId":"child"}"#.as_slice(),
            br#"{"type":"fork-context-ref","agentId":"","parentSessionId":"parent"}"#.as_slice(),
            br#"{"type":"fork-context-ref","agentId":"child","parentSessionId":42}"#.as_slice(),
            br#"{"type":"unknown","agentId":"child","parentSessionId":"parent"}"#.as_slice(),
        ] {
            assert!(detect(invalid).is_err());
        }
    }

    #[test]
    fn each_adapter_reads_its_native_type_refinement_from_its_own_field() {
        // The refinement is `payload.type` in Codex, `message.role` in Pi and
        // one of four fields in Claude Code. Identical strings across adapters
        // would therefore mean different things, which is why they are stored
        // joined and only ever compared alongside `source_adapter`.
        let cases = [
            (
                AdapterKind::Codex,
                json!({"type": "response_item", "payload": {"type": "message"}}),
                "response_item/message",
            ),
            (
                AdapterKind::Pi,
                json!({"type": "message", "message": {"role": "user"}}),
                "message/user",
            ),
            (
                AdapterKind::Claude,
                json!({"type": "system", "subtype": "local_command"}),
                "system/local_command",
            ),
            (
                AdapterKind::Claude,
                json!({"type": "attachment", "attachment": {"type": "file"}}),
                "attachment/file",
            ),
            (
                AdapterKind::Claude,
                json!({"type": "user", "message": {"content": [{"type": "tool_result"}]}}),
                "user/tool_result",
            ),
        ];
        for (adapter, value, expected) in cases {
            assert_eq!(record_facts(adapter, &value).native_type, expected);
        }

        // A record the runtime does not refine keeps the bare type, so a
        // prefix comparison covers both shapes of the same kind.
        assert_eq!(
            record_facts(AdapterKind::Codex, &json!({"type": "turn_context"})).native_type,
            "turn_context"
        );
    }
}
