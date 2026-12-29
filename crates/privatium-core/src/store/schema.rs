// This file is part of Privatium
// crates/privatium-core/src/store/schema.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: What a schema.sql declares, learned from SQLite's own catalog rather than from a parser of
//          its own: tables, the declared type of every column, NOT NULL, and views. The
//          declared type decides how the materializer stores a column (spec/data-dictionary.md
//          §2), because SQLite would otherwise decide by affinity and turn a DECIMAL into a
//          float.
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

use std::fmt::Write as _;

use std::time::{Duration, Instant};

use rusqlite::limits::Limit;
use rusqlite::{Connection, ErrorCode};
use sha2::{Digest, Sha256};

use crate::store::{StoreError, decimal, params, sandbox};

/// The column every table must have (`spec/app-contract.md §4.5`).
pub const ID_COLUMN: &str = "id";

/// The longest table or column name, in characters (`spec/app-contract.md §4.5`).
pub const MAX_NAME_LEN: usize = 64;

/// How long the statements of a `schema.sql` may run. Declarations take milliseconds;
/// only a statement that computes rows comes near this.
pub const DDL_DEADLINE: Duration = Duration::from_secs(2);

/// The longest string or blob a `schema.sql` may build while it runs, in bytes.
const DDL_MAX_LENGTH: i32 = 1_000_000;

/// The most pages its throwaway database may hold while it runs: 10 MB at SQLite's
/// default page size of 4096 bytes. Empty tables, views and indexes take a few pages each.
const DDL_MAX_PAGES: i64 = 2_560;

/// How many virtual machine steps SQLite runs between two checks of the deadline.
const DDL_PROGRESS_STEPS: i32 = 1_000;

/// The start of every name the framework gives its own tables and views in an app's cache,
/// such as `pv_tombstone` and `pv_rank` (`spec/data-dictionary.md §5`). Compared without
/// regard to letter case, as SQLite compares names.
pub const RESERVED_PREFIX: &str = "pv_";

/// Whether `name` is a plain identifier (`spec/app-contract.md §4.5`): an ASCII letter or
/// an underscore, then ASCII letters, digits or underscores, [`MAX_NAME_LEN`] at most.
///
/// A table name becomes a file name in a snapshot and both kinds of name are written into
/// SQL the framework builds, so anything a quoted SQLite identifier could otherwise hold,
/// such as a path separator or `..`, is refused when the schema is read.
#[must_use]
pub fn is_plain_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= MAX_NAME_LEN
        && bytes
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// A name as a message shows it. A hostile name may be long or hold control characters,
/// so this is a short, escaped form.
fn shown(name: &str) -> String {
    const SHOWN: usize = 80;
    let mut shown: String = name.escape_debug().take(SHOWN).collect();
    if name.escape_debug().count() > SHOWN {
        shown.push_str("...");
    }
    shown
}

/// The refusal for a name [`is_plain_name`] does not accept: a table's own name, or the
/// name of a column in `table`.
fn refuse_name(name: &str, table: Option<&str>) -> StoreError {
    let shown = shown(name);
    let which = match table {
        Some(table) => format!("column name `{shown}` in table `{table}`"),
        None => format!("table name `{shown}`"),
    };
    StoreError::Schema {
        problem: format!(
            "the {which} is not allowed. A table or column name starts with a letter or an \
             underscore, holds only letters, digits and underscores, and is at most \
             {MAX_NAME_LEN} characters long (spec/app-contract.md §4.5). Rename it in \
             schema.sql."
        ),
    }
}

/// The refusal for a table named for a Windows device, such as `con` or `nul`
/// (`spec/app-contract.md §4.5`). Its snapshot files would be named `con.csv` and
/// `con.sqlite`, and Windows opens the device instead of a file for either.
fn refuse_device_name(name: &str) -> StoreError {
    StoreError::Schema {
        problem: format!(
            "the table name `{}` is not allowed. Windows uses it as the name of a device, \
             such as a printer or a serial port, so the table's snapshot files could not be \
             saved there. CON, PRN, AUX, NUL, COM1 to COM9 and LPT1 to LPT9 are refused as \
             table names in any letter case (spec/app-contract.md §4.5). Rename it in \
             schema.sql.",
            shown(name)
        ),
    }
}

