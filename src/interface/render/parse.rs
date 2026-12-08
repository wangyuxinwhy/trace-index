//! Inverted `pulldown-cmark` parser for `traceshow` Markdown reports.
//!
//! Splits optional TOML frontmatter (`+++`), then runs `pulldown-cmark` with
//! byte offsets so code fences, indented code blocks, inline code spans,
//! lists, and blockquotes are parsed by `CommonMark` rules by construction.
//! Only registered `traceshow` component tags are intercepted from `Html` and
//! `InlineHtml` events.

use std::collections::BTreeMap;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};

pub(crate) const KNOWN_COMPONENTS: &[&str] = &[
    "Claim",
    "Fold",
    "TraceItem",
    "TraceRecord",
    "TraceRef",
    "TraceContext",
    "TraceTable",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DiagnosticLevel {
    Error,
    Warning,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Diagnostic {
    pub(crate) level: DiagnosticLevel,
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) hint: Option<String>,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Frontmatter {
    pub(crate) title: Option<String>,
    pub(crate) subtitle: Option<String>,
    pub(crate) author: Option<String>,
    pub(crate) timezone: Option<String>,
    pub(crate) theme: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ClaimStatus {
    Confirmed,
    Refuted,
    Warning,
    Open,
}

impl ClaimStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Refuted => "refuted",
            Self::Warning => "warning",
            Self::Open => "open",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LineRange {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct HeadingEntry {
    pub(crate) level: u8,
    pub(crate) id: String,
    pub(crate) text: String,
}

#[derive(Debug, Clone)]
pub(crate) struct ClaimNode {
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) id: Option<String>,
    pub(crate) status: ClaimStatus,
    pub(crate) title: String,
    pub(crate) items: Vec<i64>,
    pub(crate) records: Vec<i64>,
    pub(crate) children: Vec<Node>,
}

#[derive(Debug, Clone)]
pub(crate) struct FoldNode {
    pub(crate) title: String,
    pub(crate) badge: Option<String>,
    pub(crate) open: bool,
    pub(crate) children: Vec<Node>,
}

#[derive(Debug, Clone)]
pub(crate) struct TraceItemNode {
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) id: i64,
    pub(crate) label: Option<String>,
    pub(crate) open: bool,
    pub(crate) paired: bool,
    pub(crate) output_records: Vec<i64>,
    pub(crate) match_text: Option<String>,
    pub(crate) highlight_lines: Vec<LineRange>,
}

#[derive(Debug, Clone)]
pub(crate) struct TraceRecordNode {
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) id: i64,
    pub(crate) pointer: Option<String>,
    pub(crate) label: Option<String>,
    pub(crate) open: bool,
    pub(crate) match_text: Option<String>,
    pub(crate) highlight_lines: Vec<LineRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefTarget {
    Item(i64),
    Record(i64),
}

#[derive(Debug, Clone)]
pub(crate) struct TraceRefNode {
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) target: RefTarget,
    pub(crate) label: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum ContextMode {
    Around {
        item_id: i64,
        window: usize,
    },
    Session {
        session_id: i64,
        loop_pos: Option<i64>,
        from_loop: Option<i64>,
        to_loop: Option<i64>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct TraceContextNode {
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) mode: ContextMode,
    pub(crate) roles: Option<Vec<String>>,
    pub(crate) include_reasoning: bool,
    pub(crate) limit: Option<usize>,
    pub(crate) label: Option<String>,
    pub(crate) open: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct TraceTableNode {
    pub(crate) line: usize,
    pub(crate) column: usize,
    pub(crate) template: String,
    pub(crate) params: BTreeMap<String, String>,
    pub(crate) label: Option<String>,
    pub(crate) open: bool,
    pub(crate) limit: Option<usize>,
}

#[derive(Debug, Clone)]
pub(crate) enum Node {
    Html(String),
    Claim(ClaimNode),
    Fold(FoldNode),
    TraceItem(TraceItemNode),
    TraceRecord(TraceRecordNode),
    TraceRef(TraceRefNode),
    TraceContext(TraceContextNode),
    TraceTable(TraceTableNode),
}

#[derive(Debug)]
pub(crate) struct ParsedDocument {
    pub(crate) frontmatter: Frontmatter,
    pub(crate) first_h1: Option<String>,
    pub(crate) headings: Vec<HeadingEntry>,
    pub(crate) nodes: Vec<Node>,
    pub(crate) diagnostics: Vec<Diagnostic>,
}

pub(crate) fn parse_document(source: &str) -> ParsedDocument {
    let line_index = LineIndex::new(source);
    let mut diagnostics = Vec::new();
    let (frontmatter, body_offset) = parse_frontmatter(source, &mut diagnostics);
    let body = &source[body_offset..];

    let mut ctx = ParseCtx {
        line_index: &line_index,
        diagnostics: &mut diagnostics,
        headings: Vec::new(),
        first_h1: None,
        used_heading_ids: BTreeMap::new(),
    };
    let nodes = parse_markdown_slice(body, body_offset, &mut ctx);
    let headings = ctx.headings;
    let first_h1 = ctx.first_h1;

    ParsedDocument {
        frontmatter,
        first_h1,
        headings,
        nodes,
        diagnostics,
    }
}

struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let mut starts = vec![0];
        for (idx, byte) in source.bytes().enumerate() {
            if byte == b'\n' {
                starts.push(idx + 1);
            }
        }
        Self { starts }
    }

    fn locate(&self, offset: usize) -> (usize, usize) {
        let line_idx = match self.starts.binary_search(&offset) {
            Ok(exact) => exact,
            Err(insert) => insert.saturating_sub(1),
        };
        let col = offset.saturating_sub(self.starts[line_idx]) + 1;
        (line_idx + 1, col)
    }
}

fn parse_frontmatter(source: &str, diagnostics: &mut Vec<Diagnostic>) -> (Frontmatter, usize) {
    if let Some(rest) = source
        .strip_prefix("+++\n")
        .or_else(|| source.strip_prefix("+++\r\n"))
    {
        let start_offset = source.len() - rest.len();
        if let Some((toml_body, body_offset)) = find_delimiter_end(source, start_offset, "+++") {
            match toml::from_str::<Frontmatter>(toml_body) {
                Ok(frontmatter) => {
                    if let Some(theme) = &frontmatter.theme
                        && !matches!(theme.as_str(), "auto" | "light" | "dark")
                    {
                        diagnostics.push(Diagnostic {
                            level: DiagnosticLevel::Error,
                            line: 2,
                            column: 1,
                            message: format!(
                                "invalid frontmatter theme {theme:?}; expected \"auto\", \"light\", or \"dark\""
                            ),
                            hint: None,
                        });
                    }
                    return (frontmatter, body_offset);
                }
                Err(error) => {
                    diagnostics.push(Diagnostic {
                        level: DiagnosticLevel::Error,
                        line: 1,
                        column: 1,
                        message: format!("invalid TOML frontmatter: {error}"),
                        hint: Some(
                            "Allowed keys: title, subtitle, author, timezone, theme".to_owned(),
                        ),
                    });
                    return (Frontmatter::default(), body_offset);
                }
            }
        }
        diagnostics.push(Diagnostic {
            level: DiagnosticLevel::Error,
            line: 1,
            column: 1,
            message: "unclosed TOML frontmatter block (missing closing `+++`)".to_owned(),
            hint: None,
        });
        return (Frontmatter::default(), 0);
    }

    // Detect accidental YAML frontmatter and emit a clear diagnostic.
    if let Some(rest) = source
        .strip_prefix("---\n")
        .or_else(|| source.strip_prefix("---\r\n"))
    {
        let start_offset = source.len() - rest.len();
        if let Some((yaml_body, _)) = find_delimiter_end(source, start_offset, "---")
            && yaml_body
                .lines()
                .any(|line| line.trim_start().starts_with("title:"))
        {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line: 1,
                column: 1,
                message: "YAML frontmatter (`---`) is not supported; use TOML frontmatter (`+++`)"
                    .to_owned(),
                hint: Some("Replace `---` with `+++` and use `key = \"value\"` syntax".to_owned()),
            });
        }
    }

    (Frontmatter::default(), 0)
}

