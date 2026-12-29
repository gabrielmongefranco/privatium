// This file is part of Privatium
// crates/privatium-core/src/lua/convert.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: Values crossing the Lua boundary. Lua tables to the JSON `d` of an event and back
//          (spec/data-dictionary.md §2.1), bound parameters for pv.query, and the typing of a
//          result column (spec/lua-api.md §3.2): what SQLite holds, as Lua holds it — INTEGER
//          an integer, REAL a float, TEXT a string — with two conveniences for a column that
//          originates in a declared one: BOOLEAN as a boolean and JSON decoded. A DECIMAL is
//          TEXT in the cache and stays a string.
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

use std::ffi::c_void;

use mlua::{Lua, Table, Value};
use rusqlite::types::ValueRef;

use crate::lua::dec::Dec;
use crate::lua::html::Html;
use crate::lua::limits::{LimitKind, Limits};
use crate::store::Kind;
use crate::store::query::ColumnType;

/// How deep a value may nest before it is refused: the conversion calls itself once per
/// level.
const MAX_DEPTH: usize = 64;

/// How many values a conversion visits between two readings of the clock.
const CLOCK_EVERY: u32 = 1024;

/// A JSON value as a Lua value: objects and arrays as tables, and `null` as nothing,
/// except inside an array, where it is `pv.null` (`spec/lua-api.md §3.3`).
pub fn json_to_lua(lua: &Lua, value: &serde_json::Value) -> mlua::Result<Value> {
    json_to_lua_as(lua, value, Value::Nil)
}

/// [`json_to_lua`], with `null` as `null_as`. An array item takes `pv.null`, because a
/// `nil` there would leave a gap that makes the table no longer an array when it is
/// written back. An object field stays an absent key, which `spec/data-dictionary.md
/// §2.1` makes the same as `null`.
fn json_to_lua_as(lua: &Lua, value: &serde_json::Value, null_as: Value) -> mlua::Result<Value> {
    Ok(match value {
        serde_json::Value::Null => null_as,
        serde_json::Value::Bool(b) => Value::Boolean(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Value::Integer(i),
            None => Value::Number(n.as_f64().unwrap_or(f64::NAN)),
        },
        serde_json::Value::String(s) => Value::String(lua.create_string(s)?),
        serde_json::Value::Array(items) => {
            let table = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                table.raw_seti(i + 1, json_to_lua_as(lua, item, Value::NULL)?)?;
            }
            Value::Table(table)
        }
        serde_json::Value::Object(fields) => {
            let table = lua.create_table_with_capacity(0, fields.len())?;
            for (key, item) in fields {
                table.raw_set(key.as_str(), json_to_lua_as(lua, item, Value::Nil)?)?;
            }
            Value::Table(table)
        }
    })
}

/// What bounds one conversion to JSON. A table reached twice is written twice, so the
/// result can be far larger than the value is in the VM, and the VM's own limits do not
/// count the memory or the time the conversion takes here.
pub struct Bound<'a> {
    /// The run's limits: the conversion reads the wall clock as it goes.
    pub limits: &'a Limits,
    /// The most bytes the JSON may take.
    pub max_bytes: usize,
    /// What the Lua error says when the JSON would take more.
    pub too_large: String,
}

/// One conversion in progress.
struct Walk<'a> {
    bound: Bound<'a>,
    /// JSON bytes counted so far.
    bytes: usize,
    /// Values visited since the clock was last read.
    since_clock: u32,
    /// The tables being converted, outermost first. Meeting one of them again means the
    /// table contains itself.
    open: Vec<*const c_void>,
}

impl<'a> Walk<'a> {
    fn new(bound: Bound<'a>) -> Self {
        Self {
            bound,
            bytes: 0,
            since_clock: 0,
            open: Vec::new(),
        }
    }

