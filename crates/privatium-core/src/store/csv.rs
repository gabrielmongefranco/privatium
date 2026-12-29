// This file is part of Privatium
// crates/privatium-core/src/store/csv.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: The CSV a snapshot carries (spec/protocol.md §5.1, tier 2 of §5.3): RFC 4180, written and
//          read here so that a NULL and an empty string stay different — a NULL is nothing
//          between the commas, an empty string is `""` — and a value with a comma, a quote or
//          a newline survives. Each file starts with a UTF-8 byte order mark, and a text cell
//          a spreadsheet would run as a formula is written behind a single quote that the
//          reader removes again. No inference anywhere: every field is text, and the caller
//          types it from schema.sql.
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

use std::borrow::Cow;
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;

use crate::store::schema::{Kind, Table as SchemaTable};

/// How a snapshot's CSV files are written, as `csv_format` in `MANIFEST.json` names it
/// (`spec/protocol.md §5.2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    /// `csv_format` 1, or no `csv_format` at all: RFC 4180 and nothing more. Snapshots
    /// written before the field existed are read this way, every cell exactly as stored.
    Plain,
    /// `csv_format` 2, what [`write`] produces: a byte order mark first, and every guarded
    /// cell that starts with a formula character or a single quote behind one more quote.
    SpreadsheetSafe,
}

impl Format {
    /// The format [`write`] produces.
    pub(crate) const WRITTEN: Self = Self::SpreadsheetSafe;

    /// From `csv_format`; `None` for a number this build does not know how to read.
    pub(crate) fn from_number(number: u32) -> Option<Self> {
        match number {
            1 => Some(Self::Plain),
            2 => Some(Self::SpreadsheetSafe),
            _ => None,
        }
    }

    /// The `csv_format` that names this format.
    pub(crate) fn number(self) -> u32 {
        match self {
            Self::Plain => 1,
            Self::SpreadsheetSafe => 2,
        }
    }
}

/// Excel on Windows reads a CSV without it in the system code page and garbles non-ASCII.
const BYTE_ORDER_MARK: &str = "\u{feff}";

/// The character a spreadsheet takes as "this cell is text", put in front of a cell it
/// would otherwise evaluate (OWASP CSV injection guidance).
const GUARD: char = '\'';

/// Whether a column's cells are guarded: text and JSON, never a number or a boolean, since
/// a negative number starts with `-` and must stay a number in the file.
pub(crate) fn is_guarded(kind: Kind) -> bool {
    matches!(kind, Kind::Text | Kind::Json)
}

/// [`is_guarded`] for each column of a table's CSV: the `id` column, which is text, then
/// every declared column in order.
pub(crate) fn guarded_columns(table: &SchemaTable) -> Vec<bool> {
    std::iter::once(is_guarded(Kind::Text))
        .chain(table.columns.iter().map(|c| is_guarded(c.kind)))
        .collect()
}

/// Whether a guarded cell needs the quote: it starts with a character a spreadsheet treats
/// as a formula, or with the quote itself, so that removing one quote on reading is exact.
fn needs_guard(field: &str) -> bool {
    matches!(
        field.chars().next(),
        Some('=' | '+' | '-' | '@' | '\t' | '\r' | GUARD)
    )
}

/// Write `rows` under `header` in [`Format::WRITTEN`], one record per line,
/// `\n`-terminated, after a byte order mark.
///
/// `guarded[i]` says whether column `i` is text or JSON ([`is_guarded`]); such a cell that
/// starts with `=`, `+`, `-`, `@`, a tab, a CR or a single quote is written with a single
/// quote in front. A field is quoted when it holds a comma, a quote, a CR or LF, or when it
/// is the empty string. Quotes inside are doubled. `None` is written as nothing at all.
pub(crate) fn write(
    path: &Path,
    header: &[&str],
    guarded: &[bool],
    rows: impl Iterator<Item = Vec<Option<String>>>,
) -> io::Result<()> {
    let mut out = io::BufWriter::new(fs::File::create(path)?);
    out.write_all(BYTE_ORDER_MARK.as_bytes())?;
    write_record(&mut out, header.iter().map(|h| Some(*h)))?;
    for row in rows {
        let cells: Vec<Option<Cow<'_, str>>> = row
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let cell = cell.as_deref()?;
                if guarded.get(index).copied().unwrap_or(false) && needs_guard(cell) {
                    Some(Cow::Owned(format!("{GUARD}{cell}")))
                } else {
                    Some(Cow::Borrowed(cell))
                }
            })
            .collect();
        write_record(&mut out, cells.iter().map(|cell| cell.as_deref()))?;
    }
    out.flush()
}

