//! Self-contained single-file HTML emitter for `traceshow` reports.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use pulldown_cmark::{Options, Parser};
use serde::Serialize;
use serde_json::Value;

use super::parse::{
    ClaimNode, ClaimStatus, FoldNode, HeadingEntry, LineRange, Node, RefTarget, TraceItemNode,
    TraceRecordNode, TraceRefNode, TraceTableNode, escape_attr, escape_html, slugify,
};
use super::time::TimezoneOffset;
use crate::interface::output::SqlQueryReport;
use crate::query::evidence::{
    IndexIdentity, ResolvedItem, ResolvedRecord, ResolvedText, ResolvedToolOutput, SessionSummary,
};

const REPORT_CSS: &str = include_str!("assets/report.css");
const REPORT_JS: &str = include_str!("assets/report.js");

const SESSION_PALETTE: &[&str] = &[
    "#2563eb", // blue
    "#7c3aed", // violet
    "#0d9488", // teal
    "#d97706", // amber
    "#db2777", // pink
    "#059669", // emerald
    "#dc2626", // red
    "#4f46e5", // indigo
];

/// Executed `<TraceTable>` result passed from the resolver stage into HTML
/// rendering and the provenance manifest.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedTable {
    pub(crate) template: String,
    pub(crate) params: BTreeMap<String, String>,
    pub(crate) sql: String,
    pub(crate) report: SqlQueryReport,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct VerificationSummary {
    pub(crate) verified: usize,
    pub(crate) total_cited: usize,
    pub(crate) missing_source: usize,
    pub(crate) hash_mismatch: usize,
    pub(crate) source_short: usize,
    pub(crate) skipped: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ManifestItemEntry {
    pub(crate) item_id: i64,
    pub(crate) session_id: i64,
    pub(crate) runtime: String,
    pub(crate) native_id: String,
    pub(crate) role: String,
    pub(crate) evidence_strength: String,
    pub(crate) record_ids: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) occurred_at_utc: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text_published_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text_full_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ManifestRecordEntry {
    pub(crate) record_id: i64,
    pub(crate) runtime: String,
    pub(crate) source_locator: String,
    pub(crate) source_position: u64,
    pub(crate) byte_offset: u64,
    pub(crate) byte_length: u64,
    pub(crate) blake3_fingerprint: String,
    pub(crate) verification_status: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ManifestTableEntry {
    pub(crate) template: String,
    pub(crate) params: BTreeMap<String, String>,
    pub(crate) sql: String,
    pub(crate) row_count: usize,
    pub(crate) complete: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProvenanceManifest {
    pub(crate) schema_version: u32,
    pub(crate) tool_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) rendered_at: Option<String>,
    pub(crate) timezone: String,
    pub(crate) index: IndexIdentity,
    pub(crate) verification: VerificationSummary,
    pub(crate) sessions: BTreeMap<i64, SessionSummary>,
    pub(crate) items: BTreeMap<i64, ManifestItemEntry>,
    pub(crate) records: BTreeMap<i64, ManifestRecordEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) tables: Vec<ManifestTableEntry>,
}

pub(crate) struct RenderContext<'a> {
    pub(crate) title: &'a str,
    pub(crate) subtitle: Option<&'a str>,
    pub(crate) author: Option<&'a str>,
    pub(crate) theme: Option<&'a str>,
    pub(crate) timezone: TimezoneOffset,
    pub(crate) rendered_at_ms: Option<i64>,
    pub(crate) index: IndexIdentity,
    pub(crate) headings: &'a [HeadingEntry],
    pub(crate) items: &'a BTreeMap<i64, ResolvedItem>,
    pub(crate) records: &'a BTreeMap<i64, ResolvedRecord>,
    pub(crate) tables: &'a [ResolvedTable],
    pub(crate) max_page_bytes: usize,
}

pub(crate) struct RenderedHtml {
    pub(crate) html: String,
    pub(crate) manifest: ProvenanceManifest,
    pub(crate) page_budget_truncated: bool,
}

pub(crate) fn render_html(nodes: &[Node], ctx: &RenderContext<'_>) -> RenderedHtml {
    // Collect which item/record cards actually appear in the body so Claim/TraceRef
    // chips know whether clicking them can scroll to an expanded card.
    let mut rendered_item_cards = BTreeSet::new();
    let mut rendered_record_cards = BTreeSet::new();
    collect_card_presence(nodes, &mut rendered_item_cards, &mut rendered_record_cards);

    let mut state = EmitState {
        ctx,
        rendered_item_cards,
        rendered_record_cards,
        item_anchor_counts: BTreeMap::new(),
        record_anchor_counts: BTreeMap::new(),
        claim_toc: Vec::new(),
        claim_anchor_counts: BTreeMap::new(),
        block_counter: 0,
        table_cursor: 0,
        body_bytes_budget: ctx.max_page_bytes,
        page_budget_truncated: false,
    };

    let mut body_html = String::with_capacity(16 * 1024);
    state.emit_nodes(nodes, &mut body_html);

    let (verification, unverified_records) = summarize_verification(ctx.records);
    let sessions = collect_sessions(ctx.items);
    let manifest = build_manifest(ctx, &verification, &sessions);

    let mut doc =
        String::with_capacity(body_html.len() + REPORT_CSS.len() + REPORT_JS.len() + 4096);
    let theme_attr = match ctx.theme {
        Some("light") => " data-theme=\"light\"",
        Some("dark") => " data-theme=\"dark\"",
        _ => "",
    };

    let _ = writeln!(doc, "<!DOCTYPE html>");
    let _ = writeln!(doc, "<html lang=\"en\"{theme_attr}>");
    let _ = writeln!(doc, "<head>");
    let _ = writeln!(doc, "<meta charset=\"utf-8\">");
    let _ = writeln!(
        doc,
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"
    );
    let _ = writeln!(doc, "<title>{}</title>", escape_html(ctx.title));
    let _ = writeln!(doc, "<style>{REPORT_CSS}</style>");
    let _ = writeln!(doc, "</head>");
    let _ = writeln!(doc, "<body>");

    emit_header(&mut doc, ctx, &verification);

    let has_toc = !state.claim_toc.is_empty() || !ctx.headings.is_empty();
    let layout_class = if has_toc {
        "ts-layout"
    } else {
        "ts-layout ts-no-toc"
    };
    let _ = writeln!(doc, "<div class=\"{layout_class}\">");
    if has_toc {
        emit_toc(&mut doc, &state.claim_toc, ctx.headings);
    }

    let _ = writeln!(doc, "<main class=\"ts-main\">");
    if !sessions.is_empty() {
        emit_sessions_legend(&mut doc, &sessions);
    }
    if state.page_budget_truncated {
        let _ = writeln!(
            doc,
            "<div class=\"ts-banner\">Output reached --max-page-bytes ({} bytes); trailing evidence bodies were condensed.</div>",
            ctx.max_page_bytes
        );
    }
    if !unverified_records.is_empty() {
        emit_unverified_section(&mut doc, &unverified_records);
    }

    doc.push_str(&body_html);

    emit_provenance_footer(&mut doc, &manifest);
    let _ = writeln!(doc, "</main>");
    let _ = writeln!(doc, "</div>");

    let manifest_json = serde_json::to_string_pretty(&manifest).unwrap_or_else(|_| "{}".to_owned());
    let safe_script_json = escape_json_for_script(&manifest_json);
    let _ = writeln!(
        doc,
        "<script type=\"application/json\" id=\"traceshow-manifest\">{safe_script_json}</script>"
    );
    let _ = writeln!(doc, "<script>{REPORT_JS}</script>");
    let _ = writeln!(doc, "</body>");
    let _ = writeln!(doc, "</html>");

    RenderedHtml {
        html: doc,
        manifest,
        page_budget_truncated: state.page_budget_truncated,
    }
}