fn find_delimiter_end<'a>(
    source: &'a str,
    body_start: usize,
    delimiter: &str,
) -> Option<(&'a str, usize)> {
    let mut cursor = body_start;
    for line in source[body_start..].split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == delimiter {
            return Some((&source[body_start..cursor], cursor + line.len()));
        }
        cursor += line.len();
    }
    None
}

struct ParseCtx<'a> {
    line_index: &'a LineIndex,
    diagnostics: &'a mut Vec<Diagnostic>,
    headings: Vec<HeadingEntry>,
    first_h1: Option<String>,
    used_heading_ids: BTreeMap<String, usize>,
}

impl ParseCtx<'_> {
    fn unique_heading_id(&mut self, text: &str) -> String {
        let base = slugify(text);
        let entry = self.used_heading_ids.entry(base.clone()).or_insert(0);
        *entry += 1;
        if *entry == 1 {
            base
        } else {
            format!("{base}-{}", *entry)
        }
    }
}

enum OpenFrame {
    Root(Vec<Node>),
    Claim(ClaimNode),
    Fold {
        line: usize,
        column: usize,
        node: FoldNode,
    },
}

impl OpenFrame {
    fn push_node(&mut self, node: Node) {
        match self {
            Self::Root(nodes) => nodes.push(node),
            Self::Claim(claim) => claim.children.push(node),
            Self::Fold { node: fold, .. } => fold.children.push(node),
        }
    }
}

fn markdown_options() -> Options {
    Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_GFM
}

struct ParagraphCapture<'a> {
    start: usize,
    end: usize,
    events: Vec<(Event<'a>, std::ops::Range<usize>)>,
}

#[allow(
    clippy::too_many_lines,
    reason = "single-pass event loop keeps heading capture, HTML interception, and frame closing together"
)]
fn parse_markdown_slice(slice: &str, base_offset: usize, ctx: &mut ParseCtx<'_>) -> Vec<Node> {
    let mut frames = vec![OpenFrame::Root(Vec::new())];
    let mut pending_events: Vec<Event<'_>> = Vec::new();
    let mut heading_capture: Option<(HeadingLevel, String, Vec<Event<'_>>)> = None;
    let mut paragraph_capture: Option<ParagraphCapture<'_>> = None;

    let flush_markdown = |events: &mut Vec<Event<'_>>, frames: &mut Vec<OpenFrame>| {
        if events.is_empty() {
            return;
        }
        let mut html_out = String::new();
        pulldown_cmark::html::push_html(&mut html_out, events.drain(..));
        if !html_out.is_empty()
            && let Some(top) = frames.last_mut()
        {
            top.push_node(Node::Html(html_out));
        }
    };

    for (event, range) in Parser::new_ext(slice, markdown_options()).into_offset_iter() {
        let abs_offset = base_offset + range.start;

        if let Some((level, ref mut text, ref mut h_events)) = heading_capture {
            match event {
                Event::End(TagEnd::Heading(_)) => {
                    let level_num = heading_level_u8(level);
                    let id = ctx.unique_heading_id(text);
                    if level_num == 1 && ctx.first_h1.is_none() {
                        ctx.first_h1 = Some(text.trim().to_owned());
                    }
                    if matches!(level_num, 2 | 3) {
                        ctx.headings.push(HeadingEntry {
                            level: level_num,
                            id: id.clone(),
                            text: text.trim().to_owned(),
                        });
                    }
                    let mut inner_html = String::new();
                    pulldown_cmark::html::push_html(&mut inner_html, h_events.drain(..));
                    if let Some(top) = frames.last_mut() {
                        top.push_node(Node::Html(format!(
                            "<h{level_num} id=\"{}\">{inner_html}</h{level_num}>\n",
                            escape_attr(&id)
                        )));
                    }
                    heading_capture = None;
                }
                Event::Text(ref t) | Event::Code(ref t) => {
                    text.push_str(t);
                    h_events.push(event);
                }
                other => h_events.push(other),
            }
            continue;
        }

        if let Some(mut para) = paragraph_capture.take() {
            para.end = para.end.max(range.end);
            let ended = matches!(event, Event::End(TagEnd::Paragraph));
            para.events.push((event, range.clone()));
            if !ended {
                paragraph_capture = Some(para);
                continue;
            }
            // If CommonMark downgraded a JSX-style component tag (e.g. `items={[1, 2]}`
            // or `params={{k: "v"}}` containing spaces inside `{...}`) into plain
            // paragraph text, route the raw paragraph slice through the component scanner.
            if paragraph_has_downgraded_component(slice, para.start..para.end, &para.events) {
                flush_markdown(&mut pending_events, &mut frames);
                let raw_para = &slice[para.start..para.end];
                process_html_fragment(
                    raw_para,
                    base_offset + para.start,
                    false,
                    &mut pending_events,
                    &mut frames,
                    ctx,
                );
            } else {
                for (ev, ev_range) in para.events {
                    match ev {
                        Event::Html(html) | Event::InlineHtml(html) => {
                            let is_inline_paragraph = !pending_events.is_empty();
                            process_html_fragment(
                                &html,
                                base_offset + ev_range.start,
                                is_inline_paragraph,
                                &mut pending_events,
                                &mut frames,
                                ctx,
                            );
                        }
                        other => pending_events.push(other),
                    }
                }
            }
            continue;
        }

        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                flush_markdown(&mut pending_events, &mut frames);
                heading_capture = Some((level, String::new(), Vec::new()));
            }
            Event::Start(Tag::Paragraph) => {
                paragraph_capture = Some(ParagraphCapture {
                    start: range.start,
                    end: range.end,
                    events: vec![(event, range)],
                });
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                let is_inline_paragraph = !pending_events.is_empty();
                process_html_fragment(
                    &html,
                    abs_offset,
                    is_inline_paragraph,
                    &mut pending_events,
                    &mut frames,
                    ctx,
                );
            }
            other => pending_events.push(other),
        }
    }

    flush_markdown(&mut pending_events, &mut frames);

    // Report unclosed container components cleanly instead of dropping their children.
    while frames.len() > 1 {
        let unclosed = frames.pop().expect("frame exists");
        match unclosed {
            OpenFrame::Claim(claim) => {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line: claim.line,
                    column: claim.column,
                    message: "unclosed `<Claim>` component (missing `</Claim>`)".to_owned(),
                    hint: None,
                });
                if let Some(parent) = frames.last_mut() {
                    parent.push_node(Node::Claim(claim));
                }
            }
            OpenFrame::Fold { line, column, node } => {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: "unclosed `<Fold>` component (missing `</Fold>`)".to_owned(),
                    hint: None,
                });
                if let Some(parent) = frames.last_mut() {
                    parent.push_node(Node::Fold(node));
                }
            }
            OpenFrame::Root(_) => unreachable!(),
        }
    }

    match frames.pop() {
        Some(OpenFrame::Root(nodes)) => nodes,
        _ => Vec::new(),
    }
}

