// This file is part of Privatium
// crates/privatium-core/src/log/batch.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-05
// Last Modified: 2026-12-27
// Summary: The batch rule of spec/protocol.md §4.1: the first line of a batch of n ≥ 2 events carries
//          `"batch": n`, and a reader that finds fewer than n consecutive lines with that `ts`
//          and contiguous `seq` after it — the segment ended, a line with another `ts` came
//          first, a new batch began — has an incomplete batch on its hands, which a crash
//          between the write and the disk left. Its lines are not materialized, not served and
//          not sent; nothing is truncated, and the writer continues after them. Every reader
//          of a log applies this one function.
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

use std::ops::Range;

/// What the rule reads of one line, in file order within one segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Head<'a> {
    /// `seq`, or 0 for a line that has none (which no batch line lacks).
    pub seq: u64,
    /// `ts` as written.
    pub ts: Option<&'a str>,
    /// `batch`, on the first line of a batch of that many events.
    pub batch: Option<u64>,
}

/// The index ranges, within `heads`, of every incomplete batch — each starting at its
/// header line and covering the lines that did arrive.
///
/// A header names `n`; the lines that belong to it are the next `n - 1` with the same
/// `ts` and a `seq` one past the previous, none of them a header itself. Fewer than that
/// is incomplete. A `batch` of 0 or 1 is not a marker the writer emits and is ignored.
pub(crate) fn incomplete(heads: &[Head<'_>]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < heads.len() {
        let header = &heads[at];
        let Some(expected) = header
            .batch
            .filter(|n| *n >= 2)
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        else {
            at += 1;
            continue;
        };
        let mut found = 1usize;
        while found < expected {
            let Some(next) = heads.get(at + found) else {
                break;
            };
            let contiguous = next.seq == header.seq.wrapping_add(found as u64);
            if next.batch.is_some() || next.ts != header.ts || !contiguous {
                break;
            }
            found += 1;
        }
        if found < expected {
            out.push(at..at + found);
        }
        at += found;
    }
    out
}

/// Whether index `i` falls inside any of `ranges`. The ranges are few and in order, so
/// a scan is fine.
pub(crate) fn covered(ranges: &[Range<usize>], i: usize) -> bool {
    ranges.iter().any(|range| range.contains(&i))
}