struct ClaimTocEntry {
    id: String,
    status: ClaimStatus,
    title: String,
}

struct EmitState<'a> {
    ctx: &'a RenderContext<'a>,
    rendered_item_cards: BTreeSet<i64>,
    rendered_record_cards: BTreeSet<i64>,
    item_anchor_counts: BTreeMap<i64, usize>,
    record_anchor_counts: BTreeMap<i64, usize>,
    claim_toc: Vec<ClaimTocEntry>,
    claim_anchor_counts: BTreeMap<String, usize>,
    block_counter: usize,
    table_cursor: usize,
    body_bytes_budget: usize,
    page_budget_truncated: bool,
}

impl EmitState<'_> {
    fn next_block_id(&mut self, prefix: &str) -> String {
        self.block_counter += 1;
        format!("ts-{prefix}-{}", self.block_counter)
    }

    fn consume_budget(&mut self, bytes: usize) -> bool {
        if bytes <= self.body_bytes_budget {
            self.body_bytes_budget -= bytes;
            true
        } else {
            self.body_bytes_budget = 0;
            self.page_budget_truncated = true;
            false
        }
    }

    fn claim_dom_id(&mut self, explicit: Option<&str>, title: &str) -> String {
        let base = format!("claim-{}", slugify(explicit.unwrap_or(title)));
        let count = self.claim_anchor_counts.entry(base.clone()).or_insert(0);
        *count += 1;
        if *count == 1 {
            base
        } else {
            format!("{base}-{}", *count)
        }
    }

    fn item_dom_id(&mut self, id: i64) -> String {
        let count = self.item_anchor_counts.entry(id).or_insert(0);
        *count += 1;
        if *count == 1 {
            format!("item-{id}")
        } else {
            format!("item-{id}-{}", *count)
        }
    }

    fn record_dom_id(&mut self, id: i64) -> String {
        let count = self.record_anchor_counts.entry(id).or_insert(0);
        *count += 1;
        if *count == 1 {
            format!("record-{id}")
        } else {
            format!("record-{id}-{}", *count)
        }
    }

    fn emit_nodes(&mut self, nodes: &[Node], out: &mut String) {
        for node in nodes {
            match node {
                Node::Html(html) => out.push_str(html),
                Node::Claim(claim) => self.emit_claim(claim, out),
                Node::Fold(fold) => self.emit_fold(fold, out),
                Node::TraceItem(item) => self.emit_trace_item(item, out),
                Node::TraceRecord(record) => self.emit_trace_record(record, out),
                Node::TraceRef(reference) => self.emit_trace_ref(reference, out),
                Node::TraceContext(_) => {
                    // Expanded into Fold + TraceItem nodes before HTML emission.
                }
                Node::TraceTable(table) => self.emit_trace_table(table, out),
            }
        }
    }

    fn emit_claim(&mut self, claim: &ClaimNode, out: &mut String) {
        let dom_id = self.claim_dom_id(claim.id.as_deref(), &claim.title);
        self.claim_toc.push(ClaimTocEntry {
            id: dom_id.clone(),
            status: claim.status,
            title: claim.title.clone(),
        });
        let status_str = claim.status.as_str();
        let pill_class = match claim.status {
            ClaimStatus::Confirmed => "ts-pill ts-pill-ok",
            ClaimStatus::Refuted => "ts-pill ts-pill-refuted",
            ClaimStatus::Warning => "ts-pill ts-pill-warn",
            ClaimStatus::Open => "ts-pill ts-pill-open",
        };
        let _ = writeln!(
            out,
            "<section class=\"ts-claim ts-claim-{status_str}\" id=\"{}\">",
            escape_attr(&dom_id)
        );
        let _ = writeln!(
            out,
            "<div class=\"ts-claim-head\"><span class=\"{pill_class}\">{status_str}</span><span class=\"ts-claim-title\">{}</span></div>",
            escape_html(&claim.title)
        );
        out.push_str("<div class=\"ts-claim-body\">");
        self.emit_nodes(&claim.children, out);
        out.push_str("</div>");
        if !claim.items.is_empty() || !claim.records.is_empty() {
            out.push_str("<div class=\"ts-claim-refs\">");
            for &id in &claim.items {
                self.emit_ref_chip(RefTarget::Item(id), None, out);
            }
            for &id in &claim.records {
                self.emit_ref_chip(RefTarget::Record(id), None, out);
            }
            out.push_str("</div>");
        }
        out.push_str("</section>\n");
    }

    fn emit_fold(&mut self, fold: &FoldNode, out: &mut String) {
        let open_attr = if fold.open { " open" } else { "" };
        let _ = writeln!(out, "<details class=\"ts-fold\"{open_attr}>");
        let _ = write!(out, "<summary><span>{}</span>", escape_html(&fold.title));
        if let Some(badge) = &fold.badge {
            let _ = write!(out, "<span class=\"ts-pill\">{}</span>", escape_html(badge));
        }
        out.push_str("</summary>\n<div class=\"ts-fold-body\">\n");
        self.emit_nodes(&fold.children, out);
        out.push_str("</div>\n</details>\n");
    }

    fn emit_trace_ref(&mut self, reference: &TraceRefNode, out: &mut String) {
        self.emit_ref_chip(reference.target, reference.label.as_deref(), out);
    }

    fn emit_ref_chip(&self, target: RefTarget, custom_label: Option<&str>, out: &mut String) {
        match target {
            RefTarget::Item(id) => {
                let present = self.rendered_item_cards.contains(&id);
                let tooltip = self.ctx.items.get(&id).map_or_else(
                    || format!("item:{id} (unresolved)"),
                    |item| {
                        format!(
                            "item:{} · {} · {}:{}",
                            item.item_id, item.role, item.session.runtime, item.session.native_id
                        )
                    },
                );
                let label = custom_label.map_or_else(
                    || {
                        self.ctx.items.get(&id).map_or_else(
                            || format!("item:{id}"),
                            |item| format!("item:{id} · {}", short_role_label(item)),
                        )
                    },
                    ToOwned::to_owned,
                );
                if present {
                    let _ = write!(
                        out,
                        "<a class=\"ts-ref\" href=\"#item-{id}\" data-target=\"item-{id}\" title=\"{}\">{}</a>",
                        escape_attr(&tooltip),
                        escape_html(&label)
                    );
                } else {
                    let _ = write!(
                        out,
                        "<span class=\"ts-ref ts-ref-missing\" title=\"{}\">{} (not expanded)</span>",
                        escape_attr(&tooltip),
                        escape_html(&label)
                    );
                }
            }
            RefTarget::Record(id) => {
                let present = self.rendered_record_cards.contains(&id);
                let tooltip = self.ctx.records.get(&id).map_or_else(
                    || format!("record:{id} (unresolved)"),
                    |rec| {
                        format!(
                            "record:{} · {} · seq {}",
                            rec.record.id, rec.record.source.adapter, rec.record.seq
                        )
                    },
                );
                let label = custom_label.map_or_else(|| format!("record:{id}"), ToOwned::to_owned);
                if present {
                    let _ = write!(
                        out,
                        "<a class=\"ts-ref\" href=\"#record-{id}\" data-target=\"record-{id}\" title=\"{}\">{}</a>",
                        escape_attr(&tooltip),
                        escape_html(&label)
                    );
                } else {
                    let _ = write!(
                        out,
                        "<span class=\"ts-ref ts-ref-missing\" title=\"{}\">{} (not expanded)</span>",
                        escape_attr(&tooltip),
                        escape_html(&label)
                    );
                }
            }
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "card header + role dispatch + attachments keep item rendering cohesive"
    )]
    fn emit_trace_item(&mut self, node: &TraceItemNode, out: &mut String) {
        let dom_id = self.item_dom_id(node.id);
        let Some(item) = self.ctx.items.get(&node.id) else {
            let _ = writeln!(
                out,
                "<div class=\"ts-banner ts-banner-err\" id=\"{}\">Missing item_id {}</div>",
                escape_attr(&dom_id),
                node.id
            );
            return;
        };

        let open_attr = if node.open { " open" } else { "" };
        let label = node
            .label
            .clone()
            .unwrap_or_else(|| default_item_label(item));
        let sess_color = session_color(&item.session.native_id);
        let ver_badge = item_verification_badge(item, self.ctx.records);

        let _ = writeln!(
            out,
            "<details class=\"ts-card\" id=\"{}\"{open_attr}>",
            escape_attr(&dom_id)
        );
        let _ = write!(out, "<summary>");
        let _ = write!(
            out,
            "<span class=\"ts-pill\">{}</span>",
            escape_html(&item.role)
        );
        let _ = write!(
            out,
            "<span class=\"ts-card-label\" title=\"{}\">{}</span>",
            escape_attr(&label),
            escape_html(&label)
        );
        let _ = write!(out, "<span class=\"ts-card-meta\">");
        let _ = write!(
            out,
            "<span class=\"ts-pill ts-pill-session\" style=\"--sess-color:{sess_color}\" title=\"{}:{}\"><span class=\"ts-dot\" style=\"background:{sess_color}\"></span>{} #{}</span>",
            escape_attr(&item.session.runtime),
            escape_attr(&item.session.native_id),
            escape_html(&item.session.runtime),
            item.session.session_id
        );
        if let Some(pos) = item.session_position {
            let _ = write!(out, "<span class=\"ts-pill\">loop {pos}</span>");
        }
        if item.evidence_strength != "structural" {
            let _ = write!(
                out,
                "<span class=\"ts-pill ts-pill-warn\">{}</span>",
                escape_html(&item.evidence_strength)
            );
        }
        if let Some(ts) = item.occurred_at {
            let _ = write!(
                out,
                "<time title=\"{}\">{}</time>",
                escape_attr(&TimezoneOffset::format_utc_iso(ts)),
                escape_html(&self.ctx.timezone.format_human(ts))
            );
        }
        let _ = write!(out, "<span class=\"ts-pill\">item:{}</span>", item.item_id);
        let _ = write!(out, "{ver_badge}");
        let _ = writeln!(out, "</span></summary>");

        out.push_str("<div class=\"ts-card-body\">");

        // Linked session pill for delegation / subagent roles.
        if let Some(linked) = item.linked_session_id {
            let _ = writeln!(
                out,
                "<div style=\"margin-bottom:8px\"><span class=\"ts-pill ts-pill-open\">session {} → session {}</span></div>",
                item.session.session_id, linked
            );
        }

        // Main role-aware body.
        match item.role.as_str() {
            "agent.tool_call" | "agent.tool_call.shell" => {
                self.emit_tool_call_body(item, node, out);
            }
            "tool.output" => {
                self.emit_standalone_tool_output_body(item, node, out);
            }
            "agent.reasoning" => {
                self.emit_text_block(
                    item.text.as_ref(),
                    item.record_ids.first().copied(),
                    node,
                    TextStyle::Reasoning,
                    out,
                );
            }
            _ => {
                self.emit_text_block(
                    item.text.as_ref(),
                    item.record_ids.first().copied(),
                    node,
                    TextStyle::Prose,
                    out,
                );
            }
        }

        // Inline images attached via supporting physical records when `has_images` is true.
        if item.has_images {
            self.emit_item_images(item, out);
        }

        // Explicit outputRecords fallback panels.
        for &rec_id in &node.output_records {
            self.emit_attached_output_record(rec_id, node, out);
        }

        out.push_str("</div>\n</details>\n");
    }

    fn emit_tool_call_body(&mut self, item: &ResolvedItem, node: &TraceItemNode, out: &mut String) {
        let tool_name = item
            .semantic_value
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or("tool");
        let workdir = item
            .semantic_value
            .get("working_directory")
            .and_then(Value::as_str);

        let command_or_args = extract_tool_command_or_args(&item.semantic_value);
        let mut header = format!("call: {tool_name}");
        if let Some(cwd) = workdir {
            let _ = write!(header, " · cwd: {cwd}");
        }
        let is_shell = item.role == "agent.tool_call.shell" || tool_name == "run_command";
        self.emit_code_block(
            &header,
            &command_or_args,
            is_shell,
            !is_shell,
            node.match_text.as_deref(),
            &node.highlight_lines,
            out,
        );

        if node.paired {
            for output in &item.paired_outputs {
                self.emit_paired_output_block(output, node, out);
            }
        }
    }

    fn emit_paired_output_block(
        &mut self,
        output: &ResolvedToolOutput,
        node: &TraceItemNode,
        out: &mut String,
    ) {
        let mut meta = format!("output (item:{})", output.item_id);
        if let Some(code) = output.exit_code {
            let _ = write!(meta, " · exit {code}");
        }
        if let Some(ms) = output.duration_ms {
            let _ = write!(meta, " · {ms} ms");
        }
        if output.failed == Some(true) {
            meta.push_str(" · FAILED");
        }
        if output.runtime_truncated == Some(true) {
            meta.push_str(" · runtime-truncated");
        }
        if output.evidence_strength != "structural" {
            let _ = write!(meta, " · {}", output.evidence_strength);
        }
        if let Some(text) = &output.text {
            if text.is_truncated() {
                emit_truncation_banner(text, output.record_ids.first().copied(), out);
            }
            self.emit_code_block(
                &meta,
                &text.text,
                true,
                false,
                node.match_text.as_deref(),
                &node.highlight_lines,
                out,
            );
        } else {
            let _ = writeln!(
                out,
                "<div class=\"ts-block\"><div class=\"ts-block-head\"><span>{}</span><span>(empty output)</span></div></div>",
                escape_html(&meta)
            );
        }
    }

    fn emit_standalone_tool_output_body(
        &mut self,
        item: &ResolvedItem,
        node: &TraceItemNode,
        out: &mut String,
    ) {
        let mut meta = format!("tool.output (item:{})", item.item_id);
        if let Some(code) = item.semantic_value.get("exit_code").and_then(Value::as_i64) {
            let _ = write!(meta, " · exit {code}");
        }
        if item.semantic_value.get("failed").and_then(Value::as_bool) == Some(true) {
            meta.push_str(" · FAILED");
        }
        if let Some(text) = &item.text {
            if text.is_truncated() {
                emit_truncation_banner(text, item.record_ids.first().copied(), out);
            }
            self.emit_code_block(
                &meta,
                &text.text,
                true,
                false,
                node.match_text.as_deref(),
                &node.highlight_lines,
                out,
            );
        } else {
            let _ = writeln!(
                out,
                "<div class=\"ts-block\"><div class=\"ts-block-head\"><span>{}</span><span>(no text)</span></div></div>",
                escape_html(&meta)
            );
        }
    }

    fn emit_text_block(
        &mut self,
        text: Option<&ResolvedText>,
        first_record_id: Option<i64>,
        node: &TraceItemNode,
        style: TextStyle,
        out: &mut String,
    ) {
        let Some(text) = text else {
            out.push_str("<div class=\"ts-prose\"><em>(no text body)</em></div>");
            return;
        };
        if text.is_truncated() {
            emit_truncation_banner(text, first_record_id, out);
        }
        if !self.consume_budget(text.text.len()) {
            let _ = writeln!(
                out,
                "<div class=\"ts-banner\">Condensed due to --max-page-bytes ({} bytes omitted).</div>",
                text.text.len()
            );
            return;
        }
        if node.match_text.is_some() || !node.highlight_lines.is_empty() {
            self.emit_code_block(
                "text",
                &text.text,
                false,
                true,
                node.match_text.as_deref(),
                &node.highlight_lines,
                out,
            );
            return;
        }
        match style {
            TextStyle::Prose => {
                let mut rendered = String::new();
                let opts = Options::ENABLE_TABLES
                    | Options::ENABLE_STRIKETHROUGH
                    | Options::ENABLE_TASKLISTS;
                pulldown_cmark::html::push_html(&mut rendered, Parser::new_ext(&text.text, opts));
                let _ = writeln!(out, "<div class=\"ts-prose\">{rendered}</div>");
            }
            TextStyle::Reasoning => {
                let _ = writeln!(
                    out,
                    "<div class=\"ts-reasoning\">{}</div>",
                    escape_html(&text.text)
                );
            }
        }
    }

    fn emit_item_images(&mut self, item: &ResolvedItem, out: &mut String) {
        let mut imgs = Vec::new();
        for &rec_id in &item.record_ids {
            if let Some(rec) = self.ctx.records.get(&rec_id) {
                imgs.extend(rec.images.iter());
            }
        }
        if imgs.is_empty() {
            return;
        }
        out.push_str("<div class=\"ts-images\">");
        for img in imgs {
            if self.consume_budget(img.data_uri.len()) {
                let _ = write!(
                    out,
                    "<img src=\"{}\" alt=\"inline trace image ({})\" loading=\"lazy\">",
                    escape_attr(&img.data_uri),
                    escape_attr(&img.media_type)
                );
            }
        }
        out.push_str("</div>");
    }

    fn emit_attached_output_record(
        &mut self,
        record_id: i64,
        node: &TraceItemNode,
        out: &mut String,
    ) {
        let Some(rec) = self.ctx.records.get(&record_id) else {
            let _ = writeln!(
                out,
                "<div class=\"ts-banner ts-banner-err\">Attached outputRecord {record_id} not found</div>"
            );
            return;
        };
        let default_pointer = rec
            .payload_json
            .as_ref()
            .and_then(|json| json.pointer("/content"))
            .map(|_| "/content");
        let (title, body, is_json) = extract_record_display(rec, default_pointer);
        let header = format!("output record:{record_id} ({title})");
        self.emit_code_block(
            &header,
            &body,
            !is_json,
            is_json,
            node.match_text.as_deref(),
            &node.highlight_lines,
            out,
        );
    }

    fn emit_trace_record(&mut self, node: &TraceRecordNode, out: &mut String) {
        let dom_id = self.record_dom_id(node.id);
        let Some(rec) = self.ctx.records.get(&node.id) else {
            let _ = writeln!(
                out,
                "<div class=\"ts-banner ts-banner-err\" id=\"{}\">Missing record_id {}</div>",
                escape_attr(&dom_id),
                node.id
            );
            return;
        };

        let open_attr = if node.open { " open" } else { "" };
        let label = node.label.clone().unwrap_or_else(|| match &node.pointer {
            Some(ptr) => format!("record:{} {}", rec.record.id, ptr),
            None => format!("record:{} (seq {})", rec.record.id, rec.record.seq),
        });
        let ver_badge = record_verification_badge(rec);

        let _ = writeln!(
            out,
            "<details class=\"ts-card\" id=\"{}\"{open_attr}>",
            escape_attr(&dom_id)
        );
        let _ = write!(out, "<summary>");
        let _ = write!(out, "<span class=\"ts-pill\">record</span>");
        let _ = write!(
            out,
            "<span class=\"ts-card-label\" title=\"{}\">{}</span>",
            escape_attr(&label),
            escape_html(&label)
        );
        let _ = write!(out, "<span class=\"ts-card-meta\">");
        let _ = write!(
            out,
            "<span class=\"ts-pill\">{}</span>",
            escape_html(&rec.record.source.adapter)
        );
        if let Some(status) = rec
            .payload_json
            .as_ref()
            .and_then(|v| v.get("status"))
            .and_then(Value::as_str)
            && status == "RUNNING"
        {
            let _ = write!(
                out,
                "<span class=\"ts-pill ts-pill-warn\">status at index time: RUNNING</span>"
            );
        }
        if let Some(ts) = rec.occurred_at {
            let _ = write!(
                out,
                "<time title=\"{}\">{}</time>",
                escape_attr(&TimezoneOffset::format_utc_iso(ts)),
                escape_html(&self.ctx.timezone.format_human(ts))
            );
        }
        let _ = write!(
            out,
            "<span class=\"ts-pill\" title=\"{} [offset {}, {} bytes]\">record:{}</span>",
            escape_attr(&rec.record.source.uri),
            rec.record.byte_offset,
            rec.record.byte_length,
            rec.record.id
        );
        let _ = write!(out, "{ver_badge}");
        let _ = writeln!(out, "</span></summary>");

        out.push_str("<div class=\"ts-card-body\">");
        let (subtitle, body, is_json) = extract_record_display(rec, node.pointer.as_deref());
        let head = format!(
            "{} · seq {} · {} bytes · {subtitle}",
            basename(&rec.record.source.uri),
            rec.record.seq,
            rec.record.byte_length
        );
        self.emit_code_block(
            &head,
            &body,
            !is_json,
            is_json,
            node.match_text.as_deref(),
            &node.highlight_lines,
            out,
        );
        if !rec.images.is_empty() {
            out.push_str("<div class=\"ts-images\">");
            for img in &rec.images {
                if self.consume_budget(img.data_uri.len()) {
                    let _ = write!(
                        out,
                        "<img src=\"{}\" alt=\"inline record image ({})\" loading=\"lazy\">",
                        escape_attr(&img.data_uri),
                        escape_attr(&img.media_type)
                    );
                }
            }
            out.push_str("</div>");
        }
        out.push_str("</div>\n</details>\n");
    }

    fn emit_trace_table(&mut self, node: &TraceTableNode, out: &mut String) {
        let Some(resolved) = self.ctx.tables.get(self.table_cursor) else {
            return;
        };
        self.table_cursor += 1;
        let open_attr = if node.open { " open" } else { "" };
        let label = node
            .label
            .clone()
            .unwrap_or_else(|| format!("template: {}", resolved.template));
        let row_count = resolved.report.rows.len();

        let _ = writeln!(out, "<details class=\"ts-card\"{open_attr}>");
        let _ = write!(out, "<summary>");
        let _ = write!(out, "<span class=\"ts-pill ts-pill-open\">table</span>");
        let _ = write!(
            out,
            "<span class=\"ts-card-label\">{}</span>",
            escape_html(&label)
        );
        let _ = write!(
            out,
            "<span class=\"ts-card-meta\"><span class=\"ts-pill\">{}</span><span class=\"ts-pill\">{} rows{}</span></span>",
            escape_html(&resolved.template),
            row_count,
            if resolved.report.complete {
                ""
            } else {
                " (truncated)"
            }
        );
        out.push_str("</summary>\n<div class=\"ts-card-body\">");

        if !resolved.report.complete {
            let _ = writeln!(
                out,
                "<div class=\"ts-banner\">Query result reached limit ({row_count} rows shown); full dataset may contain additional rows.</div>"
            );
        }

        if resolved.report.rows.is_empty() {
            out.push_str("<div class=\"ts-prose\"><em>(0 rows returned)</em></div>");
        } else {
            out.push_str("<div class=\"ts-table-wrap\"><table><thead><tr>");
            for col in &resolved.report.columns {
                let _ = write!(out, "<th>{}</th>", escape_html(col));
            }
            out.push_str("</tr></thead><tbody>");
            for row in &resolved.report.rows {
                out.push_str("<tr>");
                for col in &resolved.report.columns {
                    let cell = row.get(col).map(format_table_cell).unwrap_or_default();
                    if self.consume_budget(cell.len()) {
                        let _ = write!(out, "<td>{}</td>", escape_html(&cell));
                    } else {
                        out.push_str("<td>…</td>");
                    }
                }
                out.push_str("</tr>");
            }
            out.push_str("</tbody></table></div>");
        }
        out.push_str("</div>\n</details>\n");
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "code block emitter accepts presentation flags alongside highlight selectors"
    )]
    fn emit_code_block(
        &mut self,
        header: &str,
        content: &str,
        terminal: bool,
        allow_wrap_toggle: bool,
        match_text: Option<&str>,
        highlight_lines: &[LineRange],
        out: &mut String,
    ) {
        if !self.consume_budget(content.len()) {
            let _ = writeln!(
                out,
                "<div class=\"ts-banner\">Condensed {} bytes due to --max-page-bytes.</div>",
                content.len()
            );
            return;
        }
        let block_id = self.next_block_id("code");
        let lines_class = if terminal {
            "ts-lines ts-term"
        } else if allow_wrap_toggle {
            "ts-lines ts-wrap"
        } else {
            "ts-lines"
        };

        let _ = writeln!(out, "<div class=\"ts-block\">");
        let _ = write!(
            out,
            "<div class=\"ts-block-head\"><span>{}</span><span class=\"ts-block-actions\">",
            escape_html(header)
        );
        if allow_wrap_toggle {
            let _ = write!(
                out,
                "<button type=\"button\" class=\"ts-mini-btn\" data-wrap-target=\"{block_id}\">No wrap</button>"
            );
        }
        let _ = write!(
            out,
            "<button type=\"button\" class=\"ts-mini-btn\" data-copy-target=\"{block_id}\">Copy</button></span></div>"
        );
        let _ = write!(
            out,
            "<div class=\"{lines_class}\" id=\"{block_id}\" data-raw-text=\"{}\">",
            escape_attr(content)
        );

        for (idx, line) in content.split('\n').enumerate() {
            let line_no = idx + 1;
            let in_range = highlight_lines
                .iter()
                .any(|range| line_no >= range.start && line_no <= range.end);
            let has_match =
                match_text.is_some_and(|needle| !needle.is_empty() && line.contains(needle));
            let row_class = if in_range || has_match {
                "ts-line ts-line-hl"
            } else {
                "ts-line"
            };
            let rendered_line = match match_text {
                Some(needle) if !needle.is_empty() => highlight_substring(line, needle),
                _ => escape_html(line),
            };
            let _ = write!(
                out,
                "<div class=\"{row_class}\"><span class=\"ts-line-num\">{line_no}</span><span class=\"ts-line-code\">{rendered_line}</span></div>"
            );
        }
        out.push_str("</div></div>\n");
    }
}

