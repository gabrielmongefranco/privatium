// This file is part of Privatium
// crates/privatium-core/src/store/query.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-05
// Last Modified: 2026-12-28
// Summary: One statement on the sandboxed connection, its rows as JSON typed by the schema
//          (spec/data-api.md §1, spec/data-dictionary.md §2.1): what the data API answers and
//          what Node::query hands an embedder (spec/app-contract.md §6), through one function
//          so the two cannot type a column differently.
// Notes: See README file for documentation and full license information.
//
// Copyright © 2026 Gabriel Mongefranco
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along
// with this program. If not, see <https://www.gnu.org/licenses/>.

use std::time::{Duration, Instant};

use base64::Engine as _;
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value};

use crate::store::{Kind, Schema};

/// One result column: its name and, when it originates in a declared column, that
/// column's kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnType {
    /// As SQLite names it — the alias, if the query gave one.
    pub name: String,
    /// The declared kind, for a column read from a table or through a view. `None` for an
    /// expression such as `count(*)`, which arrives by its storage class.
    pub kind: Option<Kind>,
    /// The declared type as written — `DECIMAL(18,2)` — for the same column; what the data
    /// API reports in `columns` (`spec/data-api.md §1`).
    pub ty: Option<String>,
}

/// Type every column of a prepared statement against the schema
/// (`spec/lua-api.md §3.2`, `spec/data-api.md §1`).
///
/// SQLite's declared type of a cache column is the storage type (`TEXT`, `INTEGER`); the
/// author's declaration lives only in the schema. The engine does report which table and
/// column a result column originates in, through views too, and that is what is looked up.
#[must_use]
pub fn column_types(statement: &rusqlite::Statement<'_>, schema: &Schema) -> Vec<ColumnType> {
    statement
        .columns_with_metadata()
        .map(|column| {
            let declared = match (column.table_name(), column.origin_name()) {
                (Some(table), Some(origin)) => schema
                    .table(table)
                    .and_then(|t| t.columns.iter().find(|c| c.name == origin)),
                _ => None,
            };
            ColumnType {
                name: column.name().to_owned(),
                kind: declared.map(|c| c.kind),
                ty: declared.map(|c| c.ty.clone()),
            }
        })
        .collect()
}

/// A statement's result: the typed columns and the rows, each a JSON object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rows {
    /// Every result column, in order.
    pub columns: Vec<ColumnType>,
    /// Every row, keyed by column name, typed by [`cell_to_json`].
    pub rows: Vec<Map<String, Value>>,
}

/// A JSON parameter as a bound value (`spec/data-api.md §1`): a string as text, an integer
/// as an integer, another number as a real, a boolean as 0/1, `null` as NULL. An object
/// or an array is not a value; the message names the index.
pub fn bind(index: usize, value: &Value) -> Result<rusqlite::types::Value, String> {
    use rusqlite::types::Value as V;
    Ok(match value {
        Value::Null => V::Null,
        Value::Bool(b) => V::Integer(i64::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => V::Integer(i),
            None => V::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        Value::String(s) => V::Text(s.clone()),
        Value::Array(_) | Value::Object(_) => {
            return Err(format!(
                "params[{index}] is not a scalar; bind strings, numbers, booleans or null"
            ));
        }
    })
}

/// The most one result may hold (`spec/data-api.md §7`). A result past either limit is
/// refused whole, never cut short, so a caller never mistakes part of an answer for all
/// of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Rows: `api.max_rows`.
    pub rows: usize,
    /// Bytes of the rows as compact JSON, the way a response encodes them:
    /// `api.max_body`.
    pub bytes: usize,
}