/// How the materializer stores a column, decided from its declared type
/// (`spec/data-dictionary.md §2`).
///
/// SQLite has five storage classes and column *affinity*, not types: a column declared
/// `DECIMAL(18,2)` gets NUMERIC affinity and stores `12.34` as an eight-byte float. So the
/// cache table is declared with the storage the dictionary wants, and the value is typed
/// here, on the way in, from the type the author wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `VARCHAR`, `TEXT`, `DATE`, `TIME`, `TIMESTAMPTZ`, `INTERVAL`, and anything unknown:
    /// stored as text, exactly as the event spelled it.
    Text,
    /// `BIGINT`, `INTEGER` and their relatives: a 64-bit integer, parsed from the string
    /// `§2.1` says it crosses as.
    Integer,
    /// `DECIMAL(p,s)` / `NUMERIC`: text at the declared scale, with the `decimal` collation,
    /// never a float.
    Decimal {
        /// Places after the point.
        scale: u8,
    },
    /// `BOOLEAN`: `1` or `0`.
    Boolean,
    /// `JSON`, `VARCHAR[]` and any other structured type: the value's own JSON text.
    Json,
}

impl Kind {
    /// From the declared type, as `PRAGMA table_info` reports it.
    #[must_use]
    pub fn of(declared: &str) -> Self {
        let upper = declared.trim().to_ascii_uppercase();
        if upper.ends_with(']')
            || upper == "JSON"
            || upper.starts_with("STRUCT")
            || upper.starts_with("MAP")
            || upper.starts_with("LIST")
        {
            return Self::Json;
        }
        if let Some(scale) = decimal::declared_scale(&upper) {
            return Self::Decimal { scale };
        }
        if upper == "BOOLEAN" || upper == "BOOL" {
            return Self::Boolean;
        }
        if upper.starts_with("INTERVAL") {
            return Self::Text;
        }
        if upper.contains("INT") {
            return Self::Integer;
        }
        Self::Text
    }

    /// The type name the cache table declares, so SQLite's affinity agrees with the kind.
    #[must_use]
    pub fn storage(self) -> &'static str {
        match self {
            Self::Text | Self::Json => "TEXT",
            Self::Integer | Self::Boolean => "INTEGER",
            Self::Decimal { .. } => "TEXT COLLATE decimal",
        }
    }
}

/// One column of one table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    /// The column name, as written.
    pub name: String,
    /// The declared type, as written — `DECIMAL(18,2)`, `VARCHAR[]`. What the data API
    /// reports (`spec/data-api.md §1`) and what [`Kind::of`] reads.
    pub ty: String,
    /// How it is stored and typed.
    pub kind: Kind,
    /// Whether the column is `NOT NULL`.
    ///
    /// Metadata only. `spec/data-api.md §2` enforces this **before** an append, and the
    /// materialized table carries no constraint — a log line that omits the key still
    /// materializes, with NULL (`spec/app-contract.md §4.5`).
    pub not_null: bool,
}

/// One table of an app's schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    /// The table name.
    pub name: String,
    /// Its columns, in declaration order, **excluding** `id`.
    ///
    /// `id` is not a projected column: it comes from the envelope (`spec/protocol.md
    /// §4.1`), not from `d`. Keeping it out of this list means nothing can read `d.id` and
    /// let an app overwrite its own row key.
    pub columns: Vec<Column>,
}

/// One view of an app's schema (`spec/data-api.md §1`, `spec/app-contract.md §5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// The view name.
    pub name: String,
    /// The `CREATE VIEW` statement as SQLite holds it: the author's text with every
    /// `$name` rewritten to `pv_param('name')` (`params`).
    pub sql: String,
    /// The `$name` placeholders the view reads, in order of first appearance — what
    /// `/api/q/<view>` binds from the query string (`spec/data-api.md §1`).
    pub params: Vec<String>,
}

