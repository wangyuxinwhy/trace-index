//! Linear-time regular-expression `SQLite` scalar functions.
//!
//! Backed by Rust's `regex` crate (guaranteed `O(n)` matching with no
//! catastrophic backtracking) with explicit compiled-size limits and a bounded
//! per-connection LRU cache so row-by-row queries do not recompile patterns on
//! every row.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result};
use regex::{Regex, RegexBuilder};
use rusqlite::Connection;
use rusqlite::functions::{Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};

/// Capability identifier published in `schema capabilities`.
pub(crate) const CAPABILITY_ID: &str = "sql-regex";

/// Maximum number of compiled regular expressions retained per connection.
pub(crate) const REGEX_CACHE_CAPACITY: usize = 8;

/// Maximum compiled NFA size in bytes per pattern (`RegexBuilder::size_limit`).
pub(crate) const REGEX_SIZE_LIMIT: usize = 1024 * 1024;

/// Maximum lazy DFA cache size in bytes per pattern (`RegexBuilder::dfa_size_limit`).
pub(crate) const REGEX_DFA_SIZE_LIMIT: usize = 1024 * 1024;

/// Maximum number of matches returned by one `regexp_extract_all()` call.
pub(crate) const MAX_EXTRACT_ALL_MATCHES: usize = 10_000;

/// Bounded per-connection LRU cache of compiled regular expressions.
#[derive(Debug)]
struct RegexCache {
    capacity: usize,
    /// Ordered from least-recently-used (`index 0`) to most-recently-used (`last`).
    entries: Vec<(String, Arc<Regex>)>,
    #[cfg(test)]
    compilations: usize,
}

impl RegexCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: Vec::with_capacity(capacity.min(64)),
            #[cfg(test)]
            compilations: 0,
        }
    }

    fn get(&mut self, pattern: &str) -> Option<Arc<Regex>> {
        let index = self.entries.iter().rposition(|(key, _)| key == pattern)?;
        let last = self.entries.len() - 1;
        if index != last {
            let entry = self.entries.remove(index);
            self.entries.push(entry);
        }
        Some(Arc::clone(&self.entries[last].1))
    }

    fn insert(&mut self, pattern: &str, compiled: Arc<Regex>) -> Arc<Regex> {
        if let Some(existing) = self.get(pattern) {
            return existing;
        }
        if self.entries.len() >= self.capacity {
            self.entries.remove(0);
        }
        #[cfg(test)]
        {
            self.compilations += 1;
        }
        self.entries
            .push((pattern.to_owned(), Arc::clone(&compiled)));
        compiled
    }

    fn get_or_compile(cache: &Mutex<Self>, pattern: &str) -> rusqlite::Result<Arc<Regex>> {
        {
            let mut guard = cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(hit) = guard.get(pattern) {
                return Ok(hit);
            }
        }

        let compiled = Arc::new(compile_regex(pattern)?);
        let mut guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.insert(pattern, compiled))
    }
}

fn compile_regex(pattern: &str) -> rusqlite::Result<Regex> {
    RegexBuilder::new(pattern)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|error| match error {
            regex::Error::CompiledTooBig(_) => invalid_input(format!(
                "invalid regular expression: {error}; simplify large repetitions or use ASCII character classes such as (?-u:\\w) or [A-Za-z0-9_] when Unicode classes are unnecessary"
            )),
            other => invalid_input(format!("invalid regular expression: {other}")),
        })
}

fn invalid_input(message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(
        std::io::Error::new(std::io::ErrorKind::InvalidInput, message.into()).into(),
    )
}

fn invalid_data(message: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(
        std::io::Error::new(std::io::ErrorKind::InvalidData, message.into()).into(),
    )
}

fn read_pattern_arg<'a>(
    context: &'a Context<'_>,
    index: usize,
    fn_name: &str,
) -> rusqlite::Result<Option<&'a str>> {
    match context.get_raw(index) {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).map(Some).map_err(|error| {
            invalid_data(format!("{fn_name} pattern is not valid UTF-8: {error}"))
        }),
        other => Err(invalid_input(format!(
            "{fn_name} pattern must be TEXT, got {:?}",
            other.data_type()
        ))),
    }
}