/// Run one statement on `conn` under `deadline` and `limits`, with `params` bound to its
/// `?` placeholders. A count that does not match is refused, never padded
/// (`spec/data-api.md §1`); anything SQLite refuses — a write, a `PRAGMA` on the
/// sandboxed connection (`spec/app-contract.md §7`) — is its message. A statement that
/// runs past `deadline`, or a result past `limits`, is refused with a message that names
/// the setting and says what to change.
pub fn run(
    conn: &mut Connection,
    schema: &Schema,
    deadline: Duration,
    limits: Limits,
    sql: &str,
    params: Vec<rusqlite::types::Value>,
) -> Result<Rows, String> {
    let start = Instant::now();
    conn.progress_handler(1000, Some(move || start.elapsed() > deadline))
        .map_err(|error| error.to_string())?;
    let mut statement = conn.prepare(sql).map_err(|error| error.to_string())?;
    let expected = statement.parameter_count();
    if expected != params.len() {
        return Err(format!(
            "the statement has {expected} placeholder(s) and {} parameter(s) were given; \
             the counts must match — nothing is substituted",
            params.len()
        ));
    }
    let columns = column_types(&statement, schema);
    // Of two columns with one name, only the later value lands in the row's JSON.
    let lands: Vec<bool> = columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            !columns[index + 1..]
                .iter()
                .any(|later| later.name == column.name)
        })
        .collect();
    let mut rows = statement
        .query(rusqlite::params_from_iter(params))
        .map_err(|error| engine_error(&error, deadline))?;
    let mut out = Vec::new();
    // The rows array as JSON: its two brackets, each row, and a comma between two rows.
    let mut bytes: usize = 2;
    while let Some(row) = rows
        .next()
        .map_err(|error| engine_error(&error, deadline))?
    {
        // The progress handler counts only the engine's steps, so time spent here turning
        // rows into JSON is checked on every row as well.
        if start.elapsed() > deadline {
            return Err(past_deadline(deadline));
        }
        if out.len() >= limits.rows {
            return Err(format!(
                "the result has more than {}, the most one query may return \
                 (api.max_rows); add a LIMIT to the query",
                count(limits.rows, "row", "rows")
            ));
        }
        // A floor on the row's JSON, so a value too large is refused before it is copied
        // or encoded.
        if bytes.saturating_add(raw_len(row, &columns, &lands)) > limits.bytes {
            return Err(too_large(limits.bytes));
        }
        let object = row_to_json(row, &columns);
        let separator = usize::from(!out.is_empty());
        bytes = bytes
            .saturating_add(encoded_len(&object))
            .saturating_add(separator);
        if bytes > limits.bytes {
            return Err(too_large(limits.bytes));
        }
        out.push(object);
    }
    Ok(Rows { columns, rows: out })
}

/// SQLite's refusal as a message. The progress handler stopping a statement at its
/// deadline reads as the deadline, the same as the check between rows.
fn engine_error(error: &rusqlite::Error, deadline: Duration) -> String {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::OperationInterrupted) => past_deadline(deadline),
        _ => error.to_string(),
    }
}

fn past_deadline(deadline: Duration) -> String {
    let seconds = usize::try_from(deadline.as_secs()).unwrap_or(usize::MAX);
    format!(
        "the query ran longer than {}, the most one statement may take \
         ([lua] max_seconds in config.toml); add a LIMIT or narrow the WHERE clause",
        count(seconds, "second", "seconds")
    )
}

fn too_large(limit: usize) -> String {
    format!(
        "the result is too large: its rows come to more than {} as JSON, the most one query \
         may return (api.max_body); select fewer columns or add a LIMIT",
        count(limit, "byte", "bytes")
    )
}

/// `n` and the noun that agrees with it: "1 row", "3 rows".
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A floor on the bytes a row takes as JSON: the raw bytes of its text and blob cells,
/// which [`cell_to_json`] never shortens. A `JSON` column is left out, because its value
/// is parsed and written again and may come out shorter, and so is a column whose value
/// `lands` says a later column of the same name replaces.
fn raw_len(row: &rusqlite::Row<'_>, columns: &[ColumnType], lands: &[bool]) -> usize {
    columns
        .iter()
        .zip(lands)
        .enumerate()
        .map(
            |(index, (column, lands))| match (column.kind, row.get_ref(index)) {
                _ if !lands => 0,
                (Some(Kind::Json), _) => 0,
                (_, Ok(ValueRef::Text(bytes) | ValueRef::Blob(bytes))) => bytes.len(),
                _ => 0,
            },
        )
        .fold(0, usize::saturating_add)
}

/// How many bytes `object` takes as compact JSON, counted without building the text.
/// A failure to encode counts as too large, so a row that cannot be measured is refused.
fn encoded_len(object: &Map<String, Value>) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    match serde_json::to_writer(&mut counter, object) {
        Ok(()) => counter.0,
        Err(_) => usize::MAX,
    }
}

/// One row as a JSON object (`spec/data-dictionary.md §2.1`): a declared `DECIMAL` or
/// `BIGINT` is a string, a `BOOLEAN` a boolean, a `JSON` column its value, NULL is
/// `null`; a computed column arrives by storage class, so `count(*)` is a number and
/// `decimal_sum()` a string.
#[must_use]
pub fn row_to_json(row: &rusqlite::Row<'_>, columns: &[ColumnType]) -> Map<String, Value> {
    let mut object = Map::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        let raw = row.get_ref(index).unwrap_or(ValueRef::Null);
        object.insert(column.name.clone(), cell_to_json(raw, column.kind));
    }
    object
}