#[derive(Clone, Copy)]
enum TextStyle {
    Prose,
    Reasoning,
}

fn emit_header(doc: &mut String, ctx: &RenderContext<'_>, ver: &VerificationSummary) {
    let _ = writeln!(
        doc,
        "<header class=\"ts-header\"><div class=\"ts-header-inner\">"
    );
    let _ = writeln!(doc, "<div class=\"ts-title-group\">");
    let _ = writeln!(doc, "<h1>{}</h1>", escape_html(ctx.title));
    if let Some(subtitle) = ctx.subtitle {
        let _ = writeln!(
            doc,
            "<p class=\"ts-subtitle\">{}</p>",
            escape_html(subtitle)
        );
    }
    let _ = write!(doc, "<div class=\"ts-meta-row\">");
    if let Some(author) = ctx.author {
        let _ = write!(doc, "<span>Author: {}</span>", escape_html(author));
    }
    if let Some(ts) = ctx.rendered_at_ms {
        let _ = write!(
            doc,
            "<span title=\"{}\">Rendered: {} ({})</span>",
            escape_attr(&TimezoneOffset::format_utc_iso(ts)),
            escape_html(&ctx.timezone.format_human(ts)),
            escape_html(&ctx.timezone.label())
        );
    }
    let unverified = ver.total_cited.saturating_sub(ver.verified);
    let badge_class = if ver.total_cited == 0 {
        "ts-pill"
    } else if unverified == 0 {
        "ts-pill ts-pill-ok"
    } else if ver.hash_mismatch > 0 {
        "ts-pill ts-pill-err"
    } else {
        "ts-pill ts-pill-warn"
    };
    let badge_text = if unverified == 0 {
        format!("{}/{} verified ✓", ver.verified, ver.total_cited)
    } else {
        format!(
            "{}/{} verified · {} unverified",
            ver.verified, ver.total_cited, unverified
        )
    };
    let _ = write!(doc, "<span class=\"{badge_class}\">{badge_text}</span>");
    let _ = writeln!(doc, "</div></div>");
    let _ = writeln!(
        doc,
        "<div class=\"ts-toolbar\"><button type=\"button\" class=\"ts-btn\" id=\"ts-expand-all\">Expand all</button><button type=\"button\" class=\"ts-btn\" id=\"ts-collapse-all\">Collapse all</button><button type=\"button\" class=\"ts-btn\" id=\"ts-theme-toggle\">Theme: auto</button></div>"
    );
    let _ = writeln!(doc, "</div></header>");
}