/// One index of an app's schema (`spec/app-contract.md §4.5`): a declaration the cache
/// recreates whenever its table is rebuilt. Never `UNIQUE` — [`Schema::parse`] refuses
/// that, since the cache cannot keep the promise.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    /// The index name.
    pub name: String,
    /// The table it is on.
    pub table: String,
    /// The `CREATE INDEX` statement as SQLite holds it.
    pub sql: String,
}

/// Everything a `schema.sql` declares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Schema {
    /// Tables, in name order.
    pub tables: Vec<Table>,
    /// Views, in name order.
    pub views: Vec<View>,
    /// Indexes the author declared, in name order. SQLite's own — the one behind every
    /// `id` primary key — are not listed; the table carries them.
    pub indexes: Vec<Index>,
    /// SHA-256 of the source text.
    ///
    /// This is `sys_app.schema_hash` (`spec/data-dictionary.md §3.4`), and a change to it
    /// is what forces a full rematerialization (`spec/app-contract.md §4.5`).
    pub hash: String,
    /// The DDL as it ran: the source with `$name` rewritten (`params::rewrite`). What the
    /// constraint check of `spec/data-api.md §2` executes in its throwaway database.
    pub ddl: String,
}

impl Schema {
    /// An app with no `schema.sql` at all — the `sketch` case.
    ///
    /// `spec/app-contract.md §4.5` makes the file optional and `§5.3` makes the event log
    /// a document store without it. Not an error, and not a special case anywhere above:
    /// an empty schema materializes zero tables and everything else behaves.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            hash: hash_of(""),
            ..Self::default()
        }
    }

    /// Learn what `sql` declares by running it in a throwaway in-memory database and
    /// asking the catalog.
    ///
    /// **Why executing it is the parser.** SQLite exposes no parser to safe Rust, and
    /// text-matching `CREATE TABLE` is a second SQL implementation. So the DDL runs — under
    /// the same authorizer an app's connection gets, plus permission to create — and the
    /// answer is read out of `sqlite_master` and `PRAGMA table_info`, which is "types from
    /// the engine that will execute them".
    ///
    /// **Why running an app's DDL is safe.** The database is in memory and gone when this
    /// returns; the authorizer refuses `ATTACH`, every `PRAGMA` and `load_extension()`, so
    /// nothing in the file can reach the filesystem or the real cache.
    pub fn parse(sql: &str) -> Result<Self, StoreError> {
        let mut conn = Connection::open_in_memory().map_err(StoreError::Sql)?;
        decimal::register(&conn).map_err(StoreError::Sql)?;
        params::register(&conn).map_err(StoreError::Sql)?;

        // SQLite refuses a `$name` inside a view; the framework's `pv_param('name')` is
        // what runs in its place (`spec/data-api.md §1`, `params`). The introspection
        // below uses `pragma_table_info`, which the authorizer would refuse as a PRAGMA,
        // and `run_ddl` has already taken it off.
        let ddl = params::rewrite(sql);
        run_ddl(&mut conn, &ddl)?;

        refuse_reserved(&conn)?;
        let tables = read_tables(&conn)?;
        refuse_unique(&conn, &tables)?;
        let mut schema = Self {
            tables,
            views: read_views(&conn)?,
            indexes: read_indexes(&conn)?,
            hash: hash_of(sql),
            ddl,
        };
        schema.tables.sort_by(|a, b| a.name.cmp(&b.name));
        schema.views.sort_by(|a, b| a.name.cmp(&b.name));
        schema.indexes.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(schema)
    }

    /// The table of that name, if the schema has one.
    #[must_use]
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables.iter().find(|table| table.name == name)
    }
}