    /// Count `bytes` more of JSON and refuse a result past the bound.
    fn spend(&mut self, bytes: usize) -> mlua::Result<()> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.bound.max_bytes {
            return Err(mlua::Error::runtime(self.bound.too_large.clone()));
        }
        Ok(())
    }

    /// Count one value visited. Past the run's deadline the limit is recorded, so the
    /// request fails even if the handler catches the error.
    fn visit(&mut self) -> mlua::Result<()> {
        self.since_clock += 1;
        if self.since_clock >= CLOCK_EVERY {
            self.since_clock = 0;
            if self.bound.limits.over_time() {
                return Err(Limits::error(LimitKind::Seconds));
            }
        }
        Ok(())
    }

    /// Start converting `table`, refusing one that contains itself or nests too deep.
    fn enter(&mut self, table: &Table) -> mlua::Result<()> {
        let pointer = table.to_pointer();
        if self.open.contains(&pointer) {
            return Err(mlua::Error::runtime(
                "a table that contains itself cannot be written as JSON",
            ));
        }
        if self.open.len() > MAX_DEPTH {
            return Err(mlua::Error::runtime(format!(
                "a value nests deeper than {MAX_DEPTH} levels"
            )));
        }
        self.open.push(pointer);
        Ok(())
    }

    fn leave(&mut self) {
        self.open.pop();
    }
}

/// A table as JSON sees it.
enum Shape {
    /// The values of keys `1..n`, in order. An empty table is an empty array.
    Array(Vec<Value>),
    /// String keys and their values, in the table's own order.
    Object(Vec<(String, Value)>),
}

/// A table whose keys are exactly `1..n` is an array, an empty table is an empty array, a
/// table with string keys is an object, and anything else is refused.
fn shape_of(table: &Table, walk: &mut Walk<'_>) -> mlua::Result<Shape> {
    let mut entries: Vec<(Value, Value)> = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        walk.visit()?;
        entries.push(pair?);
    }
    if entries.is_empty() {
        return Ok(Shape::Array(Vec::new()));
    }
    if entries
        .iter()
        .all(|(key, _)| matches!(key, Value::String(_)))
    {
        let mut fields = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            if let Value::String(key) = key {
                fields.push((key.to_str()?.to_string(), value));
            }
        }
        return Ok(Shape::Object(fields));
    }
    if entries
        .iter()
        .all(|(key, _)| matches!(key, Value::Integer(_)))
    {
        let mut indexed: Vec<(i64, Value)> = entries
            .into_iter()
            .map(|(key, value)| match key {
                Value::Integer(i) => (i, value),
                _ => (0, value),
            })
            .collect();
        indexed.sort_by_key(|(i, _)| *i);
        let dense = indexed
            .iter()
            .enumerate()
            .all(|(position, (i, _))| i64::try_from(position + 1).ok() == Some(*i));
        if dense {
            return Ok(Shape::Array(
                indexed.into_iter().map(|(_, value)| value).collect(),
            ));
        }
    }
    Err(mlua::Error::runtime(
        "a table is written as JSON only when its keys are all strings (an object) or \
         exactly 1..n (an array)",
    ))
}

/// A Lua value as JSON text, for `pv.json`. The text is written as the value is walked,
/// so the memory this takes is the text's own size and never more than the bound.
pub fn lua_to_json_text(value: &Value, bound: Bound<'_>) -> mlua::Result<String> {
    let mut walk = Walk::new(bound);
    let mut out = Vec::new();
    write_json(value, &mut walk, &mut out)?;
    String::from_utf8(out).map_err(|error| mlua::Error::runtime(format!("pv.json: {error}")))
}

fn write_json(value: &Value, walk: &mut Walk<'_>, out: &mut Vec<u8>) -> mlua::Result<()> {
    walk.visit()?;
    match value {
        Value::Nil => write_bytes(b"null", walk, out),
        null if null.is_null() => write_bytes(b"null", walk, out),
        Value::Boolean(true) => write_bytes(b"true", walk, out),
        Value::Boolean(false) => write_bytes(b"false", walk, out),
        Value::Integer(i) => write_bytes(i.to_string().as_bytes(), walk, out),
        Value::Number(n) => {
            let number = serde_json::Number::from_f64(*n)
                .ok_or_else(|| mlua::Error::runtime(format!("{n} is not a JSON number")))?;
            write_bytes(number.to_string().as_bytes(), walk, out)
        }
        Value::String(s) => write_text(&s.to_str()?, walk, out),
        Value::Table(table) => write_table(table, walk, out),
        Value::UserData(ud) if ud.is::<Dec>() => {
            write_text(&ud.borrow::<Dec>()?.0.to_string(), walk, out)
        }
        Value::UserData(ud) if ud.is::<Html>() => write_text(&ud.borrow::<Html>()?.0, walk, out),
        other => Err(mlua::Error::runtime(format!(
            "a {} cannot be written as JSON",
            other.type_name()
        ))),
    }
}