fn emit_toc(doc: &mut String, claims: &[ClaimTocEntry], headings: &[HeadingEntry]) {
    let _ = writeln!(doc, "<aside class=\"ts-toc\">");
    if !claims.is_empty() {
        let _ = writeln!(doc, "<div class=\"ts-toc-title\">Claims</div><ul>");
        for claim in claims {
            let dot_color = match claim.status {
                ClaimStatus::Confirmed => "var(--ok)",
                ClaimStatus::Refuted => "var(--refuted)",
                ClaimStatus::Warning => "var(--warn)",
                ClaimStatus::Open => "var(--open-c)",
            };
            let _ = writeln!(
                doc,
                "<li><a href=\"#{}\"><span class=\"ts-dot\" style=\"background:{dot_color}\"></span><span>{}</span></a></li>",
                escape_attr(&claim.id),
                escape_html(&claim.title)
            );
        }
        let _ = writeln!(doc, "</ul>");
    }
    if !headings.is_empty() {
        let _ = writeln!(doc, "<div class=\"ts-toc-title\">Outline</div><ul>");
        for h in headings {
            let cls = if h.level >= 3 {
                " class=\"ts-toc-h3\""
            } else {
                ""
            };
            let _ = writeln!(
                doc,
                "<li{cls}><a href=\"#{}\">{}</a></li>",
                escape_attr(&h.id),
                escape_html(&h.text)
            );
        }
        let _ = writeln!(doc, "</ul>");
    }
    let _ = writeln!(doc, "</aside>");
}

