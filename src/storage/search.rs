//! Deterministic, zero-`unsafe` pre-tokenization for mixed CJK, English, and
//! source-code full-text search over `SQLite` FTS5 `unicode61`.
//!
//! `item_search` (Format 5+) and `tool_call_search` (Format 6+) use `SQLite`'s
//! built-in `unicode61` tokenizer with `tokenchars '_'` and `detail = 'full'`.
//! Pre-tokenizing in Rust at write time and applying the matching transformation
//! in the `search_query()` SQL helper provides 2-character CJK recall, adjacent
//! CJK phrase matching, code identifier splitting (`camelCase`, `PascalCase`,
//! `snake_case`, underscore segments), prefix queries (`foo*`), multi-word
//! queries, and native `bm25()` ranking without C FTS5 extensions or `unsafe`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;

/// Maximum UTF-8 bytes retained from a single tool-call argument string leaf or
/// shell command before truncating cleanly on a UTF-8 and token boundary.
///
/// Derived from multi-runtime corpus percentiles (810k tool calls): p75 is
/// 551-588 B and p90 is 1,352-1,505 B. Keeping leaves `<= 1,024` B in full
/// preserves ~85% of leaves (file paths, globs, patterns, symbols, typical
/// commands) intact while bounding heavy-tailed file writes and heredocs.
pub(crate) const MAX_TOOL_CALL_LEAF_BYTES: usize = 1_024;

/// Maximum emitted pre-tokenized UTF-8 bytes indexed per tool-call Item in
/// `tool_call_search`, cut cleanly on a whitespace token boundary.
///
/// Measured on emitted token bytes (after identifier splitting and CJK bigram
/// expansion, typically 1.5-2x raw length): 4,096 B covers ~95% of multi-leaf
/// tool calls while strictly bounding worst-case per-item FTS5 postings.
pub(crate) const MAX_TOOL_CALL_TOKEN_BYTES: usize = 4_096;

/// Parsed search clause shared by `search_query()` FTS expression building and
/// `search_snippet()` match windowing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum QueryClause {
    /// Lowercased word or identifier token of length >= 2.
    Word(String),
    /// Lowercased ASCII identifier prefix of length >= 4 (from trailing `*`).
    Prefix(String),
    /// Contiguous CJK character sequence of length >= 2.
    CjkPhrase(String),
}