fn write_bytes(bytes: &[u8], walk: &mut Walk<'_>, out: &mut Vec<u8>) -> mlua::Result<()> {
    walk.spend(bytes.len())?;
    out.extend_from_slice(bytes);
    Ok(())
}

/// A JSON string. Its shortest form is counted before it is written, so a string past
/// the bound is refused without being copied, and whatever escaping added is counted after.
fn write_text(text: &str, walk: &mut Walk<'_>, out: &mut Vec<u8>) -> mlua::Result<()> {
    let shortest = text.len().saturating_add(2);
    walk.spend(shortest)?;
    let before = out.len();
    serde_json::to_writer(&mut *out, text)
        .map_err(|error| mlua::Error::runtime(format!("pv.json: {error}")))?;
    walk.spend((out.len() - before).saturating_sub(shortest))
}

fn write_table(table: &Table, walk: &mut Walk<'_>, out: &mut Vec<u8>) -> mlua::Result<()> {
    walk.enter(table)?;
    match shape_of(table, walk)? {
        Shape::Array(items) => {
            write_bytes(b"[", walk, out)?;
            for (position, item) in items.iter().enumerate() {
                if position > 0 {
                    write_bytes(b",", walk, out)?;
                }
                write_json(item, walk, out)?;
            }
            write_bytes(b"]", walk, out)?;
        }
        Shape::Object(mut fields) => {
            // Keys in byte order, the order `serde_json` writes an object's keys in.
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            write_bytes(b"{", walk, out)?;
            for (position, (key, value)) in fields.iter().enumerate() {
                if position > 0 {
                    write_bytes(b",", walk, out)?;
                }
                write_text(key, walk, out)?;
                write_bytes(b":", walk, out)?;
                write_json(value, walk, out)?;
            }
            write_bytes(b"}", walk, out)?;
        }
    }
    walk.leave();
    Ok(())
}

/// The `d` of an event: a Lua table with string keys, as a JSON object
/// (`spec/protocol.md §4.1`: `d` is an object). `nil` values are absent keys (`§2.1`).
///
/// Returns the object and a count of the bytes it takes as JSON. The count is never more
/// than the true size, so a row the log would accept is never refused here.
pub fn lua_object(
    table: &Table,
    bound: Bound<'_>,
) -> mlua::Result<(serde_json::Map<String, serde_json::Value>, usize)> {
    let mut walk = Walk::new(bound);
    walk.enter(table)?;
    walk.spend(2)?;
    let mut object = serde_json::Map::new();
    for pair in table.pairs::<Value, Value>() {
        let (key, value) = pair?;
        let Value::String(key) = key else {
            return Err(mlua::Error::runtime(format!(
                "an event's fields are named by strings, not {}",
                key.type_name()
            )));
        };
        let key = key.to_str()?.to_string();
        walk.spend(key.len().saturating_add(3))?;
        let value = to_json(&value, &mut walk)?;
        object.insert(key, value);
    }
    Ok((object, walk.bytes))
}

/// A value inside an event's `d`. Each value is counted at the fewest bytes its JSON can
/// take before anything beneath it is converted.
fn to_json(value: &Value, walk: &mut Walk<'_>) -> mlua::Result<serde_json::Value> {
    walk.visit()?;
    Ok(match value {
        Value::Nil => {
            walk.spend(4)?;
            serde_json::Value::Null
        }
        null if null.is_null() => {
            walk.spend(4)?;
            serde_json::Value::Null
        }
        Value::Boolean(b) => {
            walk.spend(4)?;
            serde_json::Value::Bool(*b)
        }
        Value::Integer(i) => {
            walk.spend(1)?;
            serde_json::Value::from(*i)
        }
        Value::Number(n) => {
            walk.spend(1)?;
            serde_json::Number::from_f64(*n)
                .map(serde_json::Value::Number)
                .ok_or_else(|| mlua::Error::runtime(format!("{n} is not a JSON number")))?
        }
        Value::String(s) => text_to_json(s.to_str()?.to_string(), walk)?,
        Value::Table(table) => table_to_json(table, walk)?,
        Value::UserData(ud) if ud.is::<Dec>() => {
            text_to_json(ud.borrow::<Dec>()?.0.to_string(), walk)?
        }
        Value::UserData(ud) if ud.is::<Html>() => {
            text_to_json(ud.borrow::<Html>()?.0.clone(), walk)?
        }
        other => {
            return Err(mlua::Error::runtime(format!(
                "a {} cannot be written as JSON",
                other.type_name()
            )));
        }
    })
}