fn emit_sessions_legend(doc: &mut String, sessions: &BTreeMap<i64, SessionSummary>) {
    let _ = write!(
        doc,
        "<div class=\"ts-sessions-bar\"><strong>Sessions ({})</strong>",
        sessions.len()
    );
    for session in sessions.values() {
        let color = session_color(&session.native_id);
        let short_native = short_id(&session.native_id);
        let title = session.working_directory.as_deref().map_or_else(
            || format!("{}:{}", session.runtime, session.native_id),
            |cwd| format!("{}:{} · {}", session.runtime, session.native_id, cwd),
        );
        let _ = write!(
            doc,
            "<span class=\"ts-pill ts-pill-session\" style=\"--sess-color:{color}\" title=\"{}\"><span class=\"ts-dot\" style=\"background:{color}\"></span>{} #{} ({})</span>",
            escape_attr(&title),
            escape_html(&session.runtime),
            session.session_id,
            escape_html(&short_native)
        );
    }
    let _ = writeln!(doc, "</div>");
}

fn emit_unverified_section(doc: &mut String, unverified: &[(&ResolvedRecord, &str)]) {
    let _ = writeln!(
        doc,
        "<details class=\"ts-fold\"><summary><span>Unverified evidence ({})</span><span class=\"ts-pill ts-pill-warn\">audit notice</span></summary><div class=\"ts-fold-body\"><table><thead><tr><th>Record</th><th>Status</th><th>Source</th></tr></thead><tbody>",
        unverified.len()
    );
    for (rec, status) in unverified {
        let _ = writeln!(
            doc,
            "<tr><td>record:{}</td><td>{}</td><td><code>{}</code></td></tr>",
            rec.record.id,
            escape_html(status),
            escape_html(&rec.record.source.uri)
        );
    }
    let _ = writeln!(doc, "</tbody></table></div></details>");
}