/// Detects JSX-style `traceshow` component tags (such as `items={[1, 2]}` or
/// `params={{k: "v"}}` with spaces inside `{...}`) that `CommonMark` downgraded
/// into plain paragraph text instead of `Event::Html`.
fn paragraph_has_downgraded_component(
    slice: &str,
    para_range: std::ops::Range<usize>,
    events: &[(Event<'_>, std::ops::Range<usize>)],
) -> bool {
    let code_ranges: Vec<&std::ops::Range<usize>> = events
        .iter()
        .filter_map(|(ev, range)| matches!(ev, Event::Code(_)).then_some(range))
        .collect();
    let para = &slice[para_range.clone()];
    let bytes = para.as_bytes();
    let mut cursor = 0_usize;
    while let Some(rel_lt) = para[cursor..].find('<') {
        let lt_pos = cursor + rel_lt;
        let abs_pos = para_range.start + lt_pos;
        if lt_pos > 0 && bytes[lt_pos - 1] == b'\\' {
            cursor = lt_pos + 1;
            continue;
        }
        if code_ranges
            .iter()
            .any(|range| abs_pos >= range.start && abs_pos < range.end)
        {
            cursor = lt_pos + 1;
            continue;
        }
        if let Some(tag) = scan_tag(para, lt_pos) {
            let is_known = KNOWN_COMPONENTS.contains(&tag.name.as_str());
            let is_pascal_with_attrs = tag
                .name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_uppercase())
                && tag.has_component_attrs;
            if (is_known || is_pascal_with_attrs) && tag.raw_attrs.contains('{') {
                return true;
            }
            cursor = tag.end;
        } else {
            cursor = lt_pos + 1;
        }
    }
    false
}

#[allow(
    clippy::too_many_lines,
    reason = "tag scanner loop tracks inline/block transitions across one HTML event"
)]
fn process_html_fragment(
    html: &str,
    base_offset: usize,
    in_inline_flow: bool,
    pending_events: &mut Vec<Event<'_>>,
    frames: &mut Vec<OpenFrame>,
    ctx: &mut ParseCtx<'_>,
) {
    let mut cursor = 0_usize;
    let bytes = html.as_bytes();
    let mut trailing_markdown = String::new();
    let mut trailing_start = 0_usize;
    let mut intercepted_any = false;

    let flush_pending_events = |pending: &mut Vec<Event<'_>>, frames: &mut Vec<OpenFrame>| {
        if pending.is_empty() {
            return;
        }
        let mut rendered = String::new();
        pulldown_cmark::html::push_html(&mut rendered, pending.drain(..));
        if !rendered.is_empty()
            && let Some(top) = frames.last_mut()
        {
            top.push_node(Node::Html(rendered));
        }
    };

    let flush_trailing_md =
        |buf: &mut String, start: usize, frames: &mut Vec<OpenFrame>, ctx: &mut ParseCtx<'_>| {
            if buf.trim().is_empty() {
                buf.clear();
                return;
            }
            let sub_nodes = parse_markdown_slice(buf, base_offset + start, ctx);
            if let Some(top) = frames.last_mut() {
                for node in sub_nodes {
                    top.push_node(node);
                }
            }
            buf.clear();
        };

    while cursor < bytes.len() {
        let Some(rel_lt) = html[cursor..].find('<') else {
            if intercepted_any {
                if trailing_markdown.is_empty() {
                    trailing_start = cursor;
                }
                trailing_markdown.push_str(&html[cursor..]);
            }
            break;
        };
        let lt_pos = cursor + rel_lt;
        let Some(parsed_tag) = scan_tag(html, lt_pos) else {
            if intercepted_any {
                if trailing_markdown.is_empty() {
                    trailing_start = cursor;
                }
                trailing_markdown.push_str(&html[cursor..=lt_pos]);
            }
            cursor = lt_pos + 1;
            continue;
        };

        let is_known = KNOWN_COMPONENTS.contains(&parsed_tag.name.as_str());
        let is_pascal = parsed_tag
            .name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_uppercase());

        if !is_known && !is_pascal {
            if intercepted_any {
                if trailing_markdown.is_empty() {
                    trailing_start = cursor;
                }
                trailing_markdown.push_str(&html[cursor..parsed_tag.end]);
            }
            cursor = parsed_tag.end;
            continue;
        }

        let (line, column) = ctx.line_index.locate(base_offset + lt_pos);

        if !is_known {
            // Unknown PascalCase tag: error if it carries component-like attributes,
            // otherwise render literally with a warning (promoted by --strict).
            if parsed_tag.has_component_attrs {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: format!("unknown traceshow component `<{}>`", parsed_tag.name),
                    hint: Some(format!(
                        "Available components: {}",
                        KNOWN_COMPONENTS.join(", ")
                    )),
                });
            } else {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Warning,
                    line,
                    column,
                    message: format!(
                        "bare PascalCase tag `<{}>` rendered literally (wrap in backticks or escape with `\\<{}>` to silence)",
                        parsed_tag.name, parsed_tag.name
                    ),
                    hint: None,
                });
            }
            if !intercepted_any {
                // Keep inline flow intact by emitting escaped literal text.
                if lt_pos > 0 {
                    pending_events.push(Event::Html(html[..lt_pos].to_owned().into()));
                }
                pending_events.push(Event::Text(html[lt_pos..parsed_tag.end].to_owned().into()));
                if parsed_tag.end < html.len() {
                    let rest = &html[parsed_tag.end..];
                    process_html_fragment(
                        rest,
                        base_offset + parsed_tag.end,
                        in_inline_flow,
                        pending_events,
                        frames,
                        ctx,
                    );
                }
                return;
            }
            if trailing_markdown.is_empty() {
                trailing_start = cursor;
            }
            trailing_markdown.push_str(&escape_html(&html[lt_pos..parsed_tag.end]));
            cursor = parsed_tag.end;
            continue;
        }

        // Known traceshow component!
        if intercepted_any {
            if lt_pos > cursor {
                if trailing_markdown.is_empty() {
                    trailing_start = cursor;
                }
                trailing_markdown.push_str(&html[cursor..lt_pos]);
            }
            flush_trailing_md(&mut trailing_markdown, trailing_start, frames, ctx);
        } else {
            let prefix = &html[..lt_pos];
            if !prefix.trim().is_empty() {
                if in_inline_flow {
                    pending_events.push(Event::Html(prefix.to_owned().into()));
                } else {
                    let sub = parse_markdown_slice(prefix, base_offset, ctx);
                    if let Some(top) = frames.last_mut() {
                        for node in sub {
                            top.push_node(node);
                        }
                    }
                }
            }
            flush_pending_events(pending_events, frames);
            intercepted_any = true;
        }

        handle_known_tag(&parsed_tag, line, column, frames, ctx);
        cursor = parsed_tag.end;
    }

    if intercepted_any {
        flush_trailing_md(&mut trailing_markdown, trailing_start, frames, ctx);
    } else if in_inline_flow {
        pending_events.push(Event::InlineHtml(html.to_owned().into()));
    } else {
        pending_events.push(Event::Html(html.to_owned().into()));
    }
}