/// Whether [`incomplete`] reads the lines `tail` the same on their own as it reads them
/// after `before`, the lines directly ahead of them in the same segment: whether no batch
/// reaches across the boundary between the two. A header in `before` whose lines run on
/// into `tail` makes the answer `false`, whether `tail` completes that batch or leaves it
/// short.
///
/// `cut` says `before` is not everything ahead of `tail`: more lines of the segment lie
/// before it, unread. A header among those could still own `tail`'s first line, but only
/// when every line of `before` and that first line continue one run of `ts` and `seq`.
/// The answer is then `None`, and the caller reads further back and asks again. With
/// `cut` false the answer is always `Some`.
pub(crate) fn separable(before: &[Head<'_>], cut: bool, tail: &[Head<'_>]) -> Option<bool> {
    let Some(first) = tail.first() else {
        return Some(true);
    };
    let joined: Vec<Head<'_>> = before.iter().chain(tail).cloned().collect();
    let apart: Vec<Range<usize>> = incomplete(before)
        .into_iter()
        .chain(
            incomplete(tail)
                .into_iter()
                .map(|range| range.start + before.len()..range.end + before.len()),
        )
        .collect();
    if incomplete(&joined) != apart {
        return Some(false);
    }
    if !cut {
        return Some(true);
    }
    // The rule itself says how far an unseen header's lines could run: a header of
    // unbounded size, stood directly ahead of `before`, takes every line that any header
    // further back could take. If its lines stop short of `tail`, so do theirs.
    let nearest = before.first().unwrap_or(first);
    let mut run = Vec::with_capacity(before.len() + 2);
    run.push(Head {
        seq: nearest.seq.wrapping_sub(1),
        ts: nearest.ts,
        batch: Some(u64::MAX),
    });
    run.extend(before.iter().cloned());
    run.push(first.clone());
    let reaches = incomplete(&run)
        .first()
        .is_some_and(|range| range.start == 0 && range.end == run.len());
    if reaches { None } else { Some(true) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(seq: u64, ts: &'static str, batch: Option<u64>) -> Head<'static> {
        Head {
            seq,
            ts: Some(ts),
            batch,
        }
    }

    /// A complete batch, a single event, and a hand-appended line are all complete.
    #[test]
    fn complete_batches_and_single_lines_are_left_alone() {
        let heads = [
            head(1, "a", None),
            head(2, "b", Some(3)),
            head(3, "b", None),
            head(4, "b", None),
            head(5, "c", None),
        ];
        assert!(incomplete(&heads).is_empty());
    }

    /// The segment ended before the batch did: what a crash leaves.
    #[test]
    fn a_batch_cut_at_the_end_of_the_segment_is_incomplete() {
        let heads = [
            head(1, "a", None),
            head(2, "b", Some(3)),
            head(3, "b", None),
        ];
        assert_eq!(incomplete(&heads), vec![1..3]);
        assert!(!covered(&incomplete(&heads), 0));
        assert!(covered(&incomplete(&heads), 2));
    }

    /// The writer restarted after the crash and carried on: the batch is still short,
    /// because the lines after it carry another `ts`, and they are complete themselves.
    #[test]
    fn a_batch_cut_mid_file_is_incomplete_and_what_follows_is_not() {
        let heads = [
            head(2, "b", Some(3)),
            head(3, "b", None),
            head(4, "c", None),
            head(5, "d", Some(2)),
            head(6, "d", None),
        ];
        assert_eq!(incomplete(&heads), vec![0..2]);
    }

    /// A new header ends the previous batch, and a `seq` gap does too.
    #[test]
    fn a_new_header_or_a_seq_gap_ends_the_batch() {
        let heads = [
            head(1, "b", Some(3)),
            head(2, "b", None),
            head(3, "b", Some(2)),
            head(4, "b", None),
        ];
        assert_eq!(incomplete(&heads), vec![0..2]);
        let gap = [head(1, "b", Some(2)), head(3, "b", None)];
        assert_eq!(incomplete(&gap), vec![0..1]);
    }

    /// `batch` of 0 or 1 is not a marker.
    #[test]
    fn a_count_below_two_is_not_a_marker() {
        let heads = [head(1, "a", Some(1)), head(2, "a", Some(0))];
        assert!(incomplete(&heads).is_empty());
    }

    /// A boundary between two single events, and one after a complete batch, cuts nothing.
    #[test]
    fn lines_after_single_events_and_whole_batches_stand_alone() {
        let before = [
            head(1, "a", None),
            head(2, "b", Some(2)),
            head(3, "b", None),
        ];
        let tail = [
            head(4, "b", None),
            head(5, "c", Some(2)),
            head(6, "c", None),
        ];
        assert_eq!(separable(&before, false, &tail), Some(true));
        assert_eq!(separable(&[], false, &tail), Some(true));
        assert_eq!(separable(&before, false, &[]), Some(true));
    }

    /// A header ahead of the boundary whose lines run on past it: the batch is completed
    /// by the tail, or stays short and takes the tail's first line with it.
    #[test]
    fn a_batch_across_the_boundary_is_not_separable() {
        let before = [
            head(1, "a", None),
            head(2, "b", Some(3)),
            head(3, "b", None),
        ];
        let completes = [head(4, "b", None), head(5, "c", None)];
        assert_eq!(separable(&before, false, &completes), Some(false));
        let longer = [head(2, "b", Some(4)), head(3, "b", None)];
        let still_short = [head(4, "b", None), head(5, "c", None)];
        assert_eq!(separable(&longer, false, &still_short), Some(false));
        // The same header, and a tail that does not continue it: the batch is short either
        // way, and the tail reads the same alone.
        let unrelated = [head(4, "c", None)];
        assert_eq!(separable(&before, false, &unrelated), Some(true));
        let own_header = [head(4, "b", Some(2)), head(5, "b", None)];
        assert_eq!(separable(&before, false, &own_header), Some(true));
    }

    /// With lines unread ahead of `before`, an unbroken run of `ts` and `seq` into the
    /// tail leaves the question open; any break in the run settles it.
    #[test]
    fn an_unbroken_run_from_unread_lines_needs_more_of_the_segment() {
        let run = [head(7, "b", None), head(8, "b", None)];
        let next = [head(9, "b", None)];
        assert_eq!(separable(&run, true, &next), None);
        assert_eq!(separable(&[], true, &next), None);
        assert_eq!(separable(&run, false, &next), Some(true));
        let other_ts = [head(9, "c", None)];
        assert_eq!(separable(&run, true, &other_ts), Some(true));
        let gap = [head(10, "b", None)];
        assert_eq!(separable(&run, true, &gap), Some(true));
        let header = [head(9, "b", Some(2)), head(10, "b", None)];
        assert_eq!(separable(&run, true, &header), Some(true));
        let broken = [head(3, "a", None), head(8, "b", None)];
        assert_eq!(separable(&broken, true, &next), Some(true));
    }
}
