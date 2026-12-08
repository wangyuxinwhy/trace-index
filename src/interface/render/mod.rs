//! `trace-index render` (`traceshow`) compiler entry point.
//!
//! Compiles a `traceshow`-flavored Markdown document into a single-file,
//! offline-readable interactive HTML report backed by verified read-only facts
//! from `trace-index`, or scaffolds a starter report from an indexed Session.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::interface::query::QueryBudget;
use crate::interface::template::{self, TemplateRegistry};
use crate::query::evidence::{
    DEFAULT_MAX_ASSET_BYTES, DEFAULT_MAX_RECORD_READ_BYTES, EvidenceResolver, ResolvedItem,
};
use crate::storage::db::Store;

pub(crate) mod html;
pub(crate) mod parse;
pub(crate) mod time;

use html::{ProvenanceManifest, RenderContext, ResolvedTable, VerificationSummary, render_html};
use parse::{
    ContextMode, Diagnostic, DiagnosticLevel, FoldNode, Node, RefTarget, TraceContextNode,
    TraceItemNode, TraceTableNode, parse_document,
};
use time::{TimezoneOffset, current_render_timestamp_ms};

/// Stable capability ID registered in `schema capabilities` and
/// `release/changes.json`.
pub(crate) const CAPABILITY_ID: &str = "render";

pub(crate) const DEFAULT_CONTEXT_LIMIT: usize = 40;
pub(crate) const DEFAULT_MAX_PAGE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors independent CLI switches validated by Clap"
)]
pub(crate) struct RenderOptions {
    pub(crate) input: Option<PathBuf>,
    pub(crate) from_session: Option<i64>,
    pub(crate) output: Option<PathBuf>,
    pub(crate) force: bool,
    pub(crate) check: bool,
    pub(crate) strict: bool,
    pub(crate) open: bool,
    pub(crate) title: Option<String>,
    pub(crate) timezone: Option<String>,
    pub(crate) no_verify: bool,
    pub(crate) no_timestamp: bool,
    pub(crate) manifest: Option<PathBuf>,
    pub(crate) limit: usize,
    pub(crate) max_page_bytes: usize,
    pub(crate) config_path: PathBuf,
}

#[derive(Debug, Serialize)]
pub(crate) struct CheckReport {
    pub(crate) valid: bool,
    pub(crate) items_cited: usize,
    pub(crate) records_cited: usize,
    pub(crate) tables_cited: usize,
    pub(crate) errors: Vec<Diagnostic>,
    pub(crate) warnings: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RenderReport {
    pub(crate) output_path: String,
    pub(crate) bytes: usize,
    pub(crate) sessions_referenced: usize,
    pub(crate) items_resolved: usize,
    pub(crate) records_resolved: usize,
    pub(crate) tables_rendered: usize,
    pub(crate) verification: VerificationSummary,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) manifest_path: Option<String>,
    pub(crate) page_budget_truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) warnings: Vec<Diagnostic>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ScaffoldReport {
    pub(crate) session_id: i64,
    pub(crate) output_path: String,
    pub(crate) items_included: usize,
    pub(crate) bytes: usize,
}

pub(crate) enum RenderOutcome {
    Check(CheckReport),
    Rendered {
        report: RenderReport,
        stdout_html: Option<String>,
    },
    Scaffolded {
        report: ScaffoldReport,
        stdout_mdx: Option<String>,
    },
}

