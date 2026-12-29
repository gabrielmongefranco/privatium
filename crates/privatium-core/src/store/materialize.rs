// This file is part of Privatium
// crates/privatium-core/src/store/materialize.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-01
// Last Modified: 2026-12-28
// Summary: spec/protocol.md §4.5 in Rust over the staged log — the full replay that is the definition,
//          the incremental apply that has to agree with it byte for byte, with or without
//          comparing each event against the row's stored rank, the log tail a restore
//          applies over a snapshot (§5.3), and the one projection from a JSON `d` to typed
//          columns (spec/data-dictionary.md §2.1) that all three share.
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

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rusqlite::Connection;
use rusqlite::types::Value;
use serde_json::value::RawValue;

use crate::store::StoreError;
use crate::store::decimal::Decimal;
use crate::store::events::{Event, Op, winners};
use crate::store::schema::{Column, ID_COLUMN, Kind, Table};

/// Ids whose winning event is a tombstone (`spec/protocol.md §4.6`).
///
/// Derived, disposable, and in `cache/` — the set the data API consults to refuse a
/// client-supplied ULID that has been deleted. Prefixed `pv_`, which
/// `spec/data-dictionary.md §5` reserves and `Schema::parse` refuses in an app's names, so
/// it cannot collide with a table an app declared.
pub(crate) const TOMBSTONE_TABLE: &str = "pv_tombstone";

/// The rank of every row's winning event (`spec/protocol.md §4.5`), one row per
/// `(tbl, id)` the log names, declared or not, whatever the winner's `op`.
///
/// What lets an event that arrived from another device be applied without a replay: it
/// changes the row only when it ranks after the winner recorded here. Derived and
/// disposable like the tombstone set, rebuilt with it from the whole log on every tier,
/// and never in a snapshot.
pub(crate) const RANK_TABLE: &str = "pv_rank";

/// Where one event stands in `spec/protocol.md §4.5`'s order: `(lam, ts, dev)`
/// ascending, the last one winning, with `seq` as the final tie-break the replay also
/// uses, so two lines from one device that agree on all three still order the same way
/// every time. The derived order compares the fields in that sequence, and a missing
/// `ts` sorts before every present one, as it does in the replay.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rank {
    /// The Lamport counter (`§4.3`).
    pub lam: u64,
    /// The `ts` as written, compared as text, which for RFC 3339 UTC is time order.
    pub ts: Option<String>,
    /// The device that wrote the event.
    pub dev: String,
    /// The event's `seq` in its device's log.
    pub seq: u64,
}

impl Rank {
    /// The rank as a borrowed key, the shape the replay compares.
    pub(crate) fn key(&self) -> (u64, Option<&str>, &str, u64) {
        (self.lam, self.ts.as_deref(), &self.dev, self.seq)
    }

    /// The rank of the event `offset` places into a batch that starts at this one:
    /// `spec/protocol.md §4.1` gives a batch one `ts`, one device, and contiguous `seq`
    /// and `lam`.
    #[must_use]
    pub fn nth(&self, offset: u64) -> Self {
        Self {
            lam: self.lam.saturating_add(offset),
            ts: self.ts.clone(),
            dev: self.dev.clone(),
            seq: self.seq.saturating_add(offset),
        }
    }
}

/// One event as the incremental apply takes it.
pub(crate) struct Change<'a> {
    pub tbl: &'a str,
    pub id: &'a str,
    pub op: Op,
    /// The raw JSON text of `d`; `None` for a `del`.
    pub d: Option<&'a str>,
    pub rank: (u64, Option<&'a str>, &'a str, u64),
}

impl Event {
    /// This event as a [`Change`] for [`apply`].
    pub(crate) fn change(&self) -> Change<'_> {
        Change {
            tbl: &self.tbl,
            id: &self.id,
            op: self.op,
            d: self.d.as_deref(),
            rank: self.rank(),
        }
    }
}

/// `CREATE TABLE` for one declared table: `id` first, then every column with the storage
/// its kind wants — and no constraint but the key, so a table loaded from a snapshot tier
/// is indistinguishable from one replayed. This is also the text of a snapshot's
/// `schema.sql` (`§5.1`), which is how tier 2 "creates tables from `schema.sql`" without
/// executing a file: the file is checked equal to this rendering and this is run.
pub(crate) fn create_table_sql(table: &Table) -> String {
    let mut out = format!(
        "CREATE TABLE {} ({ID_COLUMN} TEXT PRIMARY KEY",
        quote_ident(&table.name)
    );
    for column in &table.columns {
        let _ = write!(
            out,
            ", {} {} /* {} */",
            quote_ident(&column.name),
            column.kind.storage(),
            column.ty.replace("*/", "* /")
        );
    }
    out.push_str(");");
    out
}