fn cell_to_json(raw: ValueRef<'_>, kind: Option<Kind>) -> Value {
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    match (kind, raw) {
        (_, ValueRef::Null) => Value::Null,
        (Some(Kind::Integer | Kind::Decimal { .. }), ValueRef::Integer(i)) => {
            Value::String(i.to_string())
        }
        (Some(Kind::Decimal { .. }), ValueRef::Real(r)) => Value::String(r.to_string()),
        (Some(Kind::Boolean), ValueRef::Integer(i)) => Value::Bool(i != 0),
        (Some(Kind::Boolean), ValueRef::Text(t)) => match text(t).as_str() {
            "1" | "true" => Value::Bool(true),
            "0" | "false" => Value::Bool(false),
            other => Value::String(other.to_owned()),
        },
        (Some(Kind::Json), ValueRef::Text(t)) => {
            serde_json::from_slice(t).unwrap_or_else(|_| Value::String(text(t)))
        }
        (_, ValueRef::Integer(i)) => Value::from(i),
        (_, ValueRef::Real(r)) => {
            serde_json::Number::from_f64(r).map_or(Value::Null, Value::Number)
        }
        (_, ValueRef::Text(t)) => Value::String(text(t)),
        (_, ValueRef::Blob(b)) => {
            Value::String(base64::engine::general_purpose::STANDARD.encode(b))
        }
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    const ROOMY: Limits = Limits {
        rows: 100,
        bytes: 1 << 20,
    };
    const COUNT: &str = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < ?) SELECT x FROM c";

    fn count_to(limits: Limits, n: i64) -> Result<Rows, String> {
        let mut conn = Connection::open_in_memory().unwrap();
        let params = vec![rusqlite::types::Value::Integer(n)];
        run(
            &mut conn,
            &Schema::default(),
            Duration::from_secs(5),
            limits,
            COUNT,
            params,
        )
    }

    /// A statement too short for the progress handler to look at the clock is still held
    /// to its deadline, by the check between rows.
    #[test]
    fn the_deadline_is_checked_between_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        let schema = Schema::default();
        let refused = run(
            &mut conn,
            &schema,
            Duration::ZERO,
            ROOMY,
            "SELECT 1",
            Vec::new(),
        )
        .unwrap_err();
        assert!(refused.contains("ran longer than 0 seconds"), "{refused}");
        assert!(refused.contains("max_seconds"), "{refused}");
        let rows = run(
            &mut conn,
            &schema,
            Duration::from_secs(5),
            ROOMY,
            "SELECT 1",
            Vec::new(),
        )
        .unwrap();
        assert_eq!(rows.rows.len(), 1);
    }

    /// Exactly `rows` rows is an answer; one more is refused whole.
    #[test]
    fn a_result_of_more_than_the_row_limit_is_refused() {
        let limits = Limits { rows: 3, ..ROOMY };
        assert_eq!(count_to(limits, 3).unwrap().rows.len(), 3);
        let refused = count_to(limits, 4).unwrap_err();
        assert!(refused.contains("more than 3 rows"), "{refused}");
        let refused = count_to(Limits { rows: 0, ..ROOMY }, 1).unwrap_err();
        assert!(refused.contains("more than 0 rows"), "{refused}");
    }

    /// The byte limit counts the rows as the response encodes them: `[{"x":1},{"x":2}]`
    /// is 17 bytes, so 17 is an answer and 16 is refused.
    #[test]
    fn a_result_past_the_byte_limit_is_refused() {
        let exact = Limits { bytes: 17, ..ROOMY };
        let rows = count_to(exact, 2).unwrap();
        assert_eq!(serde_json::to_vec(&rows.rows).unwrap().len(), 17);
        let refused = count_to(Limits { bytes: 16, ..ROOMY }, 2).unwrap_err();
        assert!(refused.contains("too large"), "{refused}");
        assert!(refused.contains("more than 16 bytes"), "{refused}");

        let mut conn = Connection::open_in_memory().unwrap();
        let refused = run(
            &mut conn,
            &Schema::default(),
            Duration::from_secs(5),
            Limits {
                bytes: 1000,
                ..ROOMY
            },
            "SELECT zeroblob(5000) AS b",
            Vec::new(),
        )
        .unwrap_err();
        assert!(refused.contains("api.max_body"), "{refused}");
    }

    /// Two columns with one name are one key of the row's JSON, so only the value that
    /// lands counts toward the byte limit: this row is 810 bytes as JSON, within 1000.
    #[test]
    fn a_repeated_column_name_counts_once_toward_the_byte_limit() {
        let mut conn = Connection::open_in_memory().unwrap();
        let rows = run(
            &mut conn,
            &Schema::default(),
            Duration::from_secs(5),
            Limits {
                bytes: 1000,
                ..ROOMY
            },
            "SELECT zeroblob(600) AS b, zeroblob(600) AS b",
            Vec::new(),
        )
        .unwrap();
        assert_eq!(serde_json::to_vec(&rows.rows).unwrap().len(), 810);
    }
}
