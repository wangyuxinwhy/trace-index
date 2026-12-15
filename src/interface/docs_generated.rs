//! Renders documentation fragments from the CLI and domain declarations.
//!
//! Generated regions in `docs/` restate something Rust states first: the command
//! tree, public Relations, and persistence metrics. Keeping a
//! second hand-written copy allows an interface contract to drift silently.
//!
//! These are generated into the Markdown source because that is the durable
//! artifact readers inspect and `src/interface/docs.rs` embeds with `include_str!` for
//! `docs get`. Generating a presentation layer would leave the source contract
//! stale.
//!
//! To adopt a change: `UPDATE_DOCS=1 cargo test generated_documentation`.

use std::fmt::Write as _;

use clap::{Command as ClapCommand, CommandFactory};

use super::output::IndexPersistMetrics;
use crate::interface::cli::Cli;
use crate::storage::public_schema::PUBLIC_RELATIONS;

/// Opens a generated region. The text after the colon is addressed to whoever
/// finds a stale one, so it names the command that fixes it.
const BEGIN: &str = "<!-- generated: ";
const END: &str = "<!-- /generated -->";

struct Region {
    path: &'static str,
    name: &'static str,
    body: String,
}

/// clap keeps the trailing period from a doc comment; `--help` drops it.
fn about(command: &ClapCommand) -> String {
    command
        .get_about()
        .expect("every command declares a doc comment")
        .to_string()
        .trim_end_matches('.')
        .to_string()
}

fn cli_table() -> String {
    let root = Cli::command();
    let mut out = String::from("| Command | What it does |\n| --- | --- |\n");
    append_commands(&root, "", &mut out);
    out.trim_end().to_string()
}

fn append_commands(command: &clap::Command, prefix: &str, out: &mut String) {
    for child in command.get_subcommands().filter(|c| c.get_name() != "help") {
        let name = if prefix.is_empty() {
            child.get_name().to_owned()
        } else {
            format!("{prefix} {}", child.get_name())
        };
        let _ = writeln!(out, "| `{name}` | {} |", about(child));
        append_commands(child, &name, out);
    }
}