/// Drop and recreate every declared table, empty.
///
/// Every write here names `main.` explicitly. While a snapshot file is attached for a tier
/// 1 load, an unqualified name that is absent from `main` — which is every name in a
/// freshly created cache — resolves to the attached database, and the first thing this
/// would do is try to drop the snapshot's own table.
pub(crate) fn create_tables(conn: &Connection, tables: &[Table]) -> Result<(), StoreError> {
    for table in tables {
        conn.execute_batch(&format!(
            "DROP TABLE IF EXISTS main.{};\n{}",
            quote_ident(&table.name),
            create_table_sql(table)
        ))
        .map_err(StoreError::Sql)?;
    }
    Ok(())
}

/// `INSERT` for one table, `id` then the declared columns, all bound.
pub(crate) fn insert_sql(table: &Table) -> String {
    let mut columns = String::from(ID_COLUMN);
    let mut marks = String::from("?");
    for column in &table.columns {
        let _ = write!(columns, ", {}", quote_ident(&column.name));
        marks.push_str(", ?");
    }
    format!(
        "INSERT INTO main.{} ({columns}) VALUES ({marks})",
        quote_ident(&table.name)
    )
}

/// `§4.5` steps 1 to 4 for every declared table over `events`, into freshly created
/// tables. The definition; everything else must agree with it.
pub(crate) fn replay(
    conn: &Connection,
    tables: &[Table],
    events: &[Event],
) -> Result<(), StoreError> {
    let winners = winners(events);
    create_tables(conn, tables)?;
    for table in tables {
        let mut insert = conn.prepare(&insert_sql(table)).map_err(StoreError::Sql)?;
        for ((tbl, id), event) in &winners {
            if *tbl != table.name || event.op != Op::Put {
                continue;
            }
            let row = project(table, id, event.d.as_deref());
            insert
                .execute(rusqlite::params_from_iter(row))
                .map_err(StoreError::Sql)?;
        }
    }
    Ok(())
}

/// The tombstone set and the rank table, from the same ranking (`spec/protocol.md §4.5`,
/// `§4.6`): every `(tbl, id)` whose winner is a `del`, and every `(tbl, id)`'s winning
/// rank.
///
/// **Scope is every `tbl` in the app's log, not only the tables `schema.sql` declares.**
/// `spec/data-api.md §2` accepts writes to an app with no `schema.sql`, so a schema-less
/// app's tables exist only as `tbl` values in its log, and `§4.6` still requires the data
/// API to refuse a client-supplied `id` that names a tombstoned row there. A received
/// event for such a table is ranked like any other.
///
/// **A snapshot never carries either table.** `§5.1`'s artefacts are one file per
/// *declared* table, and these span undeclared ones too, so a restore from tier 1 or 2
/// rebuilds them from the whole log exactly as tier 3 does — which is what keeps
/// `docs/plans/phase-1.md §2.5`'s equality true for the tombstones and the ranks as well
/// as the tables.
pub(crate) fn rebuild_winners(conn: &Connection, events: &[Event]) -> Result<(), StoreError> {
    conn.execute_batch(&format!(
        "DROP TABLE IF EXISTS main.{TOMBSTONE_TABLE};
         CREATE TABLE {TOMBSTONE_TABLE} (tbl TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY (tbl, id));
         DROP TABLE IF EXISTS main.{RANK_TABLE};
         CREATE TABLE {RANK_TABLE} (tbl TEXT NOT NULL, id TEXT NOT NULL, lam INTEGER NOT NULL,
             ts TEXT, dev TEXT NOT NULL, seq INTEGER NOT NULL, PRIMARY KEY (tbl, id)) WITHOUT ROWID;"
    ))
    .map_err(StoreError::Sql)?;
    let mut tombstone = conn
        .prepare(&format!(
            "INSERT INTO main.{TOMBSTONE_TABLE} (tbl, id) VALUES (?, ?)"
        ))
        .map_err(StoreError::Sql)?;
    let mut rank = conn.prepare(&insert_rank_sql()).map_err(StoreError::Sql)?;
    for ((tbl, id), event) in winners(events) {
        if event.op == Op::Del {
            tombstone
                .execute(rusqlite::params![tbl, id])
                .map_err(StoreError::Sql)?;
        }
        rank.execute(rank_params(tbl, id, event.rank()))
            .map_err(StoreError::Sql)?;
    }
    Ok(())
}