fn emit_provenance_footer(doc: &mut String, manifest: &ProvenanceManifest) {
    let json = serde_json::to_string_pretty(manifest).unwrap_or_else(|_| "{}".to_owned());
    let _ = writeln!(
        doc,
        "<footer class=\"ts-provenance\"><details class=\"ts-fold\"><summary><span>Provenance manifest (trace-index v{} · {} sessions · {} items · {} records)</span><span class=\"ts-pill\">JSON</span></summary><div class=\"ts-fold-body\"><pre class=\"ts-manifest-pre\"><code>{}</code></pre></div></details></footer>",
        manifest.tool_version,
        manifest.sessions.len(),
        manifest.items.len(),
        manifest.records.len(),
        escape_html(&json)
    );
}

fn emit_truncation_banner(text: &ResolvedText, first_record_id: Option<i64>, out: &mut String) {
    let hint = first_record_id.map_or_else(String::new, |rec_id| {
        format!(
            " — use &lt;TraceRecord id={{{rec_id}}} pointer=\"...\" /&gt; for full physical source"
        )
    });
    let _ = writeln!(
        out,
        "<div class=\"ts-banner\">Published {} of {} bytes (truncated by indexing policy){hint}.</div>",
        text.published_bytes, text.full_bytes
    );
}

fn collect_card_presence(nodes: &[Node], items: &mut BTreeSet<i64>, records: &mut BTreeSet<i64>) {
    for node in nodes {
        match node {
            Node::TraceItem(item) => {
                items.insert(item.id);
            }
            Node::TraceRecord(record) => {
                records.insert(record.id);
            }
            Node::Claim(claim) => collect_card_presence(&claim.children, items, records),
            Node::Fold(fold) => collect_card_presence(&fold.children, items, records),
            Node::Html(_) | Node::TraceRef(_) | Node::TraceContext(_) | Node::TraceTable(_) => {}
        }
    }
}