/// The first paragraph of a declaration's documentation, whitespace collapsed:
/// a wrapped doc comment is one sentence across several lines.
fn summary(description: &str) -> String {
    description
        .split("\n\n")
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn relation_list() -> String {
    let mut out = String::new();
    for relation in PUBLIC_RELATIONS {
        let _ = writeln!(
            out,
            "- `{}`: {}",
            relation.name,
            summary(relation.description)
        );
    }
    out.trim_end().to_string()
}

/// Every key `metrics.persist_ms` carries, in the order the JSON object
/// presents them — `serde_json` keeps a map sorted, so this is alphabetical
/// rather than declaration order.
///
/// Taken from the serialized shape rather than from a list written here, so a
/// site added to the struct cannot be missing from the contract that promises
/// all of them are named.
fn persist_sites() -> String {
    let value =
        serde_json::to_value(IndexPersistMetrics::default()).expect("persist metrics serialize");
    let keys: Vec<String> = value
        .as_object()
        .expect("a JSON object")
        .keys()
        .map(|key| format!("`{key}`"))
        .collect();
    keys.join(", ")
}

fn skill_version() -> String {
    format!(
        "> Version contract: written for `trace-index {}`. If `trace-index --version` differs, follow the installed binary's `--help` and refresh this skill with `trace-index docs get skill`.",
        env!("CARGO_PKG_VERSION")
    )
}

fn regions() -> Vec<Region> {
    vec![
        Region {
            path: "docs/reference/cli.md",
            name: "cli-table",
            body: cli_table(),
        },
        Region {
            path: "docs/reference/public-schema.md",
            name: "relation-list",
            body: relation_list(),
        },
        Region {
            path: "docs/reference/output-contract.md",
            name: "persist-sites",
            body: persist_sites(),
        },
        Region {
            path: ".agents/skills/trace-index/SKILL.md",
            name: "skill-version",
            body: skill_version(),
        },
    ]
}

/// Replaces the body between a region's markers, keeping everything else.
fn splice(markdown: &str, region: &Region) -> String {
    let open = format!("{BEGIN}{}", region.name);
    let start = markdown
        .find(&open)
        .unwrap_or_else(|| panic!("{}: no `{open}` marker", region.path));
    let Some(after_open) = markdown[start..]
        .find("-->")
        .map(|offset| start + offset + "-->".len())
    else {
        panic!("{}: unterminated `{open}` marker", region.path)
    };
    let Some(end) = markdown[after_open..]
        .find(END)
        .map(|offset| after_open + offset)
    else {
        panic!("{}: no `{END}` for `{}`", region.path, region.name)
    };
    format!(
        "{}\n\n{}\n\n{}",
        &markdown[..after_open],
        region.body,
        &markdown[end..]
    )
}

#[cfg(test)]
mod tests {
    use super::{Region, regions, splice};
    use crate::domain::SEMANTIC_ROLES;
    use std::fs;

    /// Resolved against the manifest directory rather than the working one:
    /// `cargo test` happens to run from the repository root, and a relative
    /// path would make that a requirement nobody wrote down.
    fn full(path: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(path)
    }

    fn read(path: &str) -> String {
        fs::read_to_string(full(path)).unwrap_or_else(|error| panic!("{path}: {error}"))
    }

    // Writes when `UPDATE_DOCS=1`, asserts otherwise. Nothing here is meant to
    // be edited by hand, so the failure message says what to run instead of
    // asking someone to retype a generated list.
    #[test]
    fn generated_documentation_is_current() {
        let updating = std::env::var_os("UPDATE_DOCS").is_some();
        let mut stale = Vec::new();

        for region in regions() {
            let current = read(region.path);
            let wanted = splice(&current, &region);
            if current == wanted {
                continue;
            }
            if updating {
                fs::write(full(region.path), &wanted).expect("write generated region");
            } else {
                stale.push(format!("{} ({})", region.path, region.name));
            }
        }

        assert!(
            stale.is_empty(),
            "generated documentation is stale in {}. Run `UPDATE_DOCS=1 cargo test generated_documentation`.",
            stale.join(", ")
        );
    }

    /// Semantic roles are a public contract whose value shapes are explained
    /// manually. A new Rust variant must not ship without the canonical meaning
    /// on the two discovery surfaces Agents actually read (`--help` and
    /// `reference/public-schema.md`).
    #[test]
    fn agent_surfaces_explain_every_semantic_role() {
        let schema_doc = read("docs/reference/public-schema.md");
        let root_help = crate::interface::cli::ROOT_AFTER_HELP;
        for role in SEMANTIC_ROLES {
            assert!(
                schema_doc.lines().any(|line| {
                    line.contains(&format!("`{}`", role.as_str())) && line.contains(role.meaning())
                }),
                "docs/reference/public-schema.md does not explain `{}` with its canonical meaning",
                role.as_str()
            );
            assert!(
                root_help.lines().any(|line| {
                    line.trim_start().starts_with(role.as_str()) && line.contains(role.meaning())
                }),
                "ROOT_AFTER_HELP does not explain `{}` with its canonical meaning",
                role.as_str()
            );
        }
    }

    // A region that is generated but has no markers would silently stop being
    // generated, and `splice` panics rather than reporting that clearly.
    #[test]
    fn every_generated_region_is_marked() {
        for region in regions() {
            let markdown = read(region.path);
            assert!(
                markdown.contains(&format!("{}{}", super::BEGIN, region.name)),
                "{} lost its `{}` marker",
                region.path,
                region.name
            );
        }
    }

    /// Kept honest: a generator that produced nothing would satisfy every
    /// comparison above.
    #[test]
    fn the_generators_produce_the_expected_shapes() {
        let by_name = |name: &str| -> Region {
            regions()
                .into_iter()
                .find(|region| region.name == name)
                .expect("region")
        };
        assert_eq!(by_name("cli-table").body.lines().count(), 2 + 38);
        assert!(by_name("cli-table").body.contains("`schema capabilities`"));
        assert!(by_name("cli-table").body.contains("`update`"));
        assert!(by_name("cli-table").body.contains("`query template list`"));
        assert!(by_name("cli-table").body.contains("`query template show`"));
        assert!(by_name("cli-table").body.contains("`query template run`"));
        assert!(by_name("cli-table").body.contains("`index watch run`"));
        assert!(by_name("cli-table").body.contains("`index watch status`"));
        assert!(by_name("cli-table").body.contains("`index watch install`"));
        assert!(
            by_name("cli-table")
                .body
                .contains("`index watch uninstall`")
        );
        assert!(by_name("cli-table").body.contains("`session metadata set`"));
        assert!(by_name("cli-table").body.contains("`session metadata get`"));
        assert!(
            by_name("cli-table")
                .body
                .contains("`session metadata delete`")
        );
        assert_eq!(by_name("relation-list").body.lines().count(), 8);
        assert_eq!(by_name("persist-sites").body.matches('`').count(), 6 * 2);
        assert!(
            by_name("skill-version")
                .body
                .contains(env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn root_help_lists_every_public_relation_and_its_columns() {
        let help = crate::interface::cli::ROOT_AFTER_HELP;
        let columns_section = help
            .split("Public columns (")
            .nth(1)
            .expect("ROOT_AFTER_HELP missing Public columns section");
        for relation in super::PUBLIC_RELATIONS {
            let expected_cols = relation
                .columns
                .iter()
                .map(|col| col.name)
                .collect::<Vec<_>>()
                .join(", ");
            let line = columns_section
                .lines()
                .find(|line| {
                    line.split_whitespace()
                        .next()
                        .is_some_and(|first| first == relation.name)
                })
                .unwrap_or_else(|| {
                    panic!(
                        "ROOT_AFTER_HELP Public columns missing relation `{}`",
                        relation.name
                    )
                });
            assert!(
                line.ends_with(&expected_cols),
                "ROOT_AFTER_HELP columns for `{}` drifted: got `{line}`, expected suffix `{expected_cols}`",
                relation.name
            );
        }
    }

    #[test]
    fn root_help_lists_every_builtin_template_and_its_parameters() {
        let dir = tempfile::tempdir().expect("tempdir");
        let registry =
            crate::interface::template::TemplateRegistry::load(&dir.path().join("config.toml"))
                .expect("load builtin templates");
        let help = crate::interface::cli::ROOT_AFTER_HELP;
        for summary in registry.list_report().templates {
            let name = summary.name.as_str();
            let line = help
                .lines()
                .find(|line| line.trim_start().starts_with(name))
                .unwrap_or_else(|| panic!("ROOT_AFTER_HELP missing built-in template `{name}`"));
            let open = line
                .rfind('(')
                .unwrap_or_else(|| panic!("ROOT_AFTER_HELP line for `{name}` missing `(...)`"));
            let close = line
                .rfind(')')
                .unwrap_or_else(|| panic!("ROOT_AFTER_HELP line for `{name}` missing `)`"));
            let listed: std::collections::BTreeSet<&str> = line[open + 1..close]
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect();
            let expected: std::collections::BTreeSet<String> = summary
                .required_params
                .iter()
                .map(|param| format!("{param}*"))
                .chain(summary.optional_params.iter().cloned())
                .collect();
            let expected_refs: std::collections::BTreeSet<&str> =
                expected.iter().map(String::as_str).collect();
            assert_eq!(
                listed, expected_refs,
                "ROOT_AFTER_HELP parameter summary for template `{name}` drifted from built-in SQL header"
            );
        }
    }

    #[test]
    fn output_contract_documents_every_status_report_field() {
        use crate::indexing::watch::WatchStatus;
        use crate::interface::output::{ObservedRole, StatusReport};
        use crate::interface::update::UpdateNotice;
        use crate::storage::db::IndexingPolicy;

        let report = StatusReport {
            database: "/tmp/index.sqlite".to_owned(),
            storage_format: 5,
            indexing_policy: Some(IndexingPolicy {
                max_indexed_record_bytes: 16 * 1024 * 1024,
                max_published_text_bytes: 64 * 1024,
            }),
            sources: 1,
            source_bytes: 100,
            indexed_bytes: 100,
            incomplete_sources: 0,
            stale_projection_sources: 1,
            watch: WatchStatus {
                active: false,
                service_installed: false,
                pid: None,
                started_at_ms: None,
                last_sync_at_ms: None,
                synced_batches: None,
                synced_files: None,
                debounce_ms: None,
                max_wait_ms: None,
                reconcile_secs: None,
                service_id: None,
                service_path: None,
                last_error: None,
            },
            update: Some(UpdateNotice {
                current_version: "0.9.0".to_owned(),
                latest_version: "0.10.0".to_owned(),
                command: "trace-index update".to_owned(),
            }),
            observed_roles: vec![ObservedRole {
                semantic_role: "human.request".to_owned(),
                adapters: vec!["codex".to_owned()],
                items: 1,
                note: None,
            }],
        };

        let value = serde_json::to_value(&report).expect("StatusReport serializes");
        let keys = value.as_object().expect("StatusReport JSON object").keys();
        let output_contract = read("docs/reference/output-contract.md");
        let status_section = output_contract
            .split("## Index status reports")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("docs/reference/output-contract.md missing `## Index status reports` section");

        for key in keys {
            let needle = format!("`{key}`");
            assert!(
                status_section.contains(&needle),
                "docs/reference/output-contract.md `## Index status reports` does not document `StatusReport` field {needle}"
            );
        }
    }

    fn extract_fenced_sql_blocks(markdown: &str) -> Vec<(usize, String)> {
        let mut blocks = Vec::new();
        let mut in_sql = false;
        let mut start_line = 0_usize;
        let mut current = String::new();
        for (idx, line) in markdown.lines().enumerate() {
            let trimmed = line.trim();
            if !in_sql {
                if trimmed == "```sql" {
                    in_sql = true;
                    start_line = idx + 1;
                    current.clear();
                }
            } else if trimmed == "```" {
                blocks.push((start_line, std::mem::take(&mut current)));
                in_sql = false;
            } else {
                current.push_str(line);
                current.push('\n');
            }
        }
        assert!(
            !in_sql,
            "unterminated ```sql fence starting at line {start_line}"
        );
        blocks
    }

    fn uses_regex_udf(sql: &str) -> bool {
        sql.contains(" REGEXP ")
            || sql.contains("regexp(")
            || sql.contains("regexp_extract(")
            || sql.contains("regexp_extract_all(")
    }

    #[test]
    fn query_evidence_doc_sql_examples_prepare_and_avoid_tool_join_materialization() {
        let markdown = read("docs/how-to/query-evidence.md");
        let blocks = extract_fenced_sql_blocks(&markdown);
        assert!(
            blocks.len() >= 10,
            "expected at least 10 ```sql blocks in docs/how-to/query-evidence.md, found {}",
            blocks.len()
        );

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("doc-sql-check.sqlite");
        {
            let _store = crate::storage::db::Store::open(&db_path).expect("open format 5 store");
        }
        let reader = crate::storage::db::Store::open_read_only(&db_path)
            .expect("open format 5 store read-only");
        let budget = crate::interface::query::QueryBudget {
            limit: 200,
            max_cell_bytes: 65_536,
            max_output_bytes: 65_536,
            timeout: std::time::Duration::from_secs(5),
        };

        let mut prepared_blocks = 0_usize;
        let mut tool_join_blocks = 0_usize;
        let mut regex_blocks = 0_usize;

        for (start_line, sql) in &blocks {
            let trimmed = sql.trim();
            let upper_start = trimmed.to_ascii_uppercase();
            assert!(
                upper_start.starts_with("SELECT") || upper_start.starts_with("WITH"),
                "docs/how-to/query-evidence.md:{start_line} ```sql block must be a complete SELECT/WITH query:\n{trimmed}"
            );

            if uses_regex_udf(trimmed) {
                regex_blocks += 1;
            }

            // Prepare and plan through the public read-only query interface so every
            // example is checked against the read-only authorizer as well as Format 5 schema.
            let explain_sql = format!("EXPLAIN QUERY PLAN {trimmed}");
            let explain_report = crate::interface::query::query_sql(&reader, &explain_sql, budget)
                .unwrap_or_else(|error| {
                    panic!(
                        "docs/how-to/query-evidence.md:{start_line} failed read-only authorizer / EXPLAIN QUERY PLAN against Format 5 schema: {error:#}\n{trimmed}"
                    )
                });
            prepared_blocks += 1;

            let plan = explain_report
                .rows
                .iter()
                .filter_map(|row| row.get("detail").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");

            if trimmed.contains("call_item_id") && trimmed.contains("LEFT JOIN") {
                tool_join_blocks += 1;
                assert!(
                    !plan.contains("MATERIALIZE"),
                    "docs/how-to/query-evidence.md:{start_line} tool-call/output join must not MATERIALIZE in EXPLAIN QUERY PLAN:\n{plan}\nSQL:\n{trimmed}"
                );
            }
        }

        assert!(
            prepared_blocks >= 10,
            "expected at least 10 prepared SQL blocks, got {prepared_blocks}"
        );
        assert!(
            tool_join_blocks >= 2,
            "expected at least 2 tool-call/output LEFT JOIN SQL blocks, got {tool_join_blocks}"
        );
        assert!(
            regex_blocks >= 2,
            "expected at least 2 regex SQL blocks in docs/how-to/query-evidence.md, got {regex_blocks}"
        );
    }
}