fn read_text_arg<'a>(
    context: &'a Context<'_>,
    index: usize,
    fn_name: &str,
) -> rusqlite::Result<Option<Cow<'a, str>>> {
    match context.get_raw(index) {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes)
            .map(|text| Some(Cow::Borrowed(text)))
            .map_err(|error| invalid_data(format!("{fn_name} text is not valid UTF-8: {error}"))),
        ValueRef::Integer(number) => Ok(Some(Cow::Owned(number.to_string()))),
        ValueRef::Real(number) => Ok(Some(Cow::Owned(number.to_string()))),
        ValueRef::Blob(_) => Err(invalid_input(format!(
            "{fn_name} text must be TEXT, got BLOB; read text through `blobs.text`"
        ))),
    }
}

fn read_group_arg(
    context: &Context<'_>,
    index: usize,
    fn_name: &str,
) -> rusqlite::Result<Option<usize>> {
    match context.get_raw(index) {
        ValueRef::Null => Ok(None),
        ValueRef::Integer(raw) => usize::try_from(raw).map(Some).map_err(|_| {
            invalid_input(format!(
                "{fn_name} capture group must be an integer >= 0, got {raw}"
            ))
        }),
        other => Err(invalid_input(format!(
            "{fn_name} capture group must be an integer >= 0, got {:?}",
            other.data_type()
        ))),
    }
}

fn validate_capture_group(regex: &Regex, group: usize, fn_name: &str) -> rusqlite::Result<()> {
    let total_groups = regex.captures_len();
    if group >= total_groups {
        let max_group = total_groups.saturating_sub(1);
        return Err(invalid_input(format!(
            "{fn_name} capture group {group} is out of range for pattern with {max_group} capture group(s) (valid: 0..={max_group})"
        )));
    }
    Ok(())
}