/// Write one row's rank, replacing what was recorded for it.
fn insert_rank_sql() -> String {
    format!(
        "INSERT OR REPLACE INTO main.{RANK_TABLE} (tbl, id, lam, ts, dev, seq) \
         VALUES (?, ?, ?, ?, ?, ?)"
    )
}

/// The bound values for [`insert_rank_sql`]. `lam` and `seq` are stored as the signed
/// integer with the same bits, which is all SQLite holds, and [`stored_rank`] reads them
/// back the same way, so a value past `i64::MAX` that a line written by hand may carry
/// survives the round trip. They are compared only in Rust, never in SQL.
fn rank_params<'a>(
    tbl: &'a str,
    id: &'a str,
    (lam, ts, dev, seq): (u64, Option<&'a str>, &'a str, u64),
) -> impl rusqlite::Params + 'a {
    (tbl, id, lam.cast_signed(), ts, dev, seq.cast_signed())
}

/// The rank recorded for `(tbl, id)`, or `None` when the log names no such row.
pub(crate) fn stored_rank(
    conn: &Connection,
    tbl: &str,
    id: &str,
) -> Result<Option<Rank>, StoreError> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        &format!("SELECT lam, ts, dev, seq FROM main.{RANK_TABLE} WHERE tbl = ? AND id = ?"),
        rusqlite::params![tbl, id],
        |row| {
            Ok(Rank {
                lam: row.get::<_, i64>(0)?.cast_unsigned(),
                ts: row.get(1)?,
                dev: row.get(2)?,
                seq: row.get::<_, i64>(3)?.cast_unsigned(),
            })
        },
    )
    .optional()
    .map_err(StoreError::Sql)
}

/// The log tail over loaded tables (`§5.3`): every event with `lam > hi_lam`, applied as
/// delete-then-insert of each table's `§4.5` winner among the tail.
///
/// Overwriting without comparing is correct for the same reason it is for this node's
/// own events in [`apply`]: every tail event is causally after everything the snapshot holds — the applicability checks in `restore`
/// guarantee that, and a snapshot for which they do not hold is never loaded.
pub(crate) fn apply_tail(
    conn: &Connection,
    tables: &[Table],
    events: &[Event],
    hi_lam: u64,
) -> Result<(), StoreError> {
    let tail: Vec<Event> = events.iter().filter(|e| e.lam > hi_lam).cloned().collect();
    let winners = winners(&tail);
    for table in tables {
        let mut delete = conn
            .prepare(&format!(
                "DELETE FROM main.{} WHERE {ID_COLUMN} = ?",
                quote_ident(&table.name)
            ))
            .map_err(StoreError::Sql)?;
        let mut insert = conn.prepare(&insert_sql(table)).map_err(StoreError::Sql)?;
        for ((tbl, id), event) in &winners {
            if *tbl != table.name {
                continue;
            }
            delete
                .execute(rusqlite::params![id])
                .map_err(StoreError::Sql)?;
            if event.op == Op::Put {
                insert
                    .execute(rusqlite::params_from_iter(project(
                        table,
                        id,
                        event.d.as_deref(),
                    )))
                    .map_err(StoreError::Sql)?;
            }
        }
    }
    Ok(())
}