fn write_record<'a>(
    out: &mut impl io::Write,
    fields: impl Iterator<Item = Option<&'a str>>,
) -> io::Result<()> {
    for (index, field) in fields.enumerate() {
        if index > 0 {
            out.write_all(b",")?;
        }
        let Some(field) = field else {
            continue;
        };
        if field.is_empty() || field.contains([',', '"', '\n', '\r']) {
            out.write_all(b"\"")?;
            out.write_all(field.replace('"', "\"\"").as_bytes())?;
            out.write_all(b"\"")?;
        } else {
            out.write_all(field.as_bytes())?;
        }
    }
    out.write_all(b"\n")
}

/// A file read back: the header, then every record as `Some(text)` or `None` for an empty
/// unquoted field.
#[derive(Debug)]
pub(crate) struct Table {
    pub header: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

/// Parse a file in `format`, written by [`write`] or by anything else that speaks RFC 4180.
///
/// In [`Format::SpreadsheetSafe`], a leading byte order mark is skipped and one leading
/// single quote is removed from every cell of a column `guarded` marks, which gives back
/// the value [`write`] was handed. In [`Format::Plain`] every cell is returned as stored.
pub(crate) fn read(path: &Path, format: Format, guarded: &[bool]) -> Result<Table, String> {
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let text = match format {
        Format::SpreadsheetSafe => text.strip_prefix(BYTE_ORDER_MARK).unwrap_or(&text),
        Format::Plain => &text,
    };
    let mut records = parse(text)?;
    if records.is_empty() {
        return Err("empty file: no header".to_owned());
    }
    let header: Vec<String> = records
        .remove(0)
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect();
    for (index, row) in records.iter().enumerate() {
        if row.len() != header.len() {
            return Err(format!(
                "record {}: {} field(s), header has {}",
                index + 1,
                row.len(),
                header.len()
            ));
        }
    }
    if format == Format::SpreadsheetSafe {
        for row in &mut records {
            for (cell, _) in row.iter_mut().zip(guarded).filter(|(_, guarded)| **guarded) {
                if let Some(text) = cell
                    && text.starts_with(GUARD)
                {
                    text.remove(0);
                }
            }
        }
    }
    Ok(Table {
        header,
        rows: records,
    })
}

/// The state machine. A quoted field is `Some` even when empty; an unquoted one is `Some`
/// when it has text and `None` when it has none.
fn parse(text: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let mut records = Vec::new();
    let mut record: Vec<Option<String>> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        field.push('"');
                    } else {
                        in_quotes = false;
                    }
                }
                other => field.push(other),
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() && !quoted => {
                quoted = true;
                in_quotes = true;
            }
            '"' => return Err("a quote inside an unquoted field".to_owned()),
            ',' => {
                record.push(finish(&mut field, &mut quoted));
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                record.push(finish(&mut field, &mut quoted));
                records.push(std::mem::take(&mut record));
            }
            '\n' => {
                record.push(finish(&mut field, &mut quoted));
                records.push(std::mem::take(&mut record));
            }
            other => field.push(other),
        }
    }
    if in_quotes {
        return Err("unterminated quoted field".to_owned());
    }
    if !field.is_empty() || quoted || !record.is_empty() {
        record.push(finish(&mut field, &mut quoted));
        records.push(record);
    }
    Ok(records)
}