fn text_to_json(text: String, walk: &mut Walk<'_>) -> mlua::Result<serde_json::Value> {
    walk.spend(text.len().saturating_add(2))?;
    Ok(serde_json::Value::String(text))
}

fn table_to_json(table: &Table, walk: &mut Walk<'_>) -> mlua::Result<serde_json::Value> {
    walk.enter(table)?;
    let json = match shape_of(table, walk)? {
        Shape::Array(items) => {
            // The brackets and the commas between the items.
            walk.spend(items.len().saturating_add(1))?;
            let mut array = Vec::with_capacity(items.len());
            for item in &items {
                array.push(to_json(item, walk)?);
            }
            serde_json::Value::Array(array)
        }
        Shape::Object(fields) => {
            walk.spend(fields.len().saturating_add(1))?;
            let mut object = serde_json::Map::new();
            for (key, value) in fields {
                // The key's quotes and its colon.
                walk.spend(key.len().saturating_add(3))?;
                let value = to_json(&value, walk)?;
                object.insert(key, value);
            }
            serde_json::Value::Object(object)
        }
    };
    walk.leave();
    Ok(json)
}

/// The bound parameters of `pv.query`: a list of strings, integers, floats, booleans,
/// decimals and `nil`s, for a statement with `expected` placeholders. Nothing is ever
/// interpolated (`spec/lua-api.md §3.2`).
///
/// A `nil` or `pv.null` is `NULL`. Lua keeps no `nil` in a table, so the list's length is its largest
/// position, or its `n` when it has one, as `table.pack` writes; that is how a `nil` at
/// the end is counted. The length is checked against `expected` before anything is built,
/// so `{[1e9] = 1}` costs nothing.
pub fn bind_params(
    params: Option<Table>,
    expected: usize,
) -> mlua::Result<Vec<rusqlite::types::Value>> {
    let Some(params) = params else {
        return count_mismatch(0, expected).map(|()| Vec::new());
    };
    let mut largest: usize = 0;
    let mut counted: Option<usize> = None;
    for pair in params.pairs::<Value, Value>() {
        let (key, value) = pair?;
        match (&key, &value) {
            (Value::Integer(position), _) if *position >= 1 => {
                largest = largest.max(usize::try_from(*position).unwrap_or(usize::MAX));
            }
            (Value::String(name), _) if name.as_bytes() == b"n" => {
                let n = match value {
                    Value::Integer(n) => u64::try_from(n).ok(),
                    Value::Number(n) if n >= 0.0 && n.fract() == 0.0 => Some(n as u64),
                    _ => None,
                };
                let Some(n) = n else {
                    return Err(mlua::Error::runtime(
                        "pv.query: the parameters' n is how many values the list holds, so it \
                         is a whole number of 0 or more",
                    ));
                };
                counted = Some(usize::try_from(n).unwrap_or(usize::MAX));
            }
            _ => {
                return Err(mlua::Error::runtime(format!(
                    "pv.query: the parameters are a list such as {{a, b}}, and key {} is not \
                     a position in it; only n, a count of the values, may be named",
                    describe_key(&key)
                )));
            }
        }
    }
    let length = match counted {
        Some(n) if n < largest => {
            return Err(mlua::Error::runtime(format!(
                "pv.query: the parameters say n = {n} but hold a value at position {largest}; \
                 n is how many values the list holds, nils included"
            )));
        }
        Some(n) => n,
        None => largest,
    };
    count_mismatch(length, expected)?;
    let mut out = Vec::with_capacity(length);
    for position in 1..=length {
        out.push(match params.raw_get::<Value>(position)? {
            Value::Nil => rusqlite::types::Value::Null,
            // `pv.null`, a JSON `null` read from inside an array, is `NULL` as `nil` is.
            null if null.is_null() => rusqlite::types::Value::Null,
            Value::Boolean(b) => rusqlite::types::Value::Integer(i64::from(b)),
            Value::Integer(i) => rusqlite::types::Value::Integer(i),
            Value::Number(n) => rusqlite::types::Value::Real(n),
            Value::String(s) => rusqlite::types::Value::Text(s.to_str()?.to_string()),
            Value::UserData(ud) if ud.is::<Dec>() => {
                rusqlite::types::Value::Text(ud.borrow::<Dec>()?.0.to_string())
            }
            other => {
                return Err(mlua::Error::runtime(format!(
                    "pv.query: parameter {position} is a {}; bind strings, numbers, booleans, \
                     decimals or nil",
                    other.type_name()
                )));
            }
        });
    }
    Ok(out)
}