/// Apply one event without re-reading the log (`docs/plans/phase-1.md §2.3`), and say
/// whether it changed the row.
///
/// **This is a `DELETE` followed by an `INSERT`, and that is not a violation of
/// `AGENTS.md` invariant 3.** Invariant 3 governs **log files**, which are never touched
/// here; `cache/<slug>.sqlite` is a derived artefact that `spec/protocol.md §3.1` says may
/// be deleted entirely without losing anything. Do not "fix" this into an append.
///
/// **When the comparison is skipped.** An event this node just wrote gets `§4.3`'s
/// `max(lam_local, lam_max_seen) + 1`, the highest `lam` in the app, so `§4.5` makes it
/// the winner for its `id` whatever else the log holds, and `compare` is `false`: its
/// rank is recorded and nothing is read. An event another device wrote may rank below
/// the row's current winner, so a received event is applied with `compare` set: it is
/// read against the rank recorded in [`RANK_TABLE`] and changes nothing unless it ranks
/// after it, for a `put`, a `del` and an `op` this version does not know alike
/// (`spec/protocol.md §4.5`). A row with no recorded rank has no event yet, so anything
/// wins it.
///
/// The lines the node appended to its own `_sys` file are applied with `compare` set too
/// ([`Store::refresh_own`](super::Store::refresh_own)), although this node wrote them.
/// An app's log is scanned again before each append whenever it moved behind the
/// tables, which is what makes the `max` above true for an app's event. The `_sys` log
/// is not, so an own `_sys` event can carry a `lam` below one the tables already hold.
///
/// **Where the comparison and the replay can part.** An event whose rank equals the
/// recorded winner's in all four parts changes nothing here. The replay keeps whichever
/// of two such events it reads first, which depends on the files they are in, so a
/// caller that must equal the replay rebuilds when it meets one.
pub(crate) fn apply(
    conn: &Connection,
    table: Option<&Table>,
    change: &Change<'_>,
    compare: bool,
) -> Result<bool, StoreError> {
    let Change {
        tbl,
        id,
        op,
        d,
        rank,
    } = *change;
    if compare
        && let Some(current) = stored_rank(conn, tbl, id)?
        && current.key() >= rank
    {
        return Ok(false);
    }
    conn.execute(&insert_rank_sql(), rank_params(tbl, id, rank))
        .map_err(StoreError::Sql)?;

    // The tombstone set, for **every** table, declared or not — it mirrors
    // `rebuild_winners`, whose scope is every `tbl` in the log. Delete before insert, so
    // a second `del` on the same id does not add a second row: the replay produces one
    // row per *currently* tombstoned id, and `docs/plans/phase-1.md §2.5` requires this
    // path to match it.
    conn.execute(
        &format!("DELETE FROM main.{TOMBSTONE_TABLE} WHERE tbl = ? AND id = ?"),
        rusqlite::params![tbl, id],
    )
    .map_err(StoreError::Sql)?;
    if op == Op::Del {
        conn.execute(
            &format!("INSERT INTO main.{TOMBSTONE_TABLE} (tbl, id) VALUES (?, ?)"),
            rusqlite::params![tbl, id],
        )
        .map_err(StoreError::Sql)?;
    }

    // The table itself, only if `schema.sql` declares one. An event for a table it does
    // not is ordinary: a schema-less app has none at all (`spec/app-contract.md §5.3`).
    // A winning `op` this version does not know leaves no row, as in the replay.
    let Some(table) = table else {
        return Ok(true);
    };
    conn.execute(
        &format!(
            "DELETE FROM main.{} WHERE {ID_COLUMN} = ?",
            quote_ident(&table.name)
        ),
        rusqlite::params![id],
    )
    .map_err(StoreError::Sql)?;
    if op == Op::Put {
        conn.execute(
            &insert_sql(table),
            rusqlite::params_from_iter(project(table, id, d)),
        )
        .map_err(StoreError::Sql)?;
    }
    Ok(true)
}

// ---------------------------------------------------------------------------------------
// The projection (spec/data-dictionary.md §2.1)
// ---------------------------------------------------------------------------------------

/// The row for `id` from `d`: `id`, then one typed value per declared column.
///
/// `id` comes from the envelope (`§4.1`), never from `d`. A `d` that happens to carry an
/// `id` key is an unprojected key like any other, which is `§4.5`'s own paragraph: keys no
/// column matches are simply not projected and are still in the log next time. A `d` that
/// is not a JSON object projects as all NULLs.
///
/// One function serves the replay, the incremental apply and the tail, which is what
/// makes `docs/plans/phase-1.md §2.5`'s equality structural rather than a coincidence.
pub(crate) fn project(table: &Table, id: &str, d: Option<&str>) -> Vec<Value> {
    let fields: BTreeMap<String, Box<RawValue>> = d
        .and_then(|d| serde_json::from_str(d).ok())
        .unwrap_or_default();
    let mut row = Vec::with_capacity(table.columns.len() + 1);
    row.push(Value::Text(id.to_owned()));
    for column in &table.columns {
        row.push(typed(column, fields.get(&column.name).map(|raw| raw.get())));
    }
    row
}