fn finish(field: &mut String, quoted: &mut bool) -> Option<String> {
    let value = std::mem::take(field);
    let was_quoted = std::mem::take(quoted);
    if value.is_empty() && !was_quoted {
        None
    } else {
        Some(value)
    }
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    /// Every value the property test throws at the CSV tier, round-tripped.
    #[test]
    fn nulls_empties_quotes_commas_and_newlines_survive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        let rows = vec![
            vec![
                Some("a".to_owned()),
                Some("line one\nline \"two\", with comma".to_owned()),
                None,
            ],
            vec![
                Some("b".to_owned()),
                Some(String::new()),
                Some("NULL".to_owned()),
            ],
            vec![Some("c".to_owned()), None, Some("q't [br]".to_owned())],
            vec![
                Some("d".to_owned()),
                Some("\r\n".to_owned()),
                Some("x".to_owned()),
            ],
        ];
        let guarded = [true, true, true];
        write(
            &path,
            &["id", "name", "tags"],
            &guarded,
            rows.clone().into_iter(),
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("\u{feff}id,name,tags\n"));
        assert!(text.contains("b,\"\",NULL\n"), "{text}");
        assert!(text.contains("c,,q't [br]\n"), "{text}");
        let table = read(&path, Format::SpreadsheetSafe, &guarded).unwrap();
        assert_eq!(table.header, ["id", "name", "tags"]);
        assert_eq!(table.rows, rows);
    }

    /// Every character the guard covers, in a text and a JSON column, beside a number column
    /// that is never guarded; a value that already starts with a quote survives too.
    #[test]
    fn guarded_cells_round_trip_and_number_cells_are_never_guarded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        let values = [
            "=1+2", "+1", "-x", "@SUM(A1)", "\tx", "\rx", "'tis", "'=x", "'", "''", "José", "",
        ];
        let rows: Vec<Vec<Option<String>>> = values
            .iter()
            .map(|v| {
                vec![
                    Some((*v).to_owned()),
                    Some((*v).to_owned()),
                    Some("-5".to_owned()),
                ]
            })
            .collect();
        let guarded = [
            is_guarded(Kind::Text),
            is_guarded(Kind::Json),
            is_guarded(Kind::Integer),
        ];
        assert_eq!(guarded, [true, true, false]);
        assert!(!is_guarded(Kind::Decimal { scale: 2 }));
        assert!(!is_guarded(Kind::Boolean));
        // A type the data dictionary does not list is stored as unchecked text, so it is
        // guarded; NUMERIC is a DECIMAL and is not.
        for declared in ["REAL", "DOUBLE", "STRUCT(a INT)", "INTERVAL"] {
            assert!(is_guarded(Kind::of(declared)), "{declared}");
        }
        for declared in ["NUMERIC(9,2)", "INTEGER", "BOOL"] {
            assert!(!is_guarded(Kind::of(declared)), "{declared}");
        }

        write(
            &path,
            &["name", "meta", "count"],
            &guarded,
            rows.clone().into_iter(),
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\n'=1+2,'=1+2,-5\n"), "{text:?}");
        assert!(text.contains("\n'-x,'-x,-5\n"), "{text:?}");
        assert!(text.contains("\n''tis,''tis,-5\n"), "{text:?}");
        assert!(text.contains("\nJosé,José,-5\n"), "{text:?}");
        assert!(
            text.contains("\n\"\",\"\",-5\n"),
            "an empty string is not guarded"
        );

        let table = read(&path, Format::SpreadsheetSafe, &guarded).unwrap();
        assert_eq!(table.header, ["name", "meta", "count"]);
        assert_eq!(table.rows, rows);
    }

    /// A file from before `csv_format` existed: no byte order mark is expected and no quote is
    /// removed, so a value that genuinely starts with one is read as stored.
    #[test]
    fn a_plain_file_is_read_exactly_as_stored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        fs::write(&path, "id,name\na,'=kept\nb,'tis\n").unwrap();
        let table = read(&path, Format::Plain, &[true, true]).unwrap();
        assert_eq!(table.header, ["id", "name"]);
        assert_eq!(
            table.rows,
            [
                [Some("a".to_owned()), Some("'=kept".to_owned())],
                [Some("b".to_owned()), Some("'tis".to_owned())],
            ]
        );
        // A byte order mark is not part of the plain format, so it stays in the header.
        fs::write(&path, "\u{feff}id,name\n").unwrap();
        assert_eq!(
            read(&path, Format::Plain, &[]).unwrap().header[0],
            "\u{feff}id"
        );
        assert_eq!(
            read(&path, Format::SpreadsheetSafe, &[]).unwrap().header[0],
            "id"
        );
    }

    #[test]
    fn the_format_numbers_are_the_manifest_values() {
        assert_eq!(Format::from_number(1), Some(Format::Plain));
        assert_eq!(Format::from_number(2), Some(Format::SpreadsheetSafe));
        assert_eq!(Format::from_number(0), None);
        assert_eq!(Format::from_number(3), None);
        assert_eq!(Format::WRITTEN.number(), 2);
        assert_eq!(Format::Plain.number(), 1);
    }

    #[test]
    fn a_ragged_or_broken_file_is_an_error_not_a_guess() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        fs::write(&path, "id,name\na,b,c\n").unwrap();
        assert!(
            read(&path, Format::Plain, &[])
                .unwrap_err()
                .contains("record 1")
        );
        fs::write(&path, "id,name\na,\"unterminated\n").unwrap();
        assert!(
            read(&path, Format::Plain, &[])
                .unwrap_err()
                .contains("unterminated")
        );
        fs::write(&path, "id,name\na,b\"c\n").unwrap();
        assert!(read(&path, Format::Plain, &[]).is_err());
        fs::write(&path, "").unwrap();
        assert!(
            read(&path, Format::Plain, &[])
                .unwrap_err()
                .contains("header")
        );
        // A last line without its newline is still a record.
        fs::write(&path, "id,name\na,b").unwrap();
        assert_eq!(read(&path, Format::Plain, &[]).unwrap().rows.len(), 1);
    }
}