/// Read the tables and their columns out of the catalog. `sqlite_%` tables are SQLite's
/// own and are not an app's.
fn read_tables(conn: &Connection) -> Result<Vec<Table>, StoreError> {
    let names = read_names(conn, "table")?;
    let mut tables = Vec::with_capacity(names.len());
    for name in names {
        if !is_plain_name(&name) {
            return Err(refuse_name(&name, None));
        }
        if crate::device_name::is_device_name(&name) {
            return Err(refuse_device_name(&name));
        }
        let mut statement = conn
            .prepare("SELECT name, type, \"notnull\" FROM pragma_table_info(?) ORDER BY cid")
            .map_err(StoreError::Sql)?;
        let rows = statement
            .query_map(rusqlite::params![name], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .map_err(StoreError::Sql)?;
        let mut columns = Vec::new();
        let mut has_id = false;
        for row in rows {
            let (column, ty, not_null) = row.map_err(StoreError::Sql)?;
            if !is_plain_name(&column) {
                return Err(refuse_name(&column, Some(&name)));
            }
            if column == ID_COLUMN {
                // Present, deliberately unprojected. See `Table::columns`.
                has_id = true;
                continue;
            }
            columns.push(Column {
                kind: Kind::of(&ty),
                name: column,
                ty,
                not_null: not_null != 0,
            });
        }
        // `spec/app-contract.md §4.5`: every table needs `id VARCHAR PRIMARY KEY`. A load
        // refusal rather than a lint finding (`PV106`), because `§4.5` groups events by `id`: a
        // table without one cannot be materialized at all.
        if !has_id {
            return Err(StoreError::Schema {
                problem: format!(
                    "table `{name}` has no `id VARCHAR` column; \
                     spec/app-contract.md §4.5 requires one and §4.5 keys every row by it"
                ),
            });
        }
        tables.push(Table { name, columns });
    }
    Ok(tables)
}

/// Run the statements of a `schema.sql` on `conn`, a new in-memory database, the way both
/// the parser and the constraint check before an append run them, and take the authorizer
/// and the limits off again afterward.
///
/// The statements run under [`sandbox::authorize_ddl`], with foreign keys off, because
/// `spec/app-contract.md §4.5` accepts a `REFERENCES` clause and does not enforce it and
/// the bundled SQLite enforces one by default. They also run within [`DDL_DEADLINE`],
/// [`DDL_MAX_LENGTH`] and [`DDL_MAX_PAGES`], so a statement that computes rows without end,
/// such as a recursive query in a `CREATE TABLE ... AS SELECT`, is stopped with a message
/// that names the cause instead of holding the app loader or the linter and taking memory.
pub(crate) fn run_ddl(conn: &mut Connection, ddl: &str) -> Result<(), StoreError> {
    conn.execute_batch("PRAGMA foreign_keys = OFF;")
        .map_err(StoreError::Sql)?;
    let pages: i64 = conn
        .pragma_query_value(None, "max_page_count", |row| row.get(0))
        .map_err(StoreError::Sql)?;
    conn.pragma_update(None, "max_page_count", DDL_MAX_PAGES)
        .map_err(StoreError::Sql)?;
    let length = conn
        .set_limit(Limit::SQLITE_LIMIT_LENGTH, DDL_MAX_LENGTH)
        .map_err(StoreError::Sql)?;
    let started = Instant::now();
    conn.progress_handler(
        DDL_PROGRESS_STEPS,
        Some(move || started.elapsed() > DDL_DEADLINE),
    )
    .map_err(StoreError::Sql)?;
    conn.authorizer(Some(sandbox::authorize_ddl))
        .map_err(StoreError::Sql)?;

    let ran = conn.execute_batch(ddl);

    conn.authorizer::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>(None)
        .map_err(StoreError::Sql)?;
    conn.progress_handler(0, None::<fn() -> bool>)
        .map_err(StoreError::Sql)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, length)
        .map_err(StoreError::Sql)?;
    conn.pragma_update(None, "max_page_count", pages)
        .map_err(StoreError::Sql)?;
    ran.map_err(|source| StoreError::Schema {
        problem: ddl_problem(&source),
    })
}