struct ScannedTag {
    name: String,
    is_closing: bool,
    self_closing: bool,
    raw_attrs: String,
    has_component_attrs: bool,
    end: usize,
}

fn scan_tag(input: &str, start: usize) -> Option<ScannedTag> {
    let bytes = input.as_bytes();
    if bytes.get(start) != Some(&b'<') {
        return None;
    }
    let mut i = start + 1;
    let is_closing = bytes.get(i) == Some(&b'/');
    if is_closing {
        i += 1;
    }
    let name_start = i;
    if !bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
        return None;
    }
    while bytes
        .get(i)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
    {
        i += 1;
    }
    let name = input[name_start..i].to_owned();
    let attrs_start = i;

    let mut brace_depth = 0_usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => {
                quote = Some(b);
                i += 1;
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            b'>' if brace_depth == 0 => {
                let raw_slice = &input[attrs_start..i];
                let trimmed = raw_slice.trim_end();
                let self_closing = !is_closing && trimmed.ends_with('/');
                let attr_body = if self_closing {
                    trimmed.strip_suffix('/').unwrap_or(trimmed).trim()
                } else {
                    trimmed.trim()
                };
                let has_component_attrs = attr_body.contains("={")
                    || attr_body.contains("=\"")
                    || attr_body.contains("='");
                return Some(ScannedTag {
                    name,
                    is_closing,
                    self_closing,
                    raw_attrs: attr_body.to_owned(),
                    has_component_attrs,
                    end: i + 1,
                });
            }
            _ => i += 1,
        }
    }
    None
}