/// Executes `trace-index render` in check, render, or `--from-session`
/// scaffold mode.
#[allow(
    clippy::too_many_lines,
    reason = "linear 4-stage render pipeline (parse -> resolve -> check -> emit)"
)]
pub(crate) fn execute(
    store: &Store,
    db_path: &Path,
    options: &RenderOptions,
) -> Result<RenderOutcome> {
    if let Some(session_id) = options.from_session {
        return scaffold_session(store, session_id, options);
    }

    let input_path = options
        .input
        .as_deref()
        .context("missing input document (pass <INPUT> or --from-session <SESSION_ID>)")?;
    let is_stdin = input_path == Path::new("-");
    let source = if is_stdin {
        read_stdin_utf8()?
    } else {
        fs::read_to_string(input_path)
            .with_context(|| format!("failed to read {}", input_path.display()))?
    };

    let mut parsed = parse_document(&source);
    let mut diagnostics = std::mem::take(&mut parsed.diagnostics);

    let tz_spec = options
        .timezone
        .as_deref()
        .or(parsed.frontmatter.timezone.as_deref())
        .unwrap_or("local");
    let timezone = TimezoneOffset::parse(tz_spec)?;

    let resolver = EvidenceResolver::new(store);

    // Stage 2a: Expand <TraceContext> macros into <Fold> + N <TraceItem> nodes.
    let expanded_nodes =
        expand_context_macros(&parsed.nodes, &resolver, options.limit, &mut diagnostics)?;

    // Stage 2b: Collect every referenced item_id, record_id, and <TraceTable>.
    let mut cited_items = BTreeSet::new();
    let mut cited_records = BTreeSet::new();
    let mut item_locations: Vec<(i64, usize, usize)> = Vec::new();
    let mut record_locations: Vec<(i64, usize, usize)> = Vec::new();
    let mut table_nodes = Vec::new();
    collect_references(
        &expanded_nodes,
        &mut cited_items,
        &mut cited_records,
        &mut item_locations,
        &mut record_locations,
        &mut table_nodes,
    );

    let item_ids_vec: Vec<i64> = cited_items.iter().copied().collect();
    let items_map = resolver.resolve_items(&item_ids_vec, true)?;

    for &(id, line, column) in &item_locations {
        if !items_map.contains_key(&id) {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("unknown item_id `{id}`"),
                hint: Some(
                    "Verify item_id with `trace-index query template run read-items`".to_owned(),
                ),
            });
        }
    }

    // Also include supporting record_ids of resolved items & paired outputs for verification.
    let mut all_record_ids = cited_records.clone();
    let mut payload_needed_records = BTreeSet::new();
    collect_payload_record_ids(&expanded_nodes, &mut payload_needed_records);
    for item in items_map.values() {
        for &rec_id in &item.record_ids {
            all_record_ids.insert(rec_id);
            if item.has_images {
                payload_needed_records.insert(rec_id);
            }
        }
        for output in &item.paired_outputs {
            for &rec_id in &output.record_ids {
                all_record_ids.insert(rec_id);
            }
        }
    }

    // In --check mode, do zero physical source file I/O (verify=false, capture=false).
    let do_verify = !options.check && !options.no_verify;
    let capture_payloads = !options.check && !payload_needed_records.is_empty();
    let all_record_vec: Vec<i64> = all_record_ids.iter().copied().collect();
    let mut records_map = if options.check {
        resolver.resolve_records(
            &all_record_vec,
            false,
            false,
            DEFAULT_MAX_RECORD_READ_BYTES,
            DEFAULT_MAX_ASSET_BYTES,
        )?
    } else if capture_payloads {
        // Resolve payload-bearing records with capture, and verification-only records without capture.
        let payload_vec: Vec<i64> = payload_needed_records.iter().copied().collect();
        let verify_only_vec: Vec<i64> = all_record_ids
            .difference(&payload_needed_records)
            .copied()
            .collect();
        let mut combined = resolver.resolve_records(
            &payload_vec,
            do_verify,
            true,
            DEFAULT_MAX_RECORD_READ_BYTES,
            DEFAULT_MAX_ASSET_BYTES,
        )?;
        let rest = resolver.resolve_records(
            &verify_only_vec,
            do_verify,
            false,
            DEFAULT_MAX_RECORD_READ_BYTES,
            DEFAULT_MAX_ASSET_BYTES,
        )?;
        combined.extend(rest);
        combined
    } else {
        resolver.resolve_records(
            &all_record_vec,
            do_verify,
            false,
            DEFAULT_MAX_RECORD_READ_BYTES,
            DEFAULT_MAX_ASSET_BYTES,
        )?
    };

    for &(id, line, column) in &record_locations {
        if !records_map.contains_key(&id) {
            diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line,
                column,
                message: format!("unknown record_id `{id}`"),
                hint: Some("Verify record_id against the public `records` relation".to_owned()),
            });
        }
    }

    // Validate & execute <TraceTable> templates.
    let mut resolved_tables = Vec::with_capacity(table_nodes.len());
    for table in &table_nodes {
        match execute_table_node(store, table, options.limit, &options.config_path) {
            Ok(table_out) => resolved_tables.push(table_out),
            Err(error) => diagnostics.push(Diagnostic {
                level: DiagnosticLevel::Error,
                line: table.line,
                column: table.column,
                message: format!("<TraceTable template=\"{}\">: {error:#}", table.template),
                hint: Some(
                    "Run `trace-index query template list` to see available templates".to_owned(),
                ),
            }),
        }
    }

    // Warn when a Claim or TraceRef cites an item/record not rendered as a card in the document.
    warn_unexpanded_refs(&expanded_nodes, &mut diagnostics);

    let (mut errors, mut warnings): (Vec<_>, Vec<_>) = diagnostics
        .into_iter()
        .partition(|d| d.level == DiagnosticLevel::Error);
    if options.strict {
        for mut warning in warnings.drain(..) {
            warning.level = DiagnosticLevel::Error;
            errors.push(warning);
        }
    }

    if options.check {
        return Ok(RenderOutcome::Check(CheckReport {
            valid: errors.is_empty(),
            items_cited: cited_items.len(),
            records_cited: cited_records.len(),
            tables_cited: table_nodes.len(),
            errors,
            warnings,
        }));
    }

    if !errors.is_empty() {
        let mut msg = format!("render failed with {} diagnostic error(s):\n", errors.len());
        for err in &errors {
            let _ = writeln!(msg, "  line {}:{}: {}", err.line, err.column, err.message);
            if let Some(hint) = &err.hint {
                let _ = writeln!(msg, "    hint: {hint}");
            }
        }
        bail!("{msg}");
    }

    // Ensure `<TraceRecord>` cards always have payloads captured even when `--no-verify` was set.
    if !do_verify && !payload_needed_records.is_empty() {
        let payload_vec: Vec<i64> = payload_needed_records.iter().copied().collect();
        let captured = resolver.resolve_records(
            &payload_vec,
            false,
            true,
            DEFAULT_MAX_RECORD_READ_BYTES,
            DEFAULT_MAX_ASSET_BYTES,
        )?;
        records_map.extend(captured);
    }

    let title = options
        .title
        .clone()
        .or(parsed.frontmatter.title.clone())
        .or(parsed.first_h1.clone())
        .unwrap_or_else(|| {
            if is_stdin {
                "Trace Report".to_owned()
            } else {
                input_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Trace Report")
                    .to_owned()
            }
        });

    let rendered_at_ms = (!options.no_timestamp).then(current_render_timestamp_ms);
    let index_identity = resolver.index_identity(db_path)?;

    let render_ctx = RenderContext {
        title: &title,
        subtitle: parsed.frontmatter.subtitle.as_deref(),
        author: parsed.frontmatter.author.as_deref(),
        theme: parsed.frontmatter.theme.as_deref(),
        timezone,
        rendered_at_ms,
        index: index_identity,
        headings: &parsed.headings,
        items: &items_map,
        records: &records_map,
        tables: &resolved_tables,
        max_page_bytes: options.max_page_bytes,
    };
    let rendered = render_html(&expanded_nodes, &render_ctx);

    let output_target = resolve_output_path(input_path, is_stdin, options.output.as_deref())?;
    let to_stdout = output_target == Path::new("-");

    let manifest_path = if let Some(path) = &options.manifest {
        write_manifest_sidecar(path, &rendered.manifest, options.force)?;
        Some(path.display().to_string())
    } else {
        None
    };

    let bytes = rendered.html.len();
    let report = RenderReport {
        output_path: if to_stdout {
            "-".to_owned()
        } else {
            output_target.display().to_string()
        },
        bytes,
        sessions_referenced: rendered.manifest.sessions.len(),
        items_resolved: items_map.len(),
        records_resolved: records_map.len(),
        tables_rendered: resolved_tables.len(),
        verification: rendered.manifest.verification,
        manifest_path,
        page_budget_truncated: rendered.page_budget_truncated,
        warnings,
    };

    if to_stdout {
        return Ok(RenderOutcome::Rendered {
            report,
            stdout_html: Some(rendered.html),
        });
    }

    write_output_file(&output_target, rendered.html.as_bytes(), options.force)?;
    if options.open {
        open_in_browser(&output_target)?;
    }

    Ok(RenderOutcome::Rendered {
        report,
        stdout_html: None,
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "builds complete TOML + Claim + Fold starter document in one pass"
)]
fn scaffold_session(
    store: &Store,
    session_id: i64,
    options: &RenderOptions,
) -> Result<RenderOutcome> {
    let resolver = EvidenceResolver::new(store);
    let Some(session) = resolver.resolve_session_summary(session_id)? else {
        bail!("unknown session_id `{session_id}`");
    };
    let item_ids = resolver
        .resolve_context_session(session_id, None, None, None, false, None, options.limit)?
        .unwrap_or_default();
    let items = resolver.resolve_items(&item_ids, true)?;

    // Collect paired tool.output IDs so we don't emit redundant standalone cards for them.
    let paired_output_ids: BTreeSet<i64> = items
        .values()
        .flat_map(|item| item.paired_outputs.iter().map(|out| out.item_id))
        .collect();

    let title = options.title.clone().unwrap_or_else(|| {
        session
            .name
            .clone()
            .unwrap_or_else(|| format!("{} Session {}", session.runtime, session.session_id))
    });
    let tz = options.timezone.as_deref().unwrap_or("local");

    let mut mdx = String::with_capacity(4096);
    let _ = writeln!(mdx, "+++");
    let _ = writeln!(mdx, "title = {title:?}");
    let _ = writeln!(
        mdx,
        "subtitle = {:?}",
        format!("{}:{}", session.runtime, session.native_id)
    );
    let _ = writeln!(mdx, "timezone = {tz:?}");
    let _ = writeln!(mdx, "+++\n");

    let _ = writeln!(mdx, "# {title}\n");
    let first_item = item_ids.first().copied();
    if let Some(first_id) = first_item {
        let _ = writeln!(
            mdx,
            "<Claim id=\"summary\" status=\"open\" title=\"Replace with your primary finding\" items={{[{first_id}]}}>"
        );
    } else {
        let _ = writeln!(
            mdx,
            "<Claim id=\"summary\" status=\"open\" title=\"Replace with your primary finding\">"
        );
    }
    let _ = writeln!(
        mdx,
        "Summarize the conclusion and supporting evidence here."
    );
    let _ = writeln!(mdx, "</Claim>\n");

    let mut by_loop: BTreeMap<Option<i64>, Vec<&ResolvedItem>> = BTreeMap::new();
    let mut included = 0_usize;
    for id in &item_ids {
        if paired_output_ids.contains(id) {
            continue;
        }
        if let Some(item) = items.get(id) {
            by_loop.entry(item.session_position).or_default().push(item);
            included += 1;
        }
    }

    for (loop_pos, loop_items) in by_loop {
        let fold_title = match loop_pos {
            Some(pos) => format!("Loop {pos} ({} items)", loop_items.len()),
            None => format!("Session items ({} items)", loop_items.len()),
        };
        let _ = writeln!(
            mdx,
            "<Fold title={:?} badge={:?} open={{false}}>",
            fold_title,
            format!("{} #{}", session.runtime, session.session_id)
        );
        for item in loop_items {
            let label = scaffold_item_label(item);
            let _ = writeln!(
                mdx,
                "<TraceItem id={{{}}} label={:?} />",
                item.item_id, label
            );
        }
        let _ = writeln!(mdx, "</Fold>\n");
    }

    let output_target = options
        .output
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("session-{session_id}.mdx")));
    let to_stdout = output_target == Path::new("-");
    let report = ScaffoldReport {
        session_id,
        output_path: if to_stdout {
            "-".to_owned()
        } else {
            output_target.display().to_string()
        },
        items_included: included,
        bytes: mdx.len(),
    };
    if to_stdout {
        return Ok(RenderOutcome::Scaffolded {
            report,
            stdout_mdx: Some(mdx),
        });
    }
    write_output_file(&output_target, mdx.as_bytes(), options.force)?;
    Ok(RenderOutcome::Scaffolded {
        report,
        stdout_mdx: None,
    })
}