/// One JSON value, as its raw text, typed by the column it lands in (`§2.1`).
///
/// A value that does not parse as its declared type materializes as NULL rather than
/// failing the replay: the log line cannot be corrected (`§3.1`), so a rejection here would
/// stop the app forever over one hand-typed field. The data API validates before it
/// appends, which is where a wrong value is refused.
pub(crate) fn typed(column: &Column, raw: Option<&str>) -> Value {
    let Some(raw) = raw.map(str::trim) else {
        return Value::Null;
    };
    if raw == "null" {
        return Value::Null;
    }
    let scalar = Scalar::of(raw);
    match column.kind {
        Kind::Json => Value::Text(raw.to_owned()),
        Kind::Text => match scalar {
            Scalar::Str(s) => Value::Text(s),
            Scalar::Bool(b) => Value::Text(b.to_string()),
            Scalar::Number(n) => Value::Text(n.to_owned()),
            Scalar::Structured => Value::Text(raw.to_owned()),
        },
        Kind::Integer => match scalar {
            Scalar::Str(s) => s.trim().parse::<i64>().map_or(Value::Null, Value::Integer),
            Scalar::Number(n) => n.parse::<i64>().map_or(Value::Null, Value::Integer),
            Scalar::Bool(b) => Value::Integer(i64::from(b)),
            Scalar::Structured => Value::Null,
        },
        Kind::Decimal { scale } => {
            let text = match scalar {
                Scalar::Str(s) => s,
                Scalar::Number(n) => n.to_owned(),
                _ => return Value::Null,
            };
            decimal_text(&text, scale)
        }
        Kind::Boolean => match scalar {
            Scalar::Bool(b) => Value::Integer(i64::from(b)),
            Scalar::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "1" => Value::Integer(1),
                "false" | "0" => Value::Integer(0),
                _ => Value::Null,
            },
            Scalar::Number(n) => match n {
                "1" => Value::Integer(1),
                "0" => Value::Integer(0),
                _ => Value::Null,
            },
            Scalar::Structured => Value::Null,
        },
    }
}

/// A text value read back from a CSV file, typed the same way (`§5.3`, tier 2: no
/// inference — the schema types it).
pub(crate) fn typed_text(column: &Column, text: Option<&str>) -> Value {
    let Some(text) = text else {
        return Value::Null;
    };
    match column.kind {
        Kind::Json | Kind::Text => Value::Text(text.to_owned()),
        Kind::Integer => text
            .trim()
            .parse::<i64>()
            .map_or(Value::Null, Value::Integer),
        Kind::Decimal { scale } => decimal_text(text, scale),
        Kind::Boolean => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Value::Integer(1),
            "false" | "0" => Value::Integer(0),
            _ => Value::Null,
        },
    }
}

/// A decimal padded or rounded to the column's scale, or NULL when it is not a decimal or
/// would no longer fit the digit limit at that scale, as the write path refuses it.
fn decimal_text(text: &str, scale: u8) -> Value {
    Decimal::parse(text)
        .and_then(|d| d.checked_with_scale(scale))
        .map_or(Value::Null, |d| Value::Text(d.to_string()))
}

/// What a raw JSON value is, by its first character — which is all `§2.1` needs.
enum Scalar<'a> {
    Str(String),
    Bool(bool),
    /// The number's own digits, untouched: `12.34` stays `12.34`, `9007199254740993`
    /// stays itself, and neither goes through a double.
    Number(&'a str),
    Structured,
}

impl<'a> Scalar<'a> {
    fn of(raw: &'a str) -> Self {
        match raw.as_bytes().first() {
            Some(b'"') => serde_json::from_str::<String>(raw).map_or(Self::Structured, Self::Str),
            Some(b't') => Self::Bool(true),
            Some(b'f') => Self::Bool(false),
            Some(b'[' | b'{') => Self::Structured,
            _ => Self::Number(raw),
        }
    }
}