#[allow(
    clippy::too_many_lines,
    reason = "central dispatch over all registered traceshow components"
)]
fn handle_known_tag(
    tag: &ScannedTag,
    line: usize,
    column: usize,
    frames: &mut Vec<OpenFrame>,
    ctx: &mut ParseCtx<'_>,
) {
    if tag.is_closing {
        match tag.name.as_str() {
            "Claim" => match frames.last() {
                Some(OpenFrame::Claim(_)) => {
                    if let Some(OpenFrame::Claim(node)) = frames.pop()
                        && let Some(parent) = frames.last_mut()
                    {
                        parent.push_node(Node::Claim(node));
                    }
                }
                _ => ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: "unexpected `</Claim>` without matching `<Claim>`".to_owned(),
                    hint: None,
                }),
            },
            "Fold" => match frames.last() {
                Some(OpenFrame::Fold { .. }) => {
                    if let Some(OpenFrame::Fold { node, .. }) = frames.pop()
                        && let Some(parent) = frames.last_mut()
                    {
                        parent.push_node(Node::Fold(node));
                    }
                }
                _ => ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: "unexpected `</Fold>` without matching `<Fold>`".to_owned(),
                    hint: None,
                }),
            },
            other => ctx.diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("`<{other}>` is self-closing and does not take `</{other}>`"),
                hint: Some(format!("Write `<{other} ... />`")),
            }),
        }
        return;
    }

    let attrs = match parse_attributes(&tag.raw_attrs) {
        Ok(attrs) => attrs,
        Err(message) => {
            ctx.diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("invalid attributes on `<{}>`: {message}", tag.name),
                hint: None,
            });
            return;
        }
    };

    match tag.name.as_str() {
        "Claim" => {
            if let Some(claim) = build_claim(line, column, &attrs, ctx.diagnostics) {
                if tag.self_closing {
                    if let Some(parent) = frames.last_mut() {
                        parent.push_node(Node::Claim(claim));
                    }
                } else {
                    frames.push(OpenFrame::Claim(claim));
                }
            }
        }
        "Fold" => {
            if let Some(fold) = build_fold(line, column, &attrs, ctx.diagnostics) {
                if tag.self_closing {
                    if let Some(parent) = frames.last_mut() {
                        parent.push_node(Node::Fold(fold));
                    }
                } else {
                    frames.push(OpenFrame::Fold {
                        line,
                        column,
                        node: fold,
                    });
                }
            }
        }
        "TraceItem" => {
            if !tag.self_closing {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: "`<TraceItem>` must be self-closing (`<TraceItem id={...} />`)"
                        .to_owned(),
                    hint: None,
                });
                return;
            }
            if let Some(node) = build_trace_item(line, column, &attrs, ctx.diagnostics)
                && let Some(parent) = frames.last_mut()
            {
                parent.push_node(Node::TraceItem(node));
            }
        }
        "TraceRecord" => {
            if !tag.self_closing {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: "`<TraceRecord>` must be self-closing (`<TraceRecord id={...} />`)"
                        .to_owned(),
                    hint: None,
                });
                return;
            }
            if let Some(node) = build_trace_record(line, column, &attrs, ctx.diagnostics)
                && let Some(parent) = frames.last_mut()
            {
                parent.push_node(Node::TraceRecord(node));
            }
        }
        "TraceRef" => {
            if !tag.self_closing {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: "`<TraceRef>` must be self-closing (`<TraceRef id={...} />`)"
                        .to_owned(),
                    hint: None,
                });
                return;
            }
            if let Some(node) = build_trace_ref(line, column, &attrs, ctx.diagnostics)
                && let Some(parent) = frames.last_mut()
            {
                parent.push_node(Node::TraceRef(node));
            }
        }
        "TraceContext" => {
            if !tag.self_closing {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: "`<TraceContext>` must be self-closing (`<TraceContext ... />`)"
                        .to_owned(),
                    hint: None,
                });
                return;
            }
            if let Some(node) = build_trace_context(line, column, &attrs, ctx.diagnostics)
                && let Some(parent) = frames.last_mut()
            {
                parent.push_node(Node::TraceContext(node));
            }
        }
        "TraceTable" => {
            if !tag.self_closing {
                ctx.diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message:
                        "`<TraceTable>` must be self-closing (`<TraceTable template=\"...\" />`)"
                            .to_owned(),
                    hint: None,
                });
                return;
            }
            if let Some(node) = build_trace_table(line, column, &attrs, ctx.diagnostics)
                && let Some(parent) = frames.last_mut()
            {
                parent.push_node(Node::TraceTable(node));
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone)]
enum AttrValue {
    String(String),
    Bool(bool),
    Int(i64),
    IntList(Vec<i64>),
    Map(BTreeMap<String, String>),
}

#[allow(
    clippy::too_many_lines,
    reason = "single-pass attribute lexer handles quotes, escapes, and nested braces"
)]
fn parse_attributes(input: &str) -> Result<BTreeMap<String, AttrValue>, String> {
    let mut map = BTreeMap::new();
    let bytes = input.as_bytes();
    let mut i = 0_usize;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
        {
            i += 1;
        }
        if i == key_start {
            return Err(format!(
                "unexpected character `{}`",
                input[i..].chars().next().unwrap_or('?')
            ));
        }
        let key = input[key_start..i].to_owned();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            map.insert(key, AttrValue::Bool(true));
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(format!("attribute `{key}` is missing a value"));
        }
        let value = match bytes[i] {
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                let mut text = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        let next = bytes[i + 1];
                        match next {
                            b'n' => text.push('\n'),
                            b't' => text.push('\t'),
                            b'\\' => text.push('\\'),
                            b'"' => text.push('"'),
                            b'\'' => text.push('\''),
                            other => {
                                text.push('\\');
                                text.push(char::from(other));
                            }
                        }
                        i += 2;
                        continue;
                    }
                    if bytes[i] == quote {
                        i += 1;
                        closed = true;
                        break;
                    }
                    let ch = input[i..].chars().next().unwrap();
                    text.push(ch);
                    i += ch.len_utf8();
                }
                if !closed {
                    return Err(format!("unterminated string literal for `{key}`"));
                }
                AttrValue::String(text)
            }
            b'{' => {
                let expr_start = i + 1;
                let mut depth = 1_usize;
                let mut quote: Option<u8> = None;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    let b = bytes[i];
                    if let Some(q) = quote {
                        if b == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if b == q {
                            quote = None;
                        }
                        i += 1;
                        continue;
                    }
                    match b {
                        b'"' | b'\'' => quote = Some(b),
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                if depth != 0 {
                    return Err(format!("unclosed `{{...}}` expression for `{key}`"));
                }
                let inner = input[expr_start..i - 1].trim();
                parse_braced_value(&key, inner)?
            }
            _ => {
                return Err(format!(
                    "attribute `{key}` value must be quoted (`\"...\"`) or braced (`{{...}}`)"
                ));
            }
        };
        map.insert(key, value);
    }
    Ok(map)
}

fn parse_braced_value(key: &str, inner: &str) -> Result<AttrValue, String> {
    if inner == "true" {
        return Ok(AttrValue::Bool(true));
    }
    if inner == "false" {
        return Ok(AttrValue::Bool(false));
    }
    if let Ok(number) = inner.parse::<i64>() {
        return Ok(AttrValue::Int(number));
    }
    if let Some(list_body) = inner.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let mut items = Vec::new();
        for part in list_body.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let num = trimmed.parse::<i64>().map_err(|_| {
                format!("attribute `{key}` list element `{trimmed}` must be an integer")
            })?;
            items.push(num);
        }
        return Ok(AttrValue::IntList(items));
    }
    if inner.starts_with('{') && inner.ends_with('}') {
        return parse_object_map(key, inner).map(AttrValue::Map);
    }
    if (inner.starts_with('"') && inner.ends_with('"'))
        || (inner.starts_with('\'') && inner.ends_with('\''))
    {
        return Ok(AttrValue::String(inner[1..inner.len() - 1].to_owned()));
    }
    Err(format!(
        "unsupported literal `{inner}` for `{key}`; expected integer, boolean, `[int, ...]`, string, or `{{k: v}}`"
    ))
}