/// An error when a list of `given` values does not fit a statement with `expected`
/// placeholders. Too few gets a hint, since the usual cause is a `nil` at the end.
fn count_mismatch(given: usize, expected: usize) -> mlua::Result<()> {
    if given == expected {
        return Ok(());
    }
    let values = if given == 1 { "value" } else { "values" };
    let parameters = if expected == 1 {
        "parameter"
    } else {
        "parameters"
    };
    let hint = if given < expected {
        ". Lua does not count a nil at the end of a table, so when the last value may be \
         nil, pass {a, b, n = 2} or table.pack(a, b)"
    } else {
        ""
    };
    Err(mlua::Error::runtime(format!(
        "pv.query: {given} {values} for a statement with {expected} {parameters}{hint}"
    )))
}

/// A table key as an error names it: a string quoted, anything else by its type and value.
fn describe_key(key: &Value) -> String {
    match key {
        Value::String(name) => format!("{:?}", name.to_string_lossy()),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        other => format!("of type {}", other.type_name()),
    }
}

/// One row as a Lua table keyed by column name. A NULL is an absent key. The columns are
/// typed by `store::query::column_types`, the one typing the data API and `Node::query`
/// use as well (`spec/lua-api.md §3.2`, `spec/data-api.md §1`).
pub fn row_to_lua(
    lua: &Lua,
    row: &rusqlite::Row<'_>,
    columns: &[ColumnType],
) -> mlua::Result<Table> {
    let table = lua.create_table_with_capacity(0, columns.len())?;
    for (index, column) in columns.iter().enumerate() {
        let raw = row.get_ref(index).map_err(sql_error)?;
        let value = cell_to_lua(lua, raw, column.kind)?;
        if value != Value::Nil {
            table.raw_set(column.name.as_str(), value)?;
        }
    }
    Ok(table)
}

/// The typing rule, one cell at a time.
fn cell_to_lua(lua: &Lua, raw: ValueRef<'_>, kind: Option<Kind>) -> mlua::Result<Value> {
    Ok(match (kind, raw) {
        (_, ValueRef::Null) => Value::Nil,
        // Declared DECIMAL: a string, always — Lua has no exact decimal, and its float
        // would lose what the text keeps. Declared BIGINT falls through to the storage
        // rule below: a Lua integer is 64-bit, so nothing is lost, and the reason JSON
        // needs a string (`spec/data-dictionary.md §2.1`) does not apply here.
        (Some(Kind::Decimal { .. }), ValueRef::Integer(i)) => {
            Value::String(lua.create_string(i.to_string())?)
        }
        (Some(Kind::Decimal { .. }), ValueRef::Real(r)) => {
            Value::String(lua.create_string(r.to_string())?)
        }
        // Declared BOOLEAN: a Lua boolean.
        (Some(Kind::Boolean), ValueRef::Integer(i)) => Value::Boolean(i != 0),
        (Some(Kind::Boolean), ValueRef::Text(text)) => {
            match std::str::from_utf8(text).unwrap_or_default() {
                "1" | "true" => Value::Boolean(true),
                "0" | "false" => Value::Boolean(false),
                other => Value::String(lua.create_string(other)?),
            }
        }
        // Declared JSON: the value itself, decoded; text that is not JSON stays text.
        (Some(Kind::Json), ValueRef::Text(text)) => {
            match serde_json::from_slice::<serde_json::Value>(text) {
                Ok(parsed) => json_to_lua(lua, &parsed)?,
                Err(_) => Value::String(lua.create_string(text)?),
            }
        }
        // Everything else by storage class: an integer is a Lua integer (`count(*)`), a
        // real a Lua number, text a string.
        (_, ValueRef::Integer(i)) => Value::Integer(i),
        (_, ValueRef::Real(r)) => Value::Number(r),
        (_, ValueRef::Text(text)) => Value::String(lua.create_string(text)?),
        (_, ValueRef::Blob(bytes)) => Value::String(lua.create_string(bytes)?),
    })
}