/// Registers `regexp`, `regexp_extract`, and `regexp_extract_all` on `connection`.
///
/// All registered functions share one bounded per-connection LRU regex cache.
pub(super) fn register_regex_functions(
    connection: &Connection,
    flags: FunctionFlags,
) -> Result<()> {
    let cache = Arc::new(Mutex::new(RegexCache::new(REGEX_CACHE_CAPACITY)));

    // `SQLite`'s `X REGEXP Y` operator invokes `regexp(Y, X)` (pattern first, text second).
    let regexp_cache = Arc::clone(&cache);
    connection
        .create_scalar_function("regexp", 2, flags, move |context| {
            let Some(pattern) = read_pattern_arg(context, 0, "regexp")? else {
                return Ok(Value::Null);
            };
            let Some(text) = read_text_arg(context, 1, "regexp")? else {
                return Ok(Value::Null);
            };
            let regex = RegexCache::get_or_compile(&regexp_cache, pattern)?;
            Ok(Value::Integer(i64::from(regex.is_match(&text))))
        })
        .context("failed to register regexp SQL function")?;

    for arity in [2_i32, 3_i32] {
        let extract_cache = Arc::clone(&cache);
        connection
            .create_scalar_function("regexp_extract", arity, flags, move |context| {
                let Some(text) = read_text_arg(context, 0, "regexp_extract")? else {
                    return Ok(Value::Null);
                };
                let Some(pattern) = read_pattern_arg(context, 1, "regexp_extract")? else {
                    return Ok(Value::Null);
                };
                let group = if arity == 3 {
                    let Some(group) = read_group_arg(context, 2, "regexp_extract")? else {
                        return Ok(Value::Null);
                    };
                    group
                } else {
                    0
                };
                let regex = RegexCache::get_or_compile(&extract_cache, pattern)?;
                validate_capture_group(&regex, group, "regexp_extract")?;
                let matched = if group == 0 {
                    regex.find(&text).map(|hit| hit.as_str().to_owned())
                } else {
                    regex
                        .captures(&text)
                        .and_then(|captures| captures.get(group))
                        .map(|hit| hit.as_str().to_owned())
                };
                Ok(matched.map_or(Value::Null, Value::Text))
            })
            .context("failed to register regexp_extract SQL function")?;
    }

    for arity in [2_i32, 3_i32] {
        let extract_all_cache = Arc::clone(&cache);
        connection
            .create_scalar_function("regexp_extract_all", arity, flags, move |context| {
                let Some(text) = read_text_arg(context, 0, "regexp_extract_all")? else {
                    return Ok(Value::Null);
                };
                let Some(pattern) = read_pattern_arg(context, 1, "regexp_extract_all")? else {
                    return Ok(Value::Null);
                };
                let group = if arity == 3 {
                    let Some(group) = read_group_arg(context, 2, "regexp_extract_all")? else {
                        return Ok(Value::Null);
                    };
                    group
                } else {
                    0
                };
                let regex = RegexCache::get_or_compile(&extract_all_cache, pattern)?;
                validate_capture_group(&regex, group, "regexp_extract_all")?;
                let mut matches: Vec<&str> = Vec::new();
                if group == 0 {
                    for hit in regex.find_iter(&text) {
                        if matches.len() >= MAX_EXTRACT_ALL_MATCHES {
                            return Err(invalid_input(format!(
                                "regexp_extract_all exceeded maximum of {MAX_EXTRACT_ALL_MATCHES} matches in a single value; narrow the pattern or text scope"
                            )));
                        }
                        matches.push(hit.as_str());
                    }
                } else {
                    for captures in regex.captures_iter(&text) {
                        if let Some(hit) = captures.get(group) {
                            if matches.len() >= MAX_EXTRACT_ALL_MATCHES {
                                return Err(invalid_input(format!(
                                    "regexp_extract_all exceeded maximum of {MAX_EXTRACT_ALL_MATCHES} matches in a single value; narrow the pattern or text scope"
                                )));
                            }
                            matches.push(hit.as_str());
                        }
                    }
                }
                let encoded = serde_json::to_string(&matches).map_err(|error| {
                    invalid_data(format!("failed to encode regexp_extract_all JSON: {error}"))
                })?;
                Ok(Value::Text(encoded))
            })
            .context("failed to register regexp_extract_all SQL function")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rusqlite::Connection;
    use rusqlite::functions::FunctionFlags;

    use super::{MAX_EXTRACT_ALL_MATCHES, RegexCache, register_regex_functions};

    fn open_memory_with_regex() -> Connection {
        let connection = Connection::open_in_memory().expect("open in-memory sqlite");
        let flags = FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS;
        register_regex_functions(&connection, flags).expect("register regex functions");
        connection
    }

    #[test]
    fn regexp_operator_and_function_argument_order_and_nulls() {
        let conn = open_memory_with_regex();

        // SQLite translates `X REGEXP Y` to `regexp(Y, X)`.
        let op_match: i64 = conn
            .query_row("SELECT 'error-42' REGEXP '^error-[0-9]+$'", [], |row| {
                row.get(0)
            })
            .expect("REGEXP operator match");
        assert_eq!(op_match, 1);

        // Reversing text and pattern in `X REGEXP Y` must NOT match.
        let op_reversed: i64 = conn
            .query_row("SELECT '^error-[0-9]+$' REGEXP 'error-42'", [], |row| {
                row.get(0)
            })
            .expect("REGEXP operator reversed");
        assert_eq!(op_reversed, 0);

        // Direct function call takes (pattern, text).
        let fn_match: i64 = conn
            .query_row("SELECT regexp('^error-[0-9]+$', 'error-42')", [], |row| {
                row.get(0)
            })
            .expect("regexp() match");
        assert_eq!(fn_match, 1);

        let fn_miss: i64 = conn
            .query_row("SELECT regexp('^error-[0-9]+$', 'warn-42')", [], |row| {
                row.get(0)
            })
            .expect("regexp() miss");
        assert_eq!(fn_miss, 0);

        // NULL propagation on either argument.
        let null_text: Option<i64> = conn
            .query_row("SELECT NULL REGEXP '[a-z]+'", [], |row| row.get(0))
            .expect("NULL text");
        assert_eq!(null_text, None);

        let null_pattern: Option<i64> = conn
            .query_row("SELECT 'hello' REGEXP NULL", [], |row| row.get(0))
            .expect("NULL pattern");
        assert_eq!(null_pattern, None);
    }

    #[test]
    fn regexp_extract_supports_default_group_capture_groups_and_nulls() {
        let conn = open_memory_with_regex();

        let full: Option<String> = conn
            .query_row(
                "SELECT regexp_extract('src/storage/db.rs:164', '([a-z0-9_/]+\\.rs):([0-9]+)')",
                [],
                |row| row.get(0),
            )
            .expect("default group 0");
        assert_eq!(full.as_deref(), Some("src/storage/db.rs:164"));

        let group1: Option<String> = conn
            .query_row(
                "SELECT regexp_extract('src/storage/db.rs:164', '([a-z0-9_/]+\\.rs):([0-9]+)', 1)",
                [],
                |row| row.get(0),
            )
            .expect("capture group 1");
        assert_eq!(group1.as_deref(), Some("src/storage/db.rs"));

        let group2: Option<String> = conn
            .query_row(
                "SELECT regexp_extract('src/storage/db.rs:164', '([a-z0-9_/]+\\.rs):([0-9]+)', 2)",
                [],
                |row| row.get(0),
            )
            .expect("capture group 2");
        assert_eq!(group2.as_deref(), Some("164"));

        // No match -> NULL.
        let no_match: Option<String> = conn
            .query_row(
                "SELECT regexp_extract('no numbers here', '[0-9]+')",
                [],
                |row| row.get(0),
            )
            .expect("no match");
        assert_eq!(no_match, None);

        // Optional capture group that did not participate -> NULL (not an error).
        let optional_miss: Option<String> = conn
            .query_row("SELECT regexp_extract('abc', 'a(x)?bc', 1)", [], |row| {
                row.get(0)
            })
            .expect("optional capture group unmatched");
        assert_eq!(optional_miss, None);

        // NULL propagation.
        for sql in [
            "SELECT regexp_extract(NULL, '[0-9]+')",
            "SELECT regexp_extract('abc', NULL)",
            "SELECT regexp_extract('abc', '(a)', NULL)",
        ] {
            let value: Option<String> = conn.query_row(sql, [], |row| row.get(0)).expect(sql);
            assert_eq!(value, None, "{sql}");
        }
    }

    #[test]
    fn regexp_extract_all_returns_json_array_and_composes_with_json_each() {
        let conn = open_memory_with_regex();

        let empty: String = conn
            .query_row(
                "SELECT regexp_extract_all('no digits', '[0-9]+')",
                [],
                |row| row.get(0),
            )
            .expect("empty matches");
        assert_eq!(empty, "[]");

        let all_groups: String = conn
            .query_row(
                "SELECT regexp_extract_all('a=1 b=22 c=333', '([a-z])=([0-9]+)', 2)",
                [],
                |row| row.get(0),
            )
            .expect("group 2 matches");
        assert_eq!(all_groups, r#"["1","22","333"]"#);

        // Composes directly with SQLite json_each().
        let mut statement = conn
            .prepare(
                "SELECT j.value
                   FROM json_each(regexp_extract_all('fix #12, see #34 and #56', '#([0-9]+)', 1)) j
                  ORDER BY j.key",
            )
            .expect("prepare json_each");
        let issues: Vec<String> = statement
            .query_map([], |row| row.get(0))
            .expect("query json_each")
            .collect::<std::result::Result<_, _>>()
            .expect("collect issues");
        assert_eq!(issues, ["12", "34", "56"]);

        // NULL input or pattern returns NULL.
        let null_out: Option<String> = conn
            .query_row("SELECT regexp_extract_all(NULL, '[0-9]+')", [], |row| {
                row.get(0)
            })
            .expect("null text");
        assert_eq!(null_out, None);

        let null_pat: Option<String> = conn
            .query_row("SELECT regexp_extract_all('abc', NULL)", [], |row| {
                row.get(0)
            })
            .expect("null pattern");
        assert_eq!(null_pat, None);
    }

    #[test]
    fn rejects_invalid_regex_group_bounds_size_limit_and_match_cap() {
        let conn = open_memory_with_regex();

        // Invalid regex syntax.
        let syntax_err = conn
            .query_row("SELECT 'abc' REGEXP '[unclosed'", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("invalid regex syntax");
        assert!(
            syntax_err
                .to_string()
                .contains("invalid regular expression"),
            "{syntax_err}"
        );

        // Negative group index.
        let neg_err = conn
            .query_row("SELECT regexp_extract('abc', '(a)', -1)", [], |row| {
                row.get::<_, Option<String>>(0)
            })
            .expect_err("negative group");
        assert!(neg_err.to_string().contains(">= 0"), "{neg_err}");

        // Out-of-range capture group (even when text does not match).
        let oob_err = conn
            .query_row("SELECT regexp_extract('zzz', '(a)', 2)", [], |row| {
                row.get::<_, Option<String>>(0)
            })
            .expect_err("out-of-range group");
        assert!(oob_err.to_string().contains("out of range"), "{oob_err}");

        let oob_all_err = conn
            .query_row("SELECT regexp_extract_all('zzz', 'a', 1)", [], |row| {
                row.get::<_, Option<String>>(0)
            })
            .expect_err("out-of-range group in extract_all");
        assert!(
            oob_all_err.to_string().contains("out of range"),
            "{oob_all_err}"
        );

        // Compiled NFA size limit rejects memory-bomb patterns with an actionable hint.
        let huge_pattern_err = conn
            .query_row("SELECT 'a' REGEXP '\\w{500}'", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("oversized compiled Unicode regex");
        let huge_msg = huge_pattern_err.to_string();
        assert!(
            huge_msg.contains("invalid regular expression"),
            "{huge_msg}"
        );
        assert!(huge_msg.contains("(?-u:\\w)"), "{huge_msg}");

        // Realistic Unicode patterns (including \w and CJK \p{Han}) stay well within 1 MiB.
        let unicode_match: i64 = conn
            .query_row(
                "SELECT 'trace_index 知识索引' REGEXP '^\\w+ \\p{Han}+$'",
                [],
                |row| row.get(0),
            )
            .expect("normal Unicode regex within size limit");
        assert_eq!(unicode_match, 1);

        // Match count cap prevents unbounded blowup on empty-match / pathological patterns.
        let huge_input = "a".repeat(MAX_EXTRACT_ALL_MATCHES + 5);
        let cap_err = conn
            .query_row("SELECT regexp_extract_all(?1, 'a')", [huge_input], |row| {
                row.get::<_, String>(0)
            })
            .expect_err("exceed match cap");
        assert!(
            cap_err.to_string().contains("exceeded maximum"),
            "{cap_err}"
        );

        // BLOB operands fail clearly and point only to public `blobs.text` (never private helpers).
        let blob_err = conn
            .query_row("SELECT x'deadbeef' REGEXP 'a'", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect_err("reject BLOB operand");
        let blob_msg = blob_err.to_string();
        assert!(
            blob_msg.contains("read text through `blobs.text`"),
            "{blob_msg}"
        );
        assert!(!blob_msg.contains("blob_text"), "{blob_msg}");
    }

    #[test]
    fn cache_reuses_compiled_patterns_and_evicts_least_recently_used() {
        let cache = Mutex::new(RegexCache::new(2));

        let first = RegexCache::get_or_compile(&cache, "^a+$").expect("compile a");
        let second = RegexCache::get_or_compile(&cache, "^b+$").expect("compile b");
        let first_again = RegexCache::get_or_compile(&cache, "^a+$").expect("cache hit a");

        assert!(Arc::ptr_eq(&first, &first_again));
        assert_eq!(cache.lock().expect("lock").compilations, 2);

        // Accessing `^a+$` refreshed its recency, so inserting `^c+$` evicts `^b+$`.
        let _third = RegexCache::get_or_compile(&cache, "^c+$").expect("compile c");
        assert_eq!(cache.lock().expect("lock").compilations, 3);

        let first_still_cached =
            RegexCache::get_or_compile(&cache, "^a+$").expect("a still cached");
        assert!(Arc::ptr_eq(&first, &first_still_cached));
        assert_eq!(cache.lock().expect("lock").compilations, 3);

        let second_recompiled =
            RegexCache::get_or_compile(&cache, "^b+$").expect("b was evicted and recompiled");
        assert!(!Arc::ptr_eq(&second, &second_recompiled));
        assert_eq!(cache.lock().expect("lock").compilations, 4);
    }
}