fn parse_object_map(key: &str, text: &str) -> Result<BTreeMap<String, String>, String> {
    if let Ok(serde_json::Value::Object(obj)) = serde_json::from_str::<serde_json::Value>(text) {
        let mut map = BTreeMap::new();
        for (k, v) in obj {
            let val = match v {
                serde_json::Value::String(s) => s,
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::Bool(b) => b.to_string(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            map.insert(k, val);
        }
        return Ok(map);
    }
    // Also accept unquoted JS-style keys like `{session: 12, failed_only: 1}`.
    let inner = text
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(text);
    let mut map = BTreeMap::new();
    for entry in inner.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            return Err(format!("invalid map entry `{trimmed}` in `{key}`"));
        };
        let clean_k = k.trim().trim_matches(['"', '\'']).to_owned();
        let clean_v = v.trim().trim_matches(['"', '\'']).to_owned();
        if clean_k.is_empty() {
            return Err(format!("empty key in `{key}`"));
        }
        map.insert(clean_k, clean_v);
    }
    Ok(map)
}

fn check_allowed_attrs(
    component: &str,
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    allowed: &[&str],
    diagnostics: &mut Vec<Diagnostic>,
) {
    for key in attrs.keys() {
        if !allowed.contains(&key.as_str()) {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("unknown attribute `{key}` on `<{component}>`"),
                hint: Some(format!("Allowed attributes: {}", allowed.join(", "))),
            });
        }
    }
}

fn attr_string(
    attrs: &BTreeMap<String, AttrValue>,
    key: &str,
    line: usize,
    column: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<String> {
    if let AttrValue::String(s) = attrs.get(key)? {
        Some(s.clone())
    } else {
        diagnostics.push(Diagnostic {
            level: DiagnosticLevel::Error,
            line,
            column,
            message: format!("attribute `{key}` must be a string"),
            hint: None,
        });
        None
    }
}

fn attr_int(
    attrs: &BTreeMap<String, AttrValue>,
    key: &str,
    line: usize,
    column: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<i64> {
    match attrs.get(key)? {
        AttrValue::Int(n) => Some(*n),
        AttrValue::String(s) => {
            if let Ok(n) = s.trim().parse::<i64>() {
                Some(n)
            } else {
                diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message: format!("attribute `{key}` must be an integer, got {s:?}"),
                    hint: None,
                });
                None
            }
        }
        _ => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("attribute `{key}` must be an integer"),
                hint: None,
            });
            None
        }
    }
}

fn attr_bool(
    attrs: &BTreeMap<String, AttrValue>,
    key: &str,
    default: bool,
    line: usize,
    column: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    match attrs.get(key) {
        None => default,
        Some(AttrValue::Bool(b)) => *b,
        Some(AttrValue::String(s)) if s == "true" => true,
        Some(AttrValue::String(s)) if s == "false" => false,
        _ => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("attribute `{key}` must be a boolean"),
                hint: None,
            });
            default
        }
    }
}

fn attr_int_list(
    attrs: &BTreeMap<String, AttrValue>,
    key: &str,
    line: usize,
    column: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<i64> {
    match attrs.get(key) {
        None => Vec::new(),
        Some(AttrValue::IntList(list)) => list.clone(),
        Some(AttrValue::Int(single)) => vec![*single],
        Some(AttrValue::String(s)) => {
            let mut out = Vec::new();
            for part in s.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match trimmed.parse::<i64>() {
                    Ok(n) => out.push(n),
                    Err(_) => diagnostics.push(Diagnostic {
                        level: DiagnosticLevel::Error,
                        line,
                        column,
                        message: format!(
                            "attribute `{key}` expects integer list, invalid item {trimmed:?}"
                        ),
                        hint: Some(format!("Example: `{key}={{[101, 102]}}`")),
                    }),
                }
            }
            out
        }
        _ => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("attribute `{key}` must be an integer list `{{[1, 2]}}`"),
                hint: None,
            });
            Vec::new()
        }
    }
}

fn parse_line_ranges(
    spec: &str,
    line: usize,
    column: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<LineRange> {
    let mut ranges = Vec::new();
    for part in spec.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed = if let Some((a, b)) = trimmed.split_once('-') {
            match (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                (Ok(start), Ok(end)) if start >= 1 && end >= start => {
                    Some(LineRange { start, end })
                }
                _ => None,
            }
        } else {
            trimmed
                .parse::<usize>()
                .ok()
                .filter(|&n| n >= 1)
                .map(|n| LineRange { start: n, end: n })
        };
        if let Some(range) = parsed {
            ranges.push(range);
        } else {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("invalid `highlightLines` range {trimmed:?}"),
                hint: Some(
                    "Use 1-based line numbers or ranges, e.g. `highlightLines=\"12-18,45\"`"
                        .to_owned(),
                ),
            });
        }
    }
    ranges
}

fn build_claim(
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<ClaimNode> {
    check_allowed_attrs(
        "Claim",
        line,
        column,
        attrs,
        &["id", "status", "title", "items", "records"],
        diagnostics,
    );
    let title = attr_string(attrs, "title", line, column, diagnostics);
    let Some(title) = title else {
        if !attrs.contains_key("title") {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<Claim>` requires a `title` attribute".to_owned(),
                hint: None,
            });
        }
        return None;
    };
    let status = match attr_string(attrs, "status", line, column, diagnostics).as_deref() {
        None | Some("confirmed") => ClaimStatus::Confirmed,
        Some("refuted") => ClaimStatus::Refuted,
        Some("warning") => ClaimStatus::Warning,
        Some("open") => ClaimStatus::Open,
        Some(other) => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!(
                    "invalid `<Claim>` status {other:?}; expected confirmed, refuted, warning, or open"
                ),
                hint: None,
            });
            ClaimStatus::Confirmed
        }
    };
    Some(ClaimNode {
        line,
        column,
        id: attr_string(attrs, "id", line, column, diagnostics),
        status,
        title,
        items: attr_int_list(attrs, "items", line, column, diagnostics),
        records: attr_int_list(attrs, "records", line, column, diagnostics),
        children: Vec::new(),
    })
}

fn build_fold(
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<FoldNode> {
    check_allowed_attrs(
        "Fold",
        line,
        column,
        attrs,
        &["title", "badge", "open"],
        diagnostics,
    );
    let title = attr_string(attrs, "title", line, column, diagnostics);
    let Some(title) = title else {
        if !attrs.contains_key("title") {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<Fold>` requires a `title` attribute".to_owned(),
                hint: None,
            });
        }
        return None;
    };
    Some(FoldNode {
        title,
        badge: attr_string(attrs, "badge", line, column, diagnostics),
        open: attr_bool(attrs, "open", false, line, column, diagnostics),
        children: Vec::new(),
    })
}