/// What a person reads when the statements of a `schema.sql` fail: the engine's own first
/// line, or, when one of [`run_ddl`]'s limits stopped them, which limit and what to remove.
fn ddl_problem(error: &rusqlite::Error) -> String {
    let what = match error.sqlite_error_code() {
        Some(ErrorCode::OperationInterrupted) => format!(
            "running it took more than {} seconds",
            DDL_DEADLINE.as_secs()
        ),
        Some(ErrorCode::TooBig) => {
            format!("it builds a value longer than {DDL_MAX_LENGTH} bytes")
        }
        Some(ErrorCode::DiskFull) => format!(
            "it stores more than {} MB of data",
            DDL_MAX_PAGES * 4_096 / 1_000_000
        ),
        _ => return first_line(&error.to_string()),
    };
    format!(
        "{what}, so it was stopped. A schema.sql only declares tables, views and indexes. \
         Remove any statement that builds rows, such as CREATE TABLE ... AS SELECT or \
         INSERT, and load the app again."
    )
}

/// `spec/data-dictionary.md §5`: no table, view or index of an app's may start with
/// [`RESERVED_PREFIX`]. The framework drops and recreates its own tables of such names on
/// every rebuild, so an app's table of one of them would lose its rows to the framework's.
fn refuse_reserved(conn: &Connection) -> Result<(), StoreError> {
    let mut statement = conn
        .prepare(
            "SELECT type, name FROM sqlite_master \
             WHERE type IN ('table', 'view', 'index') AND sql IS NOT NULL ORDER BY name",
        )
        .map_err(StoreError::Sql)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(StoreError::Sql)?;
    for row in rows {
        let (kind, name) = row.map_err(StoreError::Sql)?;
        let reserved = name
            .get(..RESERVED_PREFIX.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(RESERVED_PREFIX));
        if reserved {
            return Err(StoreError::Schema {
                problem: format!(
                    "the {kind} name `{}` is not allowed. Names that start with \
                     `{RESERVED_PREFIX}` belong to the framework's own tables \
                     (spec/data-dictionary.md §5). Rename it in schema.sql.",
                    shown(&name)
                ),
            });
        }
    }
    Ok(())
}

fn read_names(conn: &Connection, kind: &str) -> Result<Vec<String>, StoreError> {
    let mut statement = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = ? AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .map_err(StoreError::Sql)?;
    let rows = statement
        .query_map(rusqlite::params![kind], |row| row.get::<_, String>(0))
        .map_err(StoreError::Sql)?;
    let mut names = Vec::new();
    for row in rows {
        names.push(row.map_err(StoreError::Sql)?);
    }
    Ok(names)
}

fn read_views(conn: &Connection) -> Result<Vec<View>, StoreError> {
    let mut statement = conn
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'view' ORDER BY name")
        .map_err(StoreError::Sql)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(StoreError::Sql)?;
    let mut views = Vec::new();
    for row in rows {
        let (name, sql) = row.map_err(StoreError::Sql)?;
        let params = params::placeholders(&sql);
        views.push(View { name, sql, params });
    }
    Ok(views)
}