/// A SQL identifier, double-quoted. `spec/data-dictionary.md §5` forbids the reserved
/// words that would otherwise need this, and an app author who ignores that still gets a
/// working table rather than a syntax error.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, ty: &str) -> Column {
        Column {
            name: name.to_owned(),
            ty: ty.to_owned(),
            kind: Kind::of(ty),
            not_null: false,
        }
    }

    fn thing() -> Table {
        Table {
            name: "thing".to_owned(),
            columns: vec![
                column("name", "VARCHAR"),
                column("copay_amount", "DECIMAL(18,2)"),
                column("count", "BIGINT"),
                column("ok", "BOOLEAN"),
                column("tags", "VARCHAR[]"),
            ],
        }
    }

    /// `§2.1`, one assertion per row of the encoding table — and the rescue of a number a
    /// client wrongly sent as a number, which must land exactly and not through a double.
    #[test]
    fn the_projection_types_each_column_from_its_declaration() {
        let row = project(
            &thing(),
            "x",
            Some(
                r#"{"name":"Gabriel","copay_amount":"12.34","count":"9007199254740993","ok":true,"tags":["a","b"],"id":"evil","extra":1}"#,
            ),
        );
        assert_eq!(row[0], Value::Text("x".into()), "id is the envelope's");
        assert_eq!(row[1], Value::Text("Gabriel".into()));
        assert_eq!(row[2], Value::Text("12.34".into()));
        assert_eq!(row[3], Value::Integer(9_007_199_254_740_993));
        assert_eq!(row[4], Value::Integer(1));
        assert_eq!(row[5], Value::Text(r#"["a","b"]"#.into()));

        let numbers = project(
            &thing(),
            "n",
            Some(r#"{"copay_amount":12.34,"count":7,"ok":1}"#),
        );
        assert_eq!(numbers[2], Value::Text("12.34".into()));
        assert_eq!(numbers[3], Value::Integer(7));
        assert_eq!(numbers[4], Value::Integer(1));

        let scaled = project(&thing(), "s", Some(r#"{"copay_amount":"12.3"}"#));
        assert_eq!(scaled[2], Value::Text("12.30".into()), "the declared scale");

        // An omitted key is NULL (§2.1), and so is a value that is not its type.
        let empty = project(&thing(), "e", Some("{}"));
        assert!(empty[1..].iter().all(|v| *v == Value::Null));
        let bad = project(
            &thing(),
            "b",
            Some(r#"{"copay_amount":"abc","count":"x","ok":"maybe"}"#),
        );
        assert!(bad[2..=4].iter().all(|v| *v == Value::Null));
        let none = project(&thing(), "d", None);
        assert!(none[1..].iter().all(|v| *v == Value::Null));
    }

    /// The CSV reader hands text back; the same typing applies.
    #[test]
    fn csv_text_is_typed_the_same_way() {
        let t = thing();
        assert_eq!(
            typed_text(&t.columns[1], Some("12.3")),
            Value::Text("12.30".into())
        );
        assert_eq!(typed_text(&t.columns[2], Some("42")), Value::Integer(42));
        assert_eq!(typed_text(&t.columns[3], Some("true")), Value::Integer(1));
        assert_eq!(typed_text(&t.columns[3], Some("0")), Value::Integer(0));
        assert_eq!(
            typed_text(&t.columns[4], Some("[]")),
            Value::Text("[]".into())
        );
        assert_eq!(typed_text(&t.columns[0], None), Value::Null);
    }

    /// A decimal that would pass the digit limit once padded to the declared scale is NULL,
    /// the same as any other value that is not its type, rather than a saturated number.
    #[test]
    fn a_decimal_too_long_for_its_scale_is_null() {
        let amount = column("amount", "DECIMAL(18,4)");
        let fits = "9".repeat(crate::store::decimal::MAX_DIGITS - 4);
        let padded = format!("{fits}.0000");
        assert_eq!(
            typed(&amount, Some(&format!("\"{fits}\""))),
            Value::Text(padded.clone())
        );
        assert_eq!(typed_text(&amount, Some(&fits)), Value::Text(padded));
        for long in [format!("9{fits}"), "9".repeat(35)] {
            assert_eq!(typed(&amount, Some(&format!("\"{long}\""))), Value::Null);
            assert_eq!(typed(&amount, Some(&long)), Value::Null, "as a JSON number");
            assert_eq!(typed_text(&amount, Some(&long)), Value::Null);
        }
    }

    /// The table a tier loads into has `id` first, storage types, the declared type as a
    /// comment, and no constraint but the key.
    #[test]
    fn the_cache_table_declares_storage_not_affinity() {
        assert_eq!(
            create_table_sql(&thing()),
            "CREATE TABLE \"thing\" (id TEXT PRIMARY KEY, \"name\" TEXT /* VARCHAR */, \
             \"copay_amount\" TEXT COLLATE decimal /* DECIMAL(18,2) */, \"count\" INTEGER /* BIGINT */, \
             \"ok\" INTEGER /* BOOLEAN */, \"tags\" TEXT /* VARCHAR[] */);"
        );
        assert_eq!(
            insert_sql(&thing()),
            "INSERT INTO main.\"thing\" (id, \"name\", \"copay_amount\", \"count\", \"ok\", \"tags\") \
             VALUES (?, ?, ?, ?, ?, ?)"
        );
    }

    #[test]
    fn identifiers_are_quoted() {
        assert_eq!(quote_ident("od\"d"), "\"od\"\"d\"");
    }
}