fn build_trace_item(
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TraceItemNode> {
    check_allowed_attrs(
        "TraceItem",
        line,
        column,
        attrs,
        &[
            "id",
            "label",
            "open",
            "paired",
            "outputRecords",
            "match",
            "highlightLines",
        ],
        diagnostics,
    );
    let id = attr_int(attrs, "id", line, column, diagnostics);
    let Some(id) = id else {
        if !attrs.contains_key("id") {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceItem>` requires an integer `id` attribute".to_owned(),
                hint: None,
            });
        }
        return None;
    };
    let highlight_lines = attr_string(attrs, "highlightLines", line, column, diagnostics)
        .map(|spec| parse_line_ranges(&spec, line, column, diagnostics))
        .unwrap_or_default();
    Some(TraceItemNode {
        line,
        column,
        id,
        label: attr_string(attrs, "label", line, column, diagnostics),
        open: attr_bool(attrs, "open", false, line, column, diagnostics),
        paired: attr_bool(attrs, "paired", true, line, column, diagnostics),
        output_records: attr_int_list(attrs, "outputRecords", line, column, diagnostics),
        match_text: attr_string(attrs, "match", line, column, diagnostics),
        highlight_lines,
    })
}

fn build_trace_record(
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TraceRecordNode> {
    check_allowed_attrs(
        "TraceRecord",
        line,
        column,
        attrs,
        &["id", "pointer", "label", "open", "match", "highlightLines"],
        diagnostics,
    );
    let id = attr_int(attrs, "id", line, column, diagnostics);
    let Some(id) = id else {
        if !attrs.contains_key("id") {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceRecord>` requires an integer `id` attribute".to_owned(),
                hint: None,
            });
        }
        return None;
    };
    let pointer = attr_string(attrs, "pointer", line, column, diagnostics);
    if let Some(ptr) = &pointer
        && !ptr.is_empty()
        && !ptr.starts_with('/')
    {
        diagnostics.push(Diagnostic {
            level: DiagnosticLevel::Error,
            line,
            column,
            message: format!("invalid JSON Pointer {ptr:?}; RFC 6901 pointers must start with `/`"),
            hint: Some("Example: `pointer=\"/content\"`".to_owned()),
        });
    }
    let highlight_lines = attr_string(attrs, "highlightLines", line, column, diagnostics)
        .map(|spec| parse_line_ranges(&spec, line, column, diagnostics))
        .unwrap_or_default();
    Some(TraceRecordNode {
        line,
        column,
        id,
        pointer,
        label: attr_string(attrs, "label", line, column, diagnostics),
        open: attr_bool(attrs, "open", false, line, column, diagnostics),
        match_text: attr_string(attrs, "match", line, column, diagnostics),
        highlight_lines,
    })
}

fn build_trace_ref(
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TraceRefNode> {
    check_allowed_attrs(
        "TraceRef",
        line,
        column,
        attrs,
        &["id", "record", "label"],
        diagnostics,
    );
    let item_id = attr_int(attrs, "id", line, column, diagnostics);
    let record_id = attr_int(attrs, "record", line, column, diagnostics);
    let target = match (item_id, record_id) {
        (Some(id), None) => RefTarget::Item(id),
        (None, Some(rec)) => RefTarget::Record(rec),
        (Some(_), Some(_)) => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceRef>` accepts either `id` or `record`, not both".to_owned(),
                hint: None,
            });
            return None;
        }
        (None, None) => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceRef>` requires `id={item_id}` or `record={record_id}`".to_owned(),
                hint: None,
            });
            return None;
        }
    };
    Some(TraceRefNode {
        line,
        column,
        target,
        label: attr_string(attrs, "label", line, column, diagnostics),
    })
}

fn build_trace_context(
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TraceContextNode> {
    check_allowed_attrs(
        "TraceContext",
        line,
        column,
        attrs,
        &[
            "around",
            "window",
            "session",
            "loop",
            "fromLoop",
            "toLoop",
            "roles",
            "includeReasoning",
            "limit",
            "label",
            "open",
        ],
        diagnostics,
    );
    let around = attr_int(attrs, "around", line, column, diagnostics);
    let session = attr_int(attrs, "session", line, column, diagnostics);
    let mode = match (around, session) {
        (Some(item_id), None) => {
            let window = attr_int(attrs, "window", line, column, diagnostics)
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(3);
            ContextMode::Around { item_id, window }
        }
        (None, Some(session_id)) => ContextMode::Session {
            session_id,
            loop_pos: attr_int(attrs, "loop", line, column, diagnostics),
            from_loop: attr_int(attrs, "fromLoop", line, column, diagnostics),
            to_loop: attr_int(attrs, "toLoop", line, column, diagnostics),
        },
        (Some(_), Some(_)) => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceContext>` accepts either `around` or `session`, not both"
                    .to_owned(),
                hint: None,
            });
            return None;
        }
        (None, None) => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceContext>` requires `around={item_id}` or `session={session_id}`"
                    .to_owned(),
                hint: None,
            });
            return None;
        }
    };
    let roles = attr_string(attrs, "roles", line, column, diagnostics)
        .and_then(|spec| expand_role_filter(&spec, line, column, diagnostics));
    let limit =
        attr_int(attrs, "limit", line, column, diagnostics).and_then(|n| usize::try_from(n).ok());
    Some(TraceContextNode {
        line,
        column,
        mode,
        roles,
        include_reasoning: attr_bool(attrs, "includeReasoning", false, line, column, diagnostics),
        limit,
        label: attr_string(attrs, "label", line, column, diagnostics),
        open: attr_bool(attrs, "open", false, line, column, diagnostics),
    })
}

fn expand_role_filter(
    spec: &str,
    line: usize,
    column: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<Vec<String>> {
    let mut roles = Vec::new();
    for raw in spec.split(',') {
        let token = raw.trim();
        if token.is_empty() {
            continue;
        }
        match token {
            "all" => return None,
            "conversation" => roles.extend(
                [
                    "human.request",
                    "human.steering",
                    "agent.commentary",
                    "agent.final_answer",
                ]
                .into_iter()
                .map(str::to_owned),
            ),
            "tools" => roles.extend(
                ["agent.tool_call", "agent.tool_call.shell", "tool.output"]
                    .into_iter()
                    .map(str::to_owned),
            ),
            canonical
                if crate::domain::SEMANTIC_ROLES
                    .iter()
                    .any(|role| role.as_str() == canonical) =>
            {
                roles.push(canonical.to_owned());
            }
            unknown => diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("unknown role `{unknown}` in `<TraceContext roles=...>`"),
                hint: Some(
                    "Use aliases `conversation`, `tools`, `all`, or canonical roles like `human.request`, `agent.tool_call.shell`"
                        .to_owned(),
                ),
            }),
        }
    }
    if roles.is_empty() { None } else { Some(roles) }
}