/// `spec/app-contract.md §4.5`: no uniqueness beyond `id`'s primary key.
///
/// The cache cannot enforce a `UNIQUE`: two devices' logs may both claim a value, and
/// `spec/protocol.md §4.5` keeps both rows. A check that held only inside one batch would
/// be a promise half kept, so the whole schema is refused. SQLite reports every unique
/// index a table has with its origin — `pk` for the primary key's, `u` for a `UNIQUE`
/// clause's, `c` for a `CREATE UNIQUE INDEX` — and the first `u` or `c` is the refusal.
fn refuse_unique(conn: &Connection, tables: &[Table]) -> Result<(), StoreError> {
    for table in tables {
        let mut list = conn
            .prepare(
                "SELECT name, origin FROM pragma_index_list(?) \
                 WHERE \"unique\" = 1 AND origin IN ('u', 'c') ORDER BY seq",
            )
            .map_err(StoreError::Sql)?;
        let mut rows = list
            .query_map(rusqlite::params![table.name], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(StoreError::Sql)?;
        let Some(first) = rows.next() else {
            continue;
        };
        let (index, origin) = first.map_err(StoreError::Sql)?;
        let mut info = conn
            .prepare("SELECT name FROM pragma_index_info(?) ORDER BY seqno")
            .map_err(StoreError::Sql)?;
        let columns = info
            .query_map(rusqlite::params![index], |row| row.get::<_, String>(0))
            .map_err(StoreError::Sql)?
            .collect::<Result<Vec<String>, _>>()
            .map_err(StoreError::Sql)?
            .join(", ");
        let named = if origin == "c" {
            format!(" as index `{index}`")
        } else {
            String::new()
        };
        return Err(StoreError::Schema {
            problem: format!(
                "table `{}` declares UNIQUE on ({columns}){named}: the cache cannot enforce \
                 it — two devices' logs may both claim a value and spec/protocol.md §4.5 \
                 keeps both rows; spec/app-contract.md §4.5 makes `id` the one key the log \
                 guarantees",
                table.name
            ),
        });
    }
    Ok(())
}

/// The indexes the author wrote. An index SQLite made for itself — the one behind a
/// `PRIMARY KEY` — has no `sql` in the catalog and is not one.
fn read_indexes(conn: &Connection) -> Result<Vec<Index>, StoreError> {
    let mut statement = conn
        .prepare(
            "SELECT name, tbl_name, sql FROM sqlite_master WHERE type = 'index' \
             AND sql IS NOT NULL ORDER BY name",
        )
        .map_err(StoreError::Sql)?;
    let rows = statement
        .query_map([], |row| {
            Ok(Index {
                name: row.get::<_, String>(0)?,
                table: row.get::<_, String>(1)?,
                sql: row.get::<_, String>(2)?,
            })
        })
        .map_err(StoreError::Sql)?;
    let mut indexes = Vec::new();
    for row in rows {
        indexes.push(row.map_err(StoreError::Sql)?);
    }
    Ok(indexes)
}

/// SHA-256, lowercase hex. `sys_app.schema_hash` (`spec/data-dictionary.md §3.4`).
pub(crate) fn hash_of(sql: &str) -> String {
    let digest = Sha256::digest(sql.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        // Writing to a String cannot fail; the result is discarded rather than unwrapped
        // because `AGENTS.md` forbids unwrap outside tests.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The first line of an engine error is the part a person reads.
pub(crate) fn first_line(message: &str) -> String {
    message.lines().next().unwrap_or(message).to_owned()
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The whole point of introspecting rather than matching text: a schema written the
    /// way a person writes one, with the words `CREATE TABLE` in a comment and inside a
    /// string literal, still yields the right columns, with their declared types verbatim.
    #[test]
    fn a_schema_is_read_from_the_catalog_not_from_the_text() {
        let schema = Schema::parse(
            "-- this comment says CREATE TABLE and must not be read as one
             CREATE TABLE node (
                 id     VARCHAR PRIMARY KEY,
                 kind   VARCHAR NOT NULL,
                 \"text\" VARCHAR NOT NULL,
                 amount DECIMAL(18,2),
                 tags   VARCHAR[],
                 ok     BOOLEAN,
                 n      BIGINT,
                 CHECK (kind IN ('q', 'a'))
             );
             CREATE VIEW v_leaves AS SELECT id FROM node WHERE kind = 'CREATE TABLE';",
        )
        .unwrap();

        let node = schema.table("node").unwrap();
        let names: Vec<&str> = node.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["kind", "text", "amount", "tags", "ok", "n"],
            "`id` is not projected"
        );

        let by = |name: &str| node.columns.iter().find(|c| c.name == name).unwrap();
        assert_eq!(by("amount").ty, "DECIMAL(18,2)", "as the author spelled it");
        assert_eq!(by("amount").kind, Kind::Decimal { scale: 2 });
        assert_eq!(by("tags").ty, "VARCHAR[]");
        assert_eq!(by("tags").kind, Kind::Json);
        assert_eq!(by("ok").kind, Kind::Boolean);
        assert_eq!(by("n").kind, Kind::Integer);
        assert_eq!(by("kind").kind, Kind::Text);
        assert!(by("kind").not_null);
        assert!(!by("amount").not_null);

        assert_eq!(schema.views.len(), 1);
        assert_eq!(schema.views[0].name, "v_leaves");
        assert!(schema.views[0].sql.starts_with("CREATE VIEW v_leaves"));
        assert!(schema.views[0].params.is_empty());
    }

    /// `spec/data-api.md §1` — a view may read `$name`, which SQLite alone refuses
    /// ("parameters are not allowed in views"); the schema loads with the placeholder
    /// rewritten to the framework's function and the view knows its names.
    #[test]
    fn a_view_may_read_a_named_placeholder() {
        let source = "CREATE TABLE fill (id VARCHAR PRIMARY KEY, due_on DATE);
             CREATE VIEW v_upcoming AS SELECT id FROM fill
               WHERE due_on <= date('now', '+' || $days || ' days') AND $days IS NOT NULL;";
        let schema = Schema::parse(source).unwrap();
        assert_eq!(schema.views[0].params, vec!["days"]);
        assert!(
            schema.views[0].sql.contains("pv_param('days')"),
            "{}",
            schema.views[0].sql
        );
        assert!(!schema.ddl.contains("$days"));
        assert_eq!(
            schema.hash,
            hash_of(source),
            "the hash is over the author's text"
        );
    }

    #[test]
    fn kinds_follow_the_dictionary() {
        assert_eq!(Kind::of("VARCHAR"), Kind::Text);
        assert_eq!(Kind::of("DATE"), Kind::Text);
        assert_eq!(Kind::of("TIMESTAMPTZ"), Kind::Text);
        assert_eq!(Kind::of("INTERVAL"), Kind::Text);
        assert_eq!(Kind::of("TIME"), Kind::Text);
        assert_eq!(Kind::of("BIGINT"), Kind::Integer);
        assert_eq!(Kind::of("integer"), Kind::Integer);
        assert_eq!(Kind::of("DECIMAL(9,4)"), Kind::Decimal { scale: 4 });
        assert_eq!(Kind::of("BOOLEAN"), Kind::Boolean);
        assert_eq!(Kind::of("JSON"), Kind::Json);
        assert_eq!(Kind::of("VARCHAR[]"), Kind::Json);
        assert_eq!(Kind::Decimal { scale: 2 }.storage(), "TEXT COLLATE decimal");
        assert_eq!(Kind::Boolean.storage(), "INTEGER");
    }

    /// `spec/app-contract.md §4.5`. Refused at load, because `§4.5` has nothing to group by.
    #[test]
    fn a_table_without_an_id_column_is_refused() {
        let error = Schema::parse("CREATE TABLE bad (name VARCHAR);").unwrap_err();
        assert!(error.to_string().contains("bad"), "{error}");
        assert!(error.to_string().contains("id"), "{error}");
    }

    /// The introspection database is sandboxed, so a `schema.sql` that tries to reach the
    /// filesystem or the engine's settings fails there rather than against the real cache.
    #[test]
    fn a_schema_that_reaches_outside_is_refused() {
        for sql in [
            "ATTACH 'leak.sqlite' AS leak;",
            "PRAGMA journal_mode = WAL;",
            "SELECT load_extension('x');",
        ] {
            let error = Schema::parse(sql).unwrap_err();
            assert!(
                error.to_string().to_lowercase().contains("not authorized"),
                "{sql}: {error}"
            );
        }
    }

    /// A query that never ends, written as an infinite count so that it holds no rows.
    pub(crate) const SPIN: &str = "CREATE TABLE spin AS SELECT 'x' AS id, count(*) AS n FROM \
         (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT x FROM c);";

    /// A `schema.sql` that never finishes is stopped at the deadline with a message that
    /// says what to remove, so neither the app loader nor the linter waits for it forever.
    #[test]
    fn a_schema_that_never_finishes_is_stopped_at_the_deadline() {
        let started = std::time::Instant::now();
        let error = Schema::parse(SPIN).unwrap_err().to_string();
        assert!(
            started.elapsed() < DDL_DEADLINE * 5,
            "{:?}",
            started.elapsed()
        );
        assert!(error.contains("more than 2 seconds"), "{error}");
        assert!(error.contains("CREATE TABLE ... AS SELECT"), "{error}");
    }

    /// A value longer than the length limit is refused while the file runs, before it can
    /// take memory the node needs.
    #[test]
    fn a_schema_that_builds_a_huge_value_is_stopped() {
        let error = Schema::parse(
            "CREATE TABLE big AS WITH RECURSIVE c(x, n) AS \
             (SELECT 'ab', 0 UNION ALL SELECT x || x, n + 1 FROM c WHERE n < 22) \
             SELECT max(x) AS id FROM c;",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("longer than"), "{error}");
    }

    /// Rows past the size limit are refused too: a file that stores more than a few
    /// megabytes is not declaring tables. Forty rows of half a megabyte each reach the
    /// limit in a few steps, so even a slow machine meets it long before the deadline.
    #[test]
    fn a_schema_that_stores_too_much_is_stopped() {
        let error = Schema::parse(
            "CREATE TABLE seed AS WITH RECURSIVE c(x) AS \
             (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 40) \
             SELECT printf('%d', x) AS id, zeroblob(500000) AS pad FROM c;",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("more than"), "{error}");
        assert!(error.contains("MB"), "{error}");
    }

    /// `spec/app-contract.md §4.5` — the file is optional, and its absence is ordinary.
    #[test]
    fn an_app_with_no_schema_has_no_tables() {
        let schema = Schema::empty();
        assert!(schema.tables.is_empty());
        assert!(schema.views.is_empty());
    }

    /// The framework's own schema parses, and holds exactly the tables
    /// `spec/data-dictionary.md §3` says are replicated.
    ///
    /// A unit test rather than something the bootstrap discovers: a bad `sys.sql` breaks
    /// `Node::open`, so without this every test in `tests/bootstrap.rs` fails at once with
    /// a parser error and none of them says which line.
    #[test]
    fn the_framework_schema_parses_and_matches_the_dictionary() {
        let schema = Schema::parse(crate::store::SYS_DDL).unwrap();

        let names: Vec<&str> = schema.tables.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "sys_app",
                "sys_app_grant",
                "sys_audit",
                "sys_cluster",
                "sys_device",
                "sys_device_revocation",
                "sys_node",
                "sys_node_revocation",
                "sys_setting",
                "sys_snapshot",
            ]
        );

        // §3.3, §3.7, §3.7b and §3.8 are local-store-only and are not event-sourced into
        // data/_sys/, so they must not appear; §3.11 is reserved and unimplemented.
        for absent in [
            "sys_pairing",
            "sys_peer",
            "sys_endpoint",
            "sys_sync_state",
            "sys_migration",
        ] {
            assert!(schema.table(absent).is_none(), "{absent} should not exist");
        }

        let audit = schema.table("sys_audit").unwrap();
        assert!(audit.columns.iter().any(|c| c.name == "at"), "{audit:?}");

        // §4's views, less `v_health`, which the materializer creates over `pv_health`
        // rather than this file (see sys.sql).
        let views: Vec<&str> = schema.views.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(
            views,
            vec!["v_app_nav", "v_audit_recent", "v_device_active"]
        );
    }

    /// `spec/data-dictionary.md §3.4` — the hash is what triggers rematerialization, so it
    /// has to change when the text does and not otherwise.
    #[test]
    fn the_hash_follows_the_text() {
        let a = Schema::parse("CREATE TABLE t (id VARCHAR PRIMARY KEY);").unwrap();
        let b = Schema::parse("CREATE TABLE t (id VARCHAR PRIMARY KEY);").unwrap();
        let c = Schema::parse("CREATE TABLE t (id VARCHAR PRIMARY KEY, x VARCHAR);").unwrap();
        assert_eq!(a.hash, b.hash);
        assert_ne!(a.hash, c.hash);
        assert_eq!(a.hash.len(), 64);
    }
}