fn summarize_verification(
    records: &BTreeMap<i64, ResolvedRecord>,
) -> (VerificationSummary, Vec<(&ResolvedRecord, &str)>) {
    let mut summary = VerificationSummary {
        verified: 0,
        total_cited: records.len(),
        missing_source: 0,
        hash_mismatch: 0,
        source_short: 0,
        skipped: 0,
    };
    let mut unverified = Vec::new();
    for rec in records.values() {
        let status = rec
            .verification
            .as_ref()
            .map_or("skipped", |ver| ver.status.as_str());
        match status {
            "verified" => summary.verified += 1,
            "source_missing" => {
                summary.missing_source += 1;
                unverified.push((rec, status));
            }
            "hash_mismatch" => {
                summary.hash_mismatch += 1;
                unverified.push((rec, status));
            }
            "source_short" => {
                summary.source_short += 1;
                unverified.push((rec, status));
            }
            _ => {
                summary.skipped += 1;
                unverified.push((rec, status));
            }
        }
    }
    (summary, unverified)
}

fn collect_sessions(items: &BTreeMap<i64, ResolvedItem>) -> BTreeMap<i64, SessionSummary> {
    let mut sessions = BTreeMap::new();
    for item in items.values() {
        sessions
            .entry(item.session.session_id)
            .or_insert_with(|| item.session.clone());
    }
    sessions
}

fn build_manifest(
    ctx: &RenderContext<'_>,
    verification: &VerificationSummary,
    sessions: &BTreeMap<i64, SessionSummary>,
) -> ProvenanceManifest {
    let items = ctx
        .items
        .iter()
        .map(|(&id, item)| {
            (
                id,
                ManifestItemEntry {
                    item_id: item.item_id,
                    session_id: item.session.session_id,
                    runtime: item.session.runtime.clone(),
                    native_id: item.session.native_id.clone(),
                    role: item.role.clone(),
                    evidence_strength: item.evidence_strength.clone(),
                    record_ids: item.record_ids.clone(),
                    occurred_at_utc: item.occurred_at.map(TimezoneOffset::format_utc_iso),
                    text_published_bytes: item.text.as_ref().map(|t| t.published_bytes),
                    text_full_bytes: item.text.as_ref().map(|t| t.full_bytes),
                },
            )
        })
        .collect();

    let records = ctx
        .records
        .iter()
        .map(|(&id, rec)| {
            let status = rec
                .verification
                .as_ref()
                .map_or("skipped", |v| v.status.as_str())
                .to_owned();
            (
                id,
                ManifestRecordEntry {
                    record_id: rec.record.id,
                    runtime: rec.record.source.adapter.clone(),
                    source_locator: rec.record.source.uri.clone(),
                    source_position: rec.record.seq,
                    byte_offset: rec.record.byte_offset,
                    byte_length: rec.record.byte_length,
                    blake3_fingerprint: rec.record.raw_hash.clone(),
                    verification_status: status,
                },
            )
        })
        .collect();

    let tables = ctx
        .tables
        .iter()
        .map(|table| ManifestTableEntry {
            template: table.template.clone(),
            params: table.params.clone(),
            sql: table.sql.clone(),
            row_count: table.report.rows.len(),
            complete: table.report.complete,
        })
        .collect();

    ProvenanceManifest {
        schema_version: 1,
        tool_version: env!("CARGO_PKG_VERSION"),
        rendered_at: ctx.rendered_at_ms.map(|ms| ctx.timezone.format_iso(ms)),
        timezone: ctx.timezone.label(),
        index: ctx.index.clone(),
        verification: verification.clone(),
        sessions: sessions.clone(),
        items,
        records,
        tables,
    }
}