fn build_trace_table(
    line: usize,
    column: usize,
    attrs: &BTreeMap<String, AttrValue>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<TraceTableNode> {
    check_allowed_attrs(
        "TraceTable",
        line,
        column,
        attrs,
        &["template", "params", "label", "open", "limit"],
        diagnostics,
    );
    let template = attr_string(attrs, "template", line, column, diagnostics);
    let Some(template) = template else {
        if !attrs.contains_key("template") {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceTable>` requires a `template` attribute".to_owned(),
                hint: Some(
                    "Example: `<TraceTable template=\"shell-calls\" params=\"session=1\" />`"
                        .to_owned(),
                ),
            });
        }
        return None;
    };
    let params = match attrs.get("params") {
        None => BTreeMap::new(),
        Some(AttrValue::Map(map)) => map.clone(),
        Some(AttrValue::String(spec)) => parse_table_params_string(spec, line, column, diagnostics),
        _ => {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: "`<TraceTable>` `params` must be `\"k=v,k2=v2\"` or `{{k: v}}`".to_owned(),
                hint: None,
            });
            BTreeMap::new()
        }
    };
    let limit =
        attr_int(attrs, "limit", line, column, diagnostics).and_then(|n| usize::try_from(n).ok());
    Some(TraceTableNode {
        line,
        column,
        template,
        params,
        label: attr_string(attrs, "label", line, column, diagnostics),
        open: attr_bool(attrs, "open", true, line, column, diagnostics),
        limit,
    })
}

fn parse_table_params_string(
    spec: &str,
    line: usize,
    column: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> BTreeMap<String, String> {
    let trimmed = spec.trim();
    if trimmed.starts_with('{') {
        match parse_object_map("params", trimmed) {
            Ok(map) => return map,
            Err(message) => {
                diagnostics.push(Diagnostic {
                    level: DiagnosticLevel::Error,
                    line,
                    column,
                    message,
                    hint: None,
                });
                return BTreeMap::new();
            }
        }
    }
    let mut map = BTreeMap::new();
    for part in trimmed.split(',') {
        let entry = part.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((k, v)) = entry.split_once('=') else {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("invalid `<TraceTable>` param `{entry}`; expected `key=value`"),
                hint: None,
            });
            continue;
        };
        map.insert(k.trim().to_owned(), v.trim().to_owned());
    }
    map
}

fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

pub(crate) fn slugify(text: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_end_matches('-');
    if trimmed.is_empty() {
        "section".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

pub(crate) fn escape_attr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{DiagnosticLevel, Node, parse_document};

    #[test]
    fn parses_toml_frontmatter_components_and_ignores_code_fences() {
        let src = r#"+++
title = "Demo Report"
timezone = "+08:00"
+++

# Heading One

<Claim id="c1" status="confirmed" title="Root cause" items={[10]} records={[20]}>
Found **error** in logs.
</Claim>

```mdx
<TraceItem id={999} />
```

    <TraceItem id={888} />

Bare `<SYSTEM_MESSAGE>` in code span is ignored, bare <SYSTEM_MESSAGE> is text, and bare <Result> warns.

<Fold title="Details" open={false}>
<TraceItem id={10} match="ERR" highlightLines="1-2,5" />
<TraceRecord id={20} pointer="/content" />
</Fold>
"#;
        let doc = parse_document(src);
        assert_eq!(doc.frontmatter.title.as_deref(), Some("Demo Report"));
        assert_eq!(doc.first_h1.as_deref(), Some("Heading One"));
        assert_eq!(
            doc.diagnostics
                .iter()
                .filter(|d| d.level == DiagnosticLevel::Error)
                .count(),
            0,
            "unexpected errors: {:?}",
            doc.diagnostics
        );
        // Bare <SYSTEM_MESSAGE> outside code produces 1 warning, never an error.
        assert_eq!(
            doc.diagnostics
                .iter()
                .filter(|d| d.level == DiagnosticLevel::Warning)
                .count(),
            1
        );
        assert!(doc.nodes.iter().any(|n| matches!(n, Node::Claim(_))));
        assert!(doc.nodes.iter().any(|n| matches!(n, Node::Fold(_))));
    }

    #[test]
    fn parses_spaced_jsx_arrays_objects_and_multiline_tags() {
        let src = r#"<Claim id="c1" status="confirmed" title="Multi-item claim" items={[10, 20]} records={[30, 40]}>
Inline <TraceRef id={10} /> and escaped \<TraceItem id={99} /> and code `<TraceItem id={88} />`.
</Claim>

<TraceItem
  id={10}
  outputRecords={[30, 31]}
  open
/>

<TraceTable template="shell-calls" params={{session: 1, failed_only: 1}} />
"#;
        let doc = parse_document(src);
        assert!(
            doc.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            doc.diagnostics
        );
        assert!(doc.nodes.iter().any(
            |n| matches!(n, Node::Claim(c) if c.items == vec![10, 20] && c.records == vec![30, 40])
        ));
        assert!(
            doc.nodes
                .iter()
                .any(|n| matches!(n, Node::TraceItem(i) if i.output_records == vec![30, 31]))
        );
        assert!(doc.nodes.iter().any(|n| matches!(n, Node::TraceTable(t) if t.params.get("session").map(String::as_str) == Some("1") && t.params.get("failed_only").map(String::as_str) == Some("1"))));
    }

    #[test]
    fn flags_unknown_pascal_component_with_attrs_and_yaml_frontmatter() {
        let src = "---\ntitle: bad\n---\n<TraceItme id={1} />\n";
        let doc = parse_document(src);
        let errors: Vec<_> = doc
            .diagnostics
            .iter()
            .filter(|d| d.level == DiagnosticLevel::Error)
            .collect();
        assert_eq!(errors.len(), 2);
        assert!(errors[0].message.contains("YAML"));
        assert!(errors[1].message.contains("TraceItme"));
    }
}