fn scaffold_item_label(item: &ResolvedItem) -> String {
    if matches!(
        item.role.as_str(),
        "agent.tool_call" | "agent.tool_call.shell"
    ) && let Some(name) = item
        .semantic_value
        .get("tool_name")
        .and_then(serde_json::Value::as_str)
    {
        return format!("{name} (item {})", item.item_id);
    }
    if let Some(text) = &item.text {
        let first = text
            .text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        let preview: String = first.chars().take(60).collect();
        if !preview.is_empty() {
            return format!("{}: {preview}", item.role);
        }
    }
    format!("{} #{}", item.role, item.item_id)
}

fn expand_context_macros(
    nodes: &[Node],
    resolver: &EvidenceResolver<'_>,
    default_limit: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Vec<Node>> {
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        match node {
            Node::Claim(claim) => {
                let mut cloned = claim.clone();
                cloned.children =
                    expand_context_macros(&claim.children, resolver, default_limit, diagnostics)?;
                out.push(Node::Claim(cloned));
            }
            Node::Fold(fold) => {
                let mut cloned = fold.clone();
                cloned.children =
                    expand_context_macros(&fold.children, resolver, default_limit, diagnostics)?;
                out.push(Node::Fold(cloned));
            }
            Node::TraceContext(ctx_node) => {
                if let Some(expanded) =
                    expand_one_context(ctx_node, resolver, default_limit, diagnostics)?
                {
                    out.push(expanded);
                }
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

fn expand_one_context(
    node: &TraceContextNode,
    resolver: &EvidenceResolver<'_>,
    default_limit: usize,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Option<Node>> {
    let limit = node.limit.unwrap_or(default_limit).min(default_limit);
    let matched_ids = match node.mode {
        ContextMode::Around { item_id, window } => resolver.resolve_context_around(
            item_id,
            window,
            node.include_reasoning,
            node.roles.as_deref(),
            limit,
        )?,
        ContextMode::Session {
            session_id,
            loop_pos,
            from_loop,
            to_loop,
        } => resolver.resolve_context_session(
            session_id,
            loop_pos,
            from_loop,
            to_loop,
            node.include_reasoning,
            node.roles.as_deref(),
            limit,
        )?,
    };

    let Some(item_ids) = matched_ids else {
        let target = match node.mode {
            ContextMode::Around { item_id, .. } => format!("item_id `{item_id}`"),
            ContextMode::Session { session_id, .. } => format!("session_id `{session_id}`"),
        };
        diagnostics.push(Diagnostic {
            level: DiagnosticLevel::Error,
            line: node.line,
            column: node.column,
            message: format!("<TraceContext>: unknown {target}"),
            hint: None,
        });
        return Ok(None);
    };

    let default_title = match node.mode {
        ContextMode::Around { item_id, window } => {
            format!("Context around item:{item_id} (±{window})")
        }
        ContextMode::Session {
            session_id,
            loop_pos,
            ..
        } => match loop_pos {
            Some(pos) => format!("Session {session_id} · Loop {pos}"),
            None => format!("Session {session_id} context"),
        },
    };
    let children = item_ids
        .into_iter()
        .map(|id| {
            Node::TraceItem(TraceItemNode {
                line: node.line,
                column: node.column,
                id,
                label: None,
                open: false,
                paired: true,
                output_records: Vec::new(),
                match_text: None,
                highlight_lines: Vec::new(),
            })
        })
        .collect::<Vec<_>>();

    Ok(Some(Node::Fold(FoldNode {
        title: node.label.clone().unwrap_or(default_title),
        badge: Some(format!("{} items", children.len())),
        open: node.open,
        children,
    })))
}

fn collect_references(
    nodes: &[Node],
    items: &mut BTreeSet<i64>,
    records: &mut BTreeSet<i64>,
    item_locs: &mut Vec<(i64, usize, usize)>,
    record_locs: &mut Vec<(i64, usize, usize)>,
    tables: &mut Vec<TraceTableNode>,
) {
    for node in nodes {
        match node {
            Node::Claim(claim) => {
                for &id in &claim.items {
                    items.insert(id);
                    item_locs.push((id, claim.line, claim.column));
                }
                for &id in &claim.records {
                    records.insert(id);
                    record_locs.push((id, claim.line, claim.column));
                }
                collect_references(
                    &claim.children,
                    items,
                    records,
                    item_locs,
                    record_locs,
                    tables,
                );
            }
            Node::Fold(fold) => {
                collect_references(
                    &fold.children,
                    items,
                    records,
                    item_locs,
                    record_locs,
                    tables,
                );
            }
            Node::TraceItem(item) => {
                items.insert(item.id);
                item_locs.push((item.id, item.line, item.column));
                for &rec_id in &item.output_records {
                    records.insert(rec_id);
                    record_locs.push((rec_id, item.line, item.column));
                }
            }
            Node::TraceRecord(record) => {
                records.insert(record.id);
                record_locs.push((record.id, record.line, record.column));
            }
            Node::TraceRef(reference) => match reference.target {
                RefTarget::Item(id) => {
                    items.insert(id);
                    item_locs.push((id, reference.line, reference.column));
                }
                RefTarget::Record(id) => {
                    records.insert(id);
                    record_locs.push((id, reference.line, reference.column));
                }
            },
            Node::TraceTable(table) => tables.push(table.clone()),
            Node::Html(_) | Node::TraceContext(_) => {}
        }
    }
}

fn collect_payload_record_ids(nodes: &[Node], out: &mut BTreeSet<i64>) {
    for node in nodes {
        match node {
            Node::Claim(claim) => collect_payload_record_ids(&claim.children, out),
            Node::Fold(fold) => collect_payload_record_ids(&fold.children, out),
            Node::TraceItem(item) => out.extend(item.output_records.iter().copied()),
            Node::TraceRecord(record) => {
                out.insert(record.id);
            }
            Node::Html(_) | Node::TraceRef(_) | Node::TraceContext(_) | Node::TraceTable(_) => {}
        }
    }
}

fn warn_unexpanded_refs(nodes: &[Node], diagnostics: &mut Vec<Diagnostic>) {
    let mut item_cards = BTreeSet::new();
    let mut record_cards = BTreeSet::new();
    collect_card_ids(nodes, &mut item_cards, &mut record_cards);
    check_refs_against_cards(nodes, &item_cards, &record_cards, diagnostics);
}

fn collect_card_ids(nodes: &[Node], items: &mut BTreeSet<i64>, records: &mut BTreeSet<i64>) {
    for node in nodes {
        match node {
            Node::TraceItem(item) => {
                items.insert(item.id);
            }
            Node::TraceRecord(record) => {
                records.insert(record.id);
            }
            Node::Claim(claim) => collect_card_ids(&claim.children, items, records),
            Node::Fold(fold) => collect_card_ids(&fold.children, items, records),
            Node::Html(_) | Node::TraceRef(_) | Node::TraceContext(_) | Node::TraceTable(_) => {}
        }
    }
}

fn check_refs_against_cards(
    nodes: &[Node],
    item_cards: &BTreeSet<i64>,
    record_cards: &BTreeSet<i64>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    for node in nodes {
        match node {
            Node::Claim(claim) => {
                for &id in &claim.items {
                    if !item_cards.contains(&id) {
                        diagnostics.push(Diagnostic {
                            level: DiagnosticLevel::Warning,
                            line: claim.line,
                            column: claim.column,
                            message: format!(
                                "<Claim> references item:{id}, which has no `<TraceItem id={{{id}}} />` card in the document"
                            ),
                            hint: Some("Chip will display as `(not expanded)`".to_owned()),
                        });
                    }
                }
                for &id in &claim.records {
                    if !record_cards.contains(&id) {
                        diagnostics.push(Diagnostic {
                            level: DiagnosticLevel::Warning,
                            line: claim.line,
                            column: claim.column,
                            message: format!(
                                "<Claim> references record:{id}, which has no `<TraceRecord id={{{id}}} />` card in the document"
                            ),
                            hint: Some("Chip will display as `(not expanded)`".to_owned()),
                        });
                    }
                }
                check_refs_against_cards(&claim.children, item_cards, record_cards, diagnostics);
            }
            Node::Fold(fold) => {
                check_refs_against_cards(&fold.children, item_cards, record_cards, diagnostics);
            }
            Node::TraceRef(reference) => match reference.target {
                RefTarget::Item(id) if !item_cards.contains(&id) => {
                    diagnostics.push(Diagnostic {
                        level: DiagnosticLevel::Warning,
                        line: reference.line,
                        column: reference.column,
                        message: format!(
                            "<TraceRef> references item:{id}, which has no `<TraceItem id={{{id}}} />` card in the document"
                        ),
                        hint: Some("Chip will display as `(not expanded)`".to_owned()),
                    });
                }
                RefTarget::Record(id) if !record_cards.contains(&id) => {
                    diagnostics.push(Diagnostic {
                        level: DiagnosticLevel::Warning,
                        line: reference.line,
                        column: reference.column,
                        message: format!(
                            "<TraceRef> references record:{id}, which has no `<TraceRecord id={{{id}}} />` card in the document"
                        ),
                        hint: Some("Chip will display as `(not expanded)`".to_owned()),
                    });
                }
                _ => {}
            },
            Node::Html(_)
            | Node::TraceItem(_)
            | Node::TraceRecord(_)
            | Node::TraceContext(_)
            | Node::TraceTable(_) => {}
        }
    }
}

fn execute_table_node(
    store: &Store,
    table: &TraceTableNode,
    default_limit: usize,
    config_path: &Path,
) -> Result<ResolvedTable> {
    let registry = TemplateRegistry::load(config_path)?;
    let entry = registry.get(&table.template)?;
    let raw_params: Vec<String> = table
        .params
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let rendered = template::render_template(entry, store, &raw_params)?;
    let limit = table.limit.unwrap_or(default_limit);
    let budget = QueryBudget {
        limit,
        max_cell_bytes: 16 * 1024,
        max_output_bytes: 1024 * 1024,
        timeout: Duration::from_secs(10),
    };
    let execution = template::execute_template(entry, store, &raw_params, Some(limit), budget)?;
    Ok(ResolvedTable {
        template: table.template.clone(),
        params: table.params.clone(),
        sql: rendered.sql,
        report: execution.query,
    })
}

fn resolve_output_path(input: &Path, is_stdin: bool, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if is_stdin {
        bail!("rendering from stdin (`-`) requires an explicit `-o, --output <PATH>`");
    }
    Ok(input.with_extension("html"))
}

fn write_output_file(path: &Path, bytes: &[u8], force: bool) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    let mut file = options.open(path).with_context(|| {
        if !force && path.exists() {
            format!(
                "refusing to overwrite existing file {} (pass --force to overwrite)",
                path.display()
            )
        } else {
            format!("failed to create {}", path.display())
        }
    })?;
    file.write_all(bytes)
        .and_then(|()| file.flush())
        .with_context(|| format!("failed to write {}", path.display()))
}

fn write_manifest_sidecar(path: &Path, manifest: &ProvenanceManifest, force: bool) -> Result<()> {
    let json = serde_json::to_vec_pretty(manifest).context("failed to serialize manifest")?;
    write_output_file(path, &json, force)
}

fn open_in_browser(path: &Path) -> Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "cmd"
    } else {
        "xdg-open"
    };
    let mut command = Command::new(opener);
    if cfg!(target_os = "windows") {
        command.args(["/C", "start", ""]).arg(path);
    } else {
        command.arg(path);
    }
    let status = command
        .status()
        .with_context(|| format!("failed to launch `{opener}` for {}", path.display()))?;
    if !status.success() {
        bail!("`{opener}` exited with status {status}");
    }
    Ok(())
}

fn read_stdin_utf8() -> Result<String> {
    let mut bytes = Vec::new();
    io::Read::read_to_end(&mut io::stdin(), &mut bytes).context("failed to read stdin")?;
    String::from_utf8(bytes).context("stdin input is not valid UTF-8")
}