fn item_verification_badge(
    item: &ResolvedItem,
    records: &BTreeMap<i64, ResolvedRecord>,
) -> &'static str {
    let mut any = false;
    let mut all_verified = true;
    let mut any_mismatch = false;
    for &rec_id in &item.record_ids {
        if let Some(rec) = records.get(&rec_id) {
            any = true;
            match rec.verification.as_ref().map(|v| v.status.as_str()) {
                Some("verified") => {}
                Some("hash_mismatch") => {
                    all_verified = false;
                    any_mismatch = true;
                }
                _ => all_verified = false,
            }
        }
    }
    if !any {
        "<span class=\"ts-pill\">unverified</span>"
    } else if all_verified {
        "<span class=\"ts-pill ts-pill-ok\">verified ✓</span>"
    } else if any_mismatch {
        "<span class=\"ts-pill ts-pill-err\">hash mismatch</span>"
    } else {
        "<span class=\"ts-pill ts-pill-warn\">unverified</span>"
    }
}

fn record_verification_badge(rec: &ResolvedRecord) -> &'static str {
    match rec.verification.as_ref().map(|v| v.status.as_str()) {
        Some("verified") => "<span class=\"ts-pill ts-pill-ok\">verified ✓</span>",
        Some("hash_mismatch") => "<span class=\"ts-pill ts-pill-err\">hash mismatch</span>",
        Some("source_missing") => "<span class=\"ts-pill ts-pill-warn\">source missing</span>",
        Some("source_short") => "<span class=\"ts-pill ts-pill-warn\">source short</span>",
        _ => "<span class=\"ts-pill\">unverified</span>",
    }
}

fn extract_tool_command_or_args(value: &Value) -> String {
    if let Some(args) = value.get("arguments") {
        if let Some(cmd) = args
            .get("CommandLine")
            .or_else(|| args.get("command"))
            .or_else(|| args.get("cmd"))
            .and_then(Value::as_str)
        {
            return format!("$ {cmd}");
        }
        return serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
    }
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn extract_record_display(rec: &ResolvedRecord, pointer: Option<&str>) -> (String, String, bool) {
    if let Some(json) = &rec.payload_json {
        if let Some(ptr) = pointer {
            if let Some(target) = json.pointer(ptr) {
                return match target {
                    Value::String(text) => (ptr.to_owned(), text.clone(), false),
                    other => (
                        ptr.to_owned(),
                        serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
                        true,
                    ),
                };
            }
            return (
                format!("pointer {ptr} not found"),
                serde_json::to_string_pretty(json).unwrap_or_else(|_| json.to_string()),
                true,
            );
        }
        return (
            "json".to_owned(),
            serde_json::to_string_pretty(json).unwrap_or_else(|_| json.to_string()),
            true,
        );
    }
    if let Some(raw) = &rec.payload_text {
        return ("raw".to_owned(), raw.clone(), false);
    }
    let reason = rec
        .verification
        .as_ref()
        .map_or("source not read", |v| v.status.as_str());
    (
        reason.to_owned(),
        format!("(physical payload unavailable: {reason})"),
        false,
    )
}

fn default_item_label(item: &ResolvedItem) -> String {
    match item.role.as_str() {
        "agent.tool_call" | "agent.tool_call.shell" => {
            let name = item
                .semantic_value
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            if let Some(cmd) = item
                .semantic_value
                .get("arguments")
                .and_then(|a| {
                    a.get("CommandLine")
                        .or_else(|| a.get("command"))
                        .or_else(|| a.get("cmd"))
                })
                .and_then(Value::as_str)
            {
                return format!("$ {}", truncate_preview(cmd, 80));
            }
            format!("{name}(...)")
        }
        _ => item.text.as_ref().map_or_else(
            || format!("{} #{}", item.role, item.item_id),
            |t| truncate_preview(&t.text, 80),
        ),
    }
}

fn short_role_label(item: &ResolvedItem) -> String {
    if matches!(
        item.role.as_str(),
        "agent.tool_call" | "agent.tool_call.shell"
    ) && let Some(name) = item.semantic_value.get("tool_name").and_then(Value::as_str)
    {
        return name.to_owned();
    }
    item.role.clone()
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let first_line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or(text)
        .trim();
    let mut out = String::new();
    for (idx, ch) in first_line.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn session_color(native_id: &str) -> &'static str {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in native_id.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let idx = usize::try_from(hash % (SESSION_PALETTE.len() as u64)).unwrap_or(0);
    SESSION_PALETTE[idx]
}

fn short_id(id: &str) -> String {
    if id.len() <= 12 {
        id.to_owned()
    } else {
        format!("{}…", &id[..8])
    }
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn format_table_cell(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn highlight_substring(line: &str, needle: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find(needle) {
        out.push_str(&escape_html(&rest[..pos]));
        out.push_str("<mark class=\"ts-mark\">");
        out.push_str(&escape_html(&rest[pos..pos + needle.len()]));
        out.push_str("</mark>");
        rest = &rest[pos + needle.len()..];
    }
    out.push_str(&escape_html(rest));
    out
}

/// Escapes `</` and JS line separators so embedding JSON inside
/// `<script type="application/json">` always produces valid HTML.
fn escape_json_for_script(json: &str) -> String {
    json.replace("</", "<\\/")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}