/// Produces space-separated normalized tokens for `item_search` (Format 5+).
///
/// - Contiguous CJK runs of length >= 2 emit overlapping 2-grams in source
///   order so FTS5 `detail='full'` preserves exact character adjacency for 3+
///   character CJK phrase queries.
/// - ASCII/code identifier runs (`[A-Za-z0-9_]+`) emit their lowercased full
///   form (preserving `_`) plus distinct split sub-tokens (`snake_case`,
///   `camelCase`, `PascalCase`, and letter/digit transitions) of length >= 2.
/// - Other non-ASCII alphabetic runs (e.g. accented Latin, Cyrillic) emit their
///   lowercased form of length >= 2 so non-CJK natural language remains searchable.
pub(crate) fn tokenize_for_term_index(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();

    while let Some(&(start, ch)) = chars.peek() {
        if is_cjk(ch) {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if is_cjk(next) {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            emit_cjk_run(&text[start..end], &mut out);
        } else if is_ascii_ident(ch) {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if is_ascii_ident(next) {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            emit_ascii_ident_run(&text[start..end], &mut out);
        } else if ch.is_alphabetic() {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if next.is_alphabetic() && !is_cjk(next) && !is_ascii_ident(next) {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let lower = text[start..end].to_lowercase();
            if lower.chars().count() >= 2 {
                push_token(&mut out, &lower);
            }
        } else {
            chars.next();
        }
    }

    out
}

/// Parses a user search string into deduplicated clauses matching
/// `search_query()` semantics.
pub(crate) fn parse_query_clauses(query: &str) -> Vec<QueryClause> {
    let mut clauses = Vec::new();
    let mut seen = HashSet::new();

    for chunk in query.split_whitespace() {
        collect_chunk_clauses(chunk, &mut clauses, &mut seen);
    }

    clauses
}

/// Converts a user search string into an FTS5 `MATCH` expression for
/// `item_search` (Format 5+, or legacy Format 4 `item_search_terms`).
///
/// Whitespace-separated chunks and punctuation-delimited code segments are
/// joined with `AND` so identifier sub-tokens never break phrase adjacency.
/// Within a chunk, a contiguous CJK run of length >= 3 becomes an adjacent
/// bigram phrase (so `"智能体"` becomes `"智能 能体"` with exact adjacency).
pub(crate) fn make_term_search_query(query: &str) -> std::result::Result<String, &'static str> {
    let parsed = parse_query_clauses(query);
    if parsed.is_empty() {
        return Err(
            "search_query requires at least one 2+ character word, identifier, prefix (4+ chars with trailing '*'), or CJK term; \
             pair short, punctuation-only, or punctuation-split literals (e.g. '1.0.0') with a 2+ char term via search-items -p query='<word>' -p contains='<literal>', or narrow structurally and scan blobs with instr()",
        );
    }

    let clauses: Vec<String> = parsed
        .into_iter()
        .map(|clause| match clause {
            QueryClause::Word(word) => quote_fts_phrase(&word),
            QueryClause::Prefix(prefix) => format!("{}*", quote_fts_phrase(&prefix)),
            QueryClause::CjkPhrase(raw) => format_cjk_fts_phrase(&raw),
        })
        .collect();

    Ok(clauses.join(" AND "))
}

fn format_cjk_fts_phrase(raw: &str) -> String {
    let cjk_chars: Vec<char> = raw.chars().collect();
    if cjk_chars.len() == 2 {
        return quote_fts_phrase(raw);
    }
    let mut joined = String::new();
    for pair in cjk_chars.windows(2) {
        if !joined.is_empty() {
            joined.push(' ');
        }
        joined.push(pair[0]);
        joined.push(pair[1]);
    }
    quote_fts_phrase(&joined)
}

fn collect_chunk_clauses(
    chunk: &str,
    clauses: &mut Vec<QueryClause>,
    seen: &mut HashSet<QueryClause>,
) {
    let mut chars = chunk.char_indices().peekable();

    while let Some(&(start, ch)) = chars.peek() {
        if is_cjk(ch) {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if is_cjk(next) {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            if chunk[start..end].chars().count() < 2 {
                continue;
            }
            let clause = QueryClause::CjkPhrase(chunk[start..end].to_owned());
            if seen.insert(clause.clone()) {
                clauses.push(clause);
            }
        } else if is_ascii_ident(ch) {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if is_ascii_ident(next) {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let lower = chunk[start..end].to_ascii_lowercase();
            let wants_prefix = chars.peek().is_some_and(|&(_, next)| next == '*');
            if wants_prefix {
                chars.next();
            }
            let clause = if wants_prefix && lower.len() >= 4 {
                Some(QueryClause::Prefix(lower))
            } else if lower.len() >= 2 {
                Some(QueryClause::Word(lower))
            } else {
                None
            };
            if let Some(clause) = clause
                && seen.insert(clause.clone())
            {
                clauses.push(clause);
            }
        } else if ch.is_alphabetic() {
            let mut end = start + ch.len_utf8();
            chars.next();
            while let Some(&(idx, next)) = chars.peek() {
                if next.is_alphabetic() && !is_cjk(next) && !is_ascii_ident(next) {
                    end = idx + next.len_utf8();
                    chars.next();
                } else {
                    break;
                }
            }
            let lower = chunk[start..end].to_lowercase();
            if lower.chars().count() >= 2 {
                let clause = QueryClause::Word(lower);
                if seen.insert(clause.clone()) {
                    clauses.push(clause);
                }
            }
        } else {
            chars.next();
        }
    }
}

/// Visits every lowercased word/identifier token emitted by the term indexer
/// together with its half-open Unicode scalar span `(char_start, char_end)` in
/// the original `text`.
pub(super) fn for_each_word_token_span<F>(text: &str, mut visit: F)
where
    F: FnMut(&str, usize, usize),
{
    let mut iter = text.char_indices().enumerate().peekable();

    while let Some(&(char_start, (byte_start, ch))) = iter.peek() {
        if is_cjk(ch) {
            iter.next();
            while let Some(&(_, (_, next))) = iter.peek() {
                if is_cjk(next) {
                    iter.next();
                } else {
                    break;
                }
            }
        } else if is_ascii_ident(ch) {
            let mut byte_end = byte_start + ch.len_utf8();
            iter.next();
            while let Some(&(_, (idx, next))) = iter.peek() {
                if is_ascii_ident(next) {
                    byte_end = idx + next.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            visit_ascii_ident_spans(&text[byte_start..byte_end], char_start, &mut visit);
        } else if ch.is_alphabetic() {
            let mut byte_end = byte_start + ch.len_utf8();
            let mut char_end = char_start + 1;
            iter.next();
            while let Some(&(c_idx, (idx, next))) = iter.peek() {
                if next.is_alphabetic() && !is_cjk(next) && !is_ascii_ident(next) {
                    byte_end = idx + next.len_utf8();
                    char_end = c_idx + 1;
                    iter.next();
                } else {
                    break;
                }
            }
            let lower = text[byte_start..byte_end].to_lowercase();
            if lower.chars().count() >= 2 {
                visit(&lower, char_start, char_end);
            }
        } else {
            iter.next();
        }
    }
}

fn visit_ascii_ident_spans<F>(run: &str, run_char_start: usize, visit: &mut F)
where
    F: FnMut(&str, usize, usize),
{
    let lower = run.to_ascii_lowercase();
    if lower.len() >= 2 {
        visit(&lower, run_char_start, run_char_start + run.len());
    }
    let bytes = run.as_bytes();
    let mut seg_start = 0;
    while seg_start < bytes.len() {
        while seg_start < bytes.len() && bytes[seg_start] == b'_' {
            seg_start += 1;
        }
        if seg_start >= bytes.len() {
            break;
        }
        let mut seg_end = seg_start;
        while seg_end < bytes.len() && bytes[seg_end] != b'_' {
            seg_end += 1;
        }
        let segment = &run[seg_start..seg_end];
        if segment.len() >= 2 && (seg_start > 0 || seg_end < bytes.len()) {
            let seg_lower = segment.to_ascii_lowercase();
            visit(
                &seg_lower,
                run_char_start + seg_start,
                run_char_start + seg_end,
            );
        }
        for (sub_start, sub_end) in split_camel_and_digits_ranges(segment) {
            let sub_len = sub_end - sub_start;
            if sub_len >= 2 && !(sub_start == 0 && sub_end == segment.len()) {
                let sub_lower = segment[sub_start..sub_end].to_ascii_lowercase();
                visit(
                    &sub_lower,
                    run_char_start + seg_start + sub_start,
                    run_char_start + seg_start + sub_end,
                );
            }
        }
        seg_start = seg_end;
    }
}

fn emit_cjk_run(run: &str, out: &mut String) {
    let chars: Vec<char> = run.chars().collect();
    if chars.len() < 2 {
        return;
    }
    for pair in chars.windows(2) {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push(pair[0]);
        out.push(pair[1]);
    }
}

fn emit_ascii_ident_run(run: &str, out: &mut String) {
    let lower = run.to_ascii_lowercase();
    if lower.len() >= 2 {
        push_token(out, &lower);
    }

    let mut emitted_extras: HashSet<String> = HashSet::new();
    let mut sub_tokens: Vec<String> = Vec::new();
    for segment in run.split('_') {
        if segment.is_empty() {
            continue;
        }
        // Preserve each underscore-delimited segment verbatim (e.g. `pkg_CoreEngine_Worker`
        // emits `coreengine`, and `slot_7t_context` preserves `7t` before digit splitting).
        let seg_lower = segment.to_ascii_lowercase();
        if seg_lower.len() >= 2 && seg_lower != lower && emitted_extras.insert(seg_lower.clone()) {
            push_token(out, &seg_lower);
        }
        split_camel_and_digits(segment, &mut sub_tokens);
    }

    if sub_tokens.len() > 1 || (sub_tokens.len() == 1 && sub_tokens[0] != lower) {
        for token in sub_tokens {
            if token.len() >= 2 && token != lower && emitted_extras.insert(token.clone()) {
                push_token(out, &token);
            }
        }
    }
}

/// Splits an underscore-free ASCII segment on `camelCase`, `PascalCase`,
/// acronym boundaries (`HTTPServer` -> `http`, `server`), and digit transitions
/// (`v4alpha` -> `v`, `4`, `alpha`).
fn split_camel_and_digits(segment: &str, out: &mut Vec<String>) {
    for (start, end) in split_camel_and_digits_ranges(segment) {
        out.push(segment[start..end].to_ascii_lowercase());
    }
}

fn split_camel_and_digits_ranges(segment: &str) -> Vec<(usize, usize)> {
    let bytes = segment.as_bytes();
    let len = bytes.len();
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < len {
        let end = if bytes[start].is_ascii_digit() {
            let mut idx = start + 1;
            while idx < len && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            idx
        } else if bytes[start].is_ascii_uppercase() {
            let mut idx = start + 1;
            if idx < len && bytes[idx].is_ascii_uppercase() {
                while idx < len && bytes[idx].is_ascii_uppercase() {
                    idx += 1;
                }
                // `HTTPServer` -> split before `S` when followed by lowercase.
                if idx < len && bytes[idx].is_ascii_lowercase() && idx - start > 1 {
                    idx -= 1;
                }
            } else {
                while idx < len && bytes[idx].is_ascii_lowercase() {
                    idx += 1;
                }
            }
            idx
        } else {
            let mut idx = start + 1;
            while idx < len && bytes[idx].is_ascii_lowercase() {
                idx += 1;
            }
            idx
        };
        ranges.push((start, end));
        start = end;
    }
    ranges
}

/// Pure deterministic extractor producing bounded, pre-tokenized `input_text`
/// for `tool_call_search` strictly from stored `domain_items.semantic` JSON.
///
/// Operating strictly on the persisted Semantic JSON guarantees that an
/// in-place Format 5 -> 6 backfill matches a fresh Format 6 build bit-for-bit
/// and that every candidate hit remains exact-checkable against `items.semantic`.
///
/// Indexing rules:
/// - Indexes `agent.tool_call` and `agent.tool_call.shell` only (never
///   `tool.output`, `tool_name`, or JSON key names).
/// - For `agent.tool_call.shell`, indexes only the root shell command text
///   (`shell_fragments[0].text.value`), falling back to `arguments` string
///   leaves only when `shell_fragments` carries no command text (never both).
/// - For `agent.tool_call`, traverses JSON string leaves of `arguments`.
/// - Keeps leaves `<= MAX_TOOL_CALL_LEAF_BYTES` in full and truncates longer
///   leaves to their first `<= MAX_TOOL_CALL_LEAF_BYTES` bytes on a UTF-8 and
///   token boundary (so no partial trailing token can match prefix queries).
/// - Emits short leaves before truncated long leaves so paths/patterns are not
///   crowded out by large payloads, capping total emitted pre-tokenized bytes
///   at `MAX_TOOL_CALL_TOKEN_BYTES` on a whitespace token boundary.
pub(crate) fn extract_tool_call_search_text(semantic_json: &str) -> Option<String> {
    extract_tool_call_search_text_with_bounds(
        semantic_json,
        MAX_TOOL_CALL_LEAF_BYTES,
        MAX_TOOL_CALL_TOKEN_BYTES,
    )
}

#[derive(Deserialize)]
struct SemanticEnvelope<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(borrow)]
    value: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ToolCallInputs<'a> {
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ShellToolCallInputs<'a> {
    #[serde(default)]
    shell_fragments: Vec<ShellFragmentInput>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ShellFragmentInput {
    text: Option<ShellFragmentText>,
}

#[derive(Deserialize)]
struct ShellFragmentText {
    value: Option<String>,
}

struct BoundedLeaves {
    max_leaf_bytes: usize,
    short: Vec<String>,
    long: Vec<String>,
}

impl BoundedLeaves {
    fn new(max_leaf_bytes: usize) -> Self {
        Self {
            max_leaf_bytes,
            short: Vec::new(),
            long: Vec::new(),
        }
    }

    fn push_leaf(&mut self, leaf: &str) {
        if leaf.is_empty() {
            return;
        }
        if leaf.len() <= self.max_leaf_bytes {
            self.short.push(leaf.to_owned());
        } else {
            let truncated = truncate_leaf_on_token_boundary(leaf, self.max_leaf_bytes);
            if !truncated.is_empty() {
                self.long.push(truncated.to_owned());
            }
        }
    }
}

struct LeafCollectorSeed<'a> {
    leaves: &'a mut BoundedLeaves,
}

impl<'de> DeserializeSeed<'de> for LeafCollectorSeed<'_> {
    type Value = ();

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: de::Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for LeafCollectorSeed<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        self.leaves.push_leaf(value);
        Ok(())
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        self.leaves.push_leaf(&value);
        Ok(())
    }

    fn visit_bool<E>(self, _value: bool) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_i64<E>(self, _value: i64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_u64<E>(self, _value: u64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_f64<E>(self, _value: f64) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(())
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        while seq
            .next_element_seed(LeafCollectorSeed {
                leaves: self.leaves,
            })?
            .is_some()
        {}
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        while map.next_key::<IgnoredAny>()?.is_some() {
            map.next_value_seed(LeafCollectorSeed {
                leaves: self.leaves,
            })?;
        }
        Ok(())
    }
}

fn collect_json_string_leaves(raw_json: &str, leaves: &mut BoundedLeaves) {
    let mut deserializer = serde_json::Deserializer::from_str(raw_json);
    let _ = LeafCollectorSeed { leaves }.deserialize(&mut deserializer);
}

fn extract_tool_call_search_text_with_bounds(
    semantic_json: &str,
    max_leaf_bytes: usize,
    max_token_bytes: usize,
) -> Option<String> {
    if max_leaf_bytes == 0 || max_token_bytes == 0 {
        return None;
    }
    // Fast reject non-tool-call items (~70% of rows during migration) without
    // invoking serde unless Unicode escapes could obscure the role literal.
    if !semantic_json.contains("agent.tool_call") && !semantic_json.contains("\\u") {
        return None;
    }

    let envelope: SemanticEnvelope<'_> = serde_json::from_str(semantic_json).ok()?;
    let value_raw = envelope.value?.get();

    let mut leaves = BoundedLeaves::new(max_leaf_bytes);
    match envelope.role.as_ref() {
        "agent.tool_call.shell" => {
            let shell: ShellToolCallInputs<'_> = serde_json::from_str(value_raw).ok()?;
            let root_command = shell
                .shell_fragments
                .first()
                .and_then(|fragment| fragment.text.as_ref())
                .and_then(|text| text.value.as_deref())
                .filter(|value| !value.is_empty());
            if let Some(command) = root_command {
                leaves.push_leaf(command);
            } else if let Some(arguments) = shell.arguments {
                collect_json_string_leaves(arguments.get(), &mut leaves);
            }
        }
        "agent.tool_call" => {
            let call: ToolCallInputs<'_> = serde_json::from_str(value_raw).ok()?;
            if let Some(arguments) = call.arguments {
                collect_json_string_leaves(arguments.get(), &mut leaves);
            }
        }
        _ => return None,
    }

    if leaves.short.is_empty() && leaves.long.is_empty() {
        return None;
    }

    let mut out = String::new();
    for leaf in leaves.short.iter().chain(leaves.long.iter()) {
        let tokens = tokenize_for_term_index(leaf);
        if tokens.is_empty() {
            continue;
        }
        if append_tokens_bounded(&mut out, &tokens, max_token_bytes) {
            break;
        }
    }

    (!out.is_empty()).then_some(out)
}

/// Truncates `text` to at most `max_bytes` UTF-8 bytes without splitting a
/// multi-byte scalar or cutting through the middle of an ASCII identifier or
/// non-CJK alphabetic word token.
///
/// Because this uses the exact same character classes as
/// [`tokenize_for_term_index`], every emitted token from the truncated prefix
/// is guaranteed to be a complete token from the full leaf (never a synthetic
/// partial token that prefix queries could falsely match).
fn truncate_leaf_on_token_boundary(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    if cut == 0 {
        return "";
    }
    let prev_char = text[..cut].chars().next_back();
    let next_char = text[cut..].chars().next();
    match (prev_char, next_char) {
        (Some(prev), Some(next)) if is_ascii_ident(prev) && is_ascii_ident(next) => {
            while let Some(ch) = text[..cut].chars().next_back() {
                if is_ascii_ident(ch) {
                    cut -= ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        (Some(prev), Some(next)) if is_non_cjk_alpha(prev) && is_non_cjk_alpha(next) => {
            while let Some(ch) = text[..cut].chars().next_back() {
                if is_non_cjk_alpha(ch) {
                    cut -= ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        _ => {}
    }
    &text[..cut]
}

/// Appends space-separated tokens into `out` without exceeding `max_bytes`,
/// returning `true` when the cap stopped further emission.
fn append_tokens_bounded(out: &mut String, tokens: &str, max_bytes: usize) -> bool {
    for token in tokens.split(' ') {
        if token.is_empty() {
            continue;
        }
        let separator = usize::from(!out.is_empty());
        if out
            .len()
            .saturating_add(separator)
            .saturating_add(token.len())
            > max_bytes
        {
            return true;
        }
        if separator == 1 {
            out.push(' ');
        }
        out.push_str(token);
    }
    false
}

fn is_non_cjk_alpha(ch: char) -> bool {
    ch.is_alphabetic() && !is_cjk(ch) && !is_ascii_ident(ch)
}

fn push_token(out: &mut String, token: &str) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(token);
}

fn quote_fts_phrase(phrase: &str) -> String {
    format!("\"{}\"", phrase.replace('"', "\"\""))
}

const fn is_ascii_ident(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

const fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0x3040..=0x30FF
            | 0xAC00..=0xD7AF
    )
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_TOOL_CALL_LEAF_BYTES, MAX_TOOL_CALL_TOKEN_BYTES, extract_tool_call_search_text,
        extract_tool_call_search_text_with_bounds, make_term_search_query, tokenize_for_term_index,
        truncate_leaf_on_token_boundary,
    };

    #[test]
    fn tokenizes_cjk_bigrams_and_code_identifiers() {
        assert_eq!(tokenize_for_term_index("索引"), "索引");
        assert_eq!(tokenize_for_term_index("智能体使用"), "智能 能体 体使 使用");
        assert_eq!(
            tokenize_for_term_index("parseTimestampMs"),
            "parsetimestampms parse timestamp ms"
        );
        assert_eq!(
            tokenize_for_term_index("HTTPServer"),
            "httpserver http server"
        );
        assert_eq!(
            tokenize_for_term_index("items_role_occurred"),
            "items_role_occurred items role occurred"
        );
        assert_eq!(
            tokenize_for_term_index("SQLite 覆盖索引"),
            "sqlite sq lite 覆盖 盖索 索引"
        );
        assert_eq!(
            tokenize_for_term_index("pkg_CoreEngine_Worker slot_7t_context"),
            "pkg_coreengine_worker pkg coreengine worker core engine slot_7t_context slot 7t context"
        );
    }

    #[test]
    fn builds_phrase_aware_cjk_and_multiword_queries() {
        assert_eq!(
            make_term_search_query("索引").expect("2-char CJK"),
            "\"索引\""
        );
        assert_eq!(
            make_term_search_query("智能体").expect("3-char CJK phrase"),
            "\"智能 能体\""
        );
        assert_eq!(
            make_term_search_query("智能体使用").expect("5-char CJK phrase"),
            "\"智能 能体 体使 使用\""
        );
        assert_eq!(
            make_term_search_query("SQLite 索引").expect("mixed CJK+English"),
            "\"sqlite\" AND \"索引\""
        );
        assert_eq!(
            make_term_search_query("src/storage/schema_v5.rs").expect("path query"),
            "\"src\" AND \"storage\" AND \"schema_v5\" AND \"rs\""
        );
        assert_eq!(
            make_term_search_query("--max-output-bytes").expect("flag query"),
            "\"max\" AND \"output\" AND \"bytes\""
        );
        assert_eq!(
            make_term_search_query("occurred_at").expect("snake_case exact"),
            "\"occurred_at\""
        );
        assert_eq!(
            make_term_search_query("a1b2c3*").expect("prefix query"),
            "\"a1b2c3\"*"
        );
        assert!(make_term_search_query("   ->  ").is_err());
        assert!(make_term_search_query("索").is_err());
    }

    #[test]
    fn extracts_tool_call_arguments_excluding_keys_tool_name_and_non_tool_roles() {
        // Non-tool roles including tool.output are strictly excluded.
        for non_tool in [
            r#"{"role":"tool.output","value":{"call_item_id":1,"text":{"blob_id":2},"exit_code":0},"evidence_strength":"structural"}"#,
            r#"{"role":"human.request","value":{"text":{"blob_id":1},"has_images":false},"evidence_strength":"structural"}"#,
            r#"{"role":"agent.final_answer","value":{"text":{"blob_id":1},"has_images":false},"evidence_strength":"structural"}"#,
        ] {
            assert_eq!(extract_tool_call_search_text(non_tool), None);
        }

        // agent.tool_call indexes string leaves only, skipping JSON keys,
        // tool_name, working_directory, numbers, booleans, and nulls.
        let call = r#"{
            "role": "agent.tool_call",
            "value": {
                "tool_name": "secretToolNameOnly",
                "working_directory": "/ignored/workdir",
                "arguments": {
                    "ignored_key_name": "docs/SKILL.md",
                    "nested": [{"inner_key": "智能体使用"}, 42, true, null]
                }
            },
            "evidence_strength": "structural"
        }"#;
        let extracted = extract_tool_call_search_text(call).expect("extract tool call");
        assert!(extracted.contains("skill"), "{extracted}");
        assert!(extracted.contains("智能 能体 体使 使用"), "{extracted}");
        assert!(!extracted.contains("secrettoolnameonly"), "{extracted}");
        assert!(!extracted.contains("ignored_key_name"), "{extracted}");
        assert!(!extracted.contains("inner_key"), "{extracted}");
        assert!(!extracted.contains("workdir"), "{extracted}");

        // Scalar string arguments (e.g., Codex exec) are also indexed.
        let scalar = r#"{
            "role": "agent.tool_call",
            "value": {
                "tool_name": "exec",
                "arguments": "await tools.read_file({path: 'SKILL.md'})"
            },
            "evidence_strength": "structural"
        }"#;
        let scalar_extracted = extract_tool_call_search_text(scalar).expect("extract scalar args");
        assert!(scalar_extracted.contains("skill"), "{scalar_extracted}");
        assert!(!scalar_extracted.contains("exec"), "{scalar_extracted}");
    }

    #[test]
    fn extracts_shell_command_from_root_fragment_without_duplicating_arguments() {
        let shell = r#"{
            "role": "agent.tool_call.shell",
            "value": {
                "tool_name": "exec_command",
                "working_directory": "/repo/ignored_dir",
                "arguments": {
                    "cmd": "echo only_in_arguments_must_not_duplicate",
                    "description": "extra_arg_description_ignored_when_fragment_present"
                },
                "shell_fragments": [
                    {
                        "text": {"value": "rg --files docs/SKILL.md", "full_bytes": 24, "estimated_tokens": 6},
                        "completeness": "complete",
                        "statements": []
                    },
                    {
                        "text": {"value": "rg --files docs/SKILL.md", "full_bytes": 24, "estimated_tokens": 6},
                        "completeness": "complete",
                        "statements": []
                    }
                ]
            },
            "evidence_strength": "structural"
        }"#;
        let extracted = extract_tool_call_search_text(shell).expect("extract shell call");
        assert_eq!(extracted, "rg files docs skill md");
        assert!(!extracted.contains("exec_command"));
        assert!(!extracted.contains("only_in_arguments"));
        assert!(!extracted.contains("extra_arg_description"));

        // Fallback to arguments only when shell_fragments is absent/empty.
        let shell_fallback = r#"{
            "role": "agent.tool_call.shell",
            "value": {
                "tool_name": "bash",
                "arguments": {"command": "cat SKILL.md"},
                "shell_fragments": []
            },
            "evidence_strength": "structural"
        }"#;
        assert_eq!(
            extract_tool_call_search_text(shell_fallback).as_deref(),
            Some("cat skill md")
        );
    }

    #[test]
    fn emits_short_leaves_before_truncated_long_leaves_and_never_splits_tokens() {
        // Large `content` appears BEFORE short `file_path` in JSON key order;
        // short leaves must be emitted first so `file_path` is never crowded out.
        let long_content = format!("alpha beta {} tail_marker_past_limit", "word ".repeat(300));
        let call = serde_json::json!({
            "role": "agent.tool_call",
            "value": {
                "tool_name": "Write",
                "arguments": {
                    "content": long_content,
                    "file_path": "/workspace/skills/SKILL.md"
                }
            },
            "evidence_strength": "structural"
        })
        .to_string();

        let extracted = extract_tool_call_search_text_with_bounds(&call, 64, 96)
            .expect("extract bounded tool call");
        assert!(
            extracted.len() <= 96,
            "exceeded token cap: {}",
            extracted.len()
        );
        assert!(
            extracted.starts_with("workspace skills skill md"),
            "short file_path leaf must precede truncated content: {extracted}"
        );
        assert!(
            !extracted.contains("tail_marker_past_limit"),
            "content past leaf limit must not appear: {extracted}"
        );

        // Truncating mid-identifier never creates a partial token.
        let path = "src/storage/documentation_reference.rs";
        let cut = truncate_leaf_on_token_boundary(path, 20); // "src/storage/document"
        assert_eq!(cut, "src/storage/");
        assert_eq!(tokenize_for_term_index(cut), "src storage");

        // Truncating inside a multi-byte UTF-8 CJK character stays valid UTF-8
        // and emits only true bigrams from the original string.
        let cjk = "前置 智能体使用文档";
        for limit in 0..=cjk.len() {
            let cut = truncate_leaf_on_token_boundary(cjk, limit);
            assert!(cut.len() <= limit);
            let full_tokens: std::collections::HashSet<String> = tokenize_for_term_index(cjk)
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            for token in tokenize_for_term_index(cut).split_whitespace() {
                assert!(
                    full_tokens.contains(token),
                    "limit={limit} invented partial token {token:?} from {cut:?}"
                );
            }
        }

        // Same strict-subset invariant for mixed ASCII identifiers & accented text.
        let mixed = "foo/bar/CamelCaseIdentifier café_résumé_token tail";
        let full_tokens: std::collections::HashSet<String> = tokenize_for_term_index(mixed)
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        for limit in 0..=mixed.len() {
            let cut = truncate_leaf_on_token_boundary(mixed, limit);
            assert!(cut.len() <= limit);
            for token in tokenize_for_term_index(cut).split_whitespace() {
                assert!(
                    full_tokens.contains(token),
                    "limit={limit} invented partial token {token:?} from {cut:?}"
                );
            }
        }

        // Production default bounds stay capped strictly <= MAX_TOOL_CALL_TOKEN_BYTES.
        let huge = serde_json::json!({
            "role": "agent.tool_call",
            "value": {
                "tool_name": "Write",
                "arguments": {
                    "items": (0..100).map(|i| format!("pkg_CoreEngine_Worker_{i:03}/CamelCaseFile_{i:03}.rs")).collect::<Vec<_>>()
                }
            },
            "evidence_strength": "structural"
        })
        .to_string();
        let bounded = extract_tool_call_search_text(&huge).expect("bounded output");
        assert!(bounded.len() <= MAX_TOOL_CALL_TOKEN_BYTES);
        assert_eq!(MAX_TOOL_CALL_LEAF_BYTES, 1_024);
        assert_eq!(MAX_TOOL_CALL_TOKEN_BYTES, 4_096);
    }
}