/// An engine error as a Lua error a handler can catch.
pub fn sql_error(error: rusqlite::Error) -> mlua::Error {
    mlua::Error::runtime(format!("pv.query: {error}"))
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LuaConfig;

    fn bound(limits: &Limits, max_bytes: usize) -> Bound<'_> {
        Bound {
            limits,
            max_bytes,
            too_large: "too large".to_owned(),
        }
    }

    fn limits(max_seconds: u64) -> Limits {
        let limits = Limits::new(&LuaConfig {
            max_seconds,
            ..LuaConfig::default()
        });
        limits.arm();
        limits
    }

    /// The streamed text is what `serde_json` writes for the same value: keys in byte
    /// order, strings escaped, a float with its fraction.
    #[test]
    fn the_streamed_text_is_what_serde_json_writes() {
        let lua = Lua::new();
        let value: Value = lua
            .load(r#"return { b = { 1, 2.0, -3 }, a = 'q"\n', Z = {}, ['é'] = true, n = { k = 0.1 } }"#)
            .eval()
            .unwrap();
        let limits = limits(60);
        let text = lua_to_json_text(&value, bound(&limits, 1024)).unwrap();
        assert_eq!(
            text,
            r#"{"Z":[],"a":"q\"\n","b":[1,2.0,-3],"n":{"k":0.1},"é":true}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(serde_json::to_string(&parsed).unwrap(), text);
    }

    /// The bound is exact for `pv.json`: text of exactly the bound is written, and a
    /// bound one byte smaller refuses it.
    #[test]
    fn text_of_exactly_the_bound_is_written_and_one_byte_more_is_refused() {
        let lua = Lua::new();
        let value: Value = lua.load("return { 'ab', 12 }").eval().unwrap();
        let limits = limits(60);
        let text = lua_to_json_text(&value, bound(&limits, 9)).unwrap();
        assert_eq!(text, r#"["ab",12]"#);
        let refused = lua_to_json_text(&value, bound(&limits, 8)).unwrap_err();
        assert!(refused.to_string().contains("too large"), "{refused}");
    }

    /// An event's value is counted at no more than its true size, so a row the log would
    /// accept is never refused by the count.
    #[test]
    fn an_events_count_is_never_more_than_its_json() {
        let lua = Lua::new();
        let table: Table = lua
            .load("return { name = 'synthetic', tags = { 'a', 'b' }, n = 12345, ok = false, nested = { x = {} } }")
            .eval()
            .unwrap();
        let limits = limits(60);
        let (object, counted) = lua_object(&table, bound(&limits, 1024)).unwrap();
        let exact = serde_json::to_string(&object).unwrap().len();
        assert!(counted <= exact, "{counted} > {exact}");
        assert!(counted * 2 > exact, "{counted} is far below {exact}");
        let (_, again) = lua_object(&table, bound(&limits, counted)).unwrap();
        assert_eq!(again, counted);
        assert!(lua_object(&table, bound(&limits, counted - 1)).is_err());
    }

    /// A conversion that outlasts the run's deadline records the seconds limit, so the
    /// request fails whether or not the handler catches the error.
    #[test]
    fn a_conversion_past_the_deadline_trips_the_seconds_limit() {
        let lua = Lua::new();
        let value: Value = lua
            .load("local t = {} for i = 1, 5000 do t[i] = i end return t")
            .eval()
            .unwrap();
        let limits = limits(0);
        std::thread::sleep(std::time::Duration::from_millis(5));
        let refused = lua_to_json_text(&value, bound(&limits, usize::MAX)).unwrap_err();
        assert!(refused.to_string().contains("seconds"), "{refused}");
        assert_eq!(limits.tripped(), Some(LimitKind::Seconds));

        let table: Table = lua.load("return { rows = ... }").call(value).unwrap();
        let limits = self::limits(0);
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(lua_object(&table, bound(&limits, usize::MAX)).is_err());
        assert_eq!(limits.tripped(), Some(LimitKind::Seconds));
    }

    /// A table that contains itself is refused by name, at any distance.
    #[test]
    fn a_table_that_contains_itself_is_refused() {
        let lua = Lua::new();
        let value: Value = lua
            .load("local t = {} t.inner = { { t } } return t")
            .eval()
            .unwrap();
        let limits = limits(60);
        let refused = lua_to_json_text(&value, bound(&limits, usize::MAX)).unwrap_err();
        assert!(refused.to_string().contains("contains itself"), "{refused}");
        let Value::Table(table) = value else {
            panic!("not a table")
        };
        let refused = lua_object(&table, bound(&limits, usize::MAX)).unwrap_err();
        assert!(refused.to_string().contains("contains itself"), "{refused}");
    }
}
