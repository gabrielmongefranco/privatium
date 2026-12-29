// This file is part of Privatium
// crates/privatium-core/src/device_name.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-28
// Last Modified: 2026-12-28
// Summary: The names Windows reserves for devices, such as CON and NUL. Windows opens the device
//          instead of a file for any such name, with or without an extension, so a table
//          name (spec/app-contract.md §4.5) and a part of an installed app's file name
//          (spec/cli.md §4.1) may not be one of them, on any platform.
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

/// The device names without a number. `COM` and `LPT` are reserved with a digit after
/// them, which [`is_device_name`] checks separately.
const PLAIN: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];

/// Whether Windows reads `part`, one file or folder name, as a device: `CON`, `PRN`,
/// `AUX`, `NUL`, `COM1` to `COM9` or `LPT1` to `LPT9`, in any letter case, with any
/// extension after the first dot and with any spaces before it. Windows also reserves
/// `COM` and `LPT` followed by a superscript one, two or three, so those count too.
#[must_use]
pub(crate) fn is_device_name(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    if PLAIN.iter().any(|name| stem.eq_ignore_ascii_case(name)) {
        return true;
    }
    let (Some(prefix), Some(number)) = (stem.get(..3), stem.get(3..)) else {
        return false;
    };
    (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        && matches!(
            number,
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "\u{b9}" | "\u{b2}" | "\u{b3}"
        )
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    /// Every reserved name, in each letter case, alone and with an extension.
    #[test]
    fn every_device_name_is_recognized_in_any_case_and_with_any_extension() {
        let mut names: Vec<String> = PLAIN.iter().map(|name| (*name).to_owned()).collect();
        for prefix in ["COM", "LPT"] {
            for number in 1..=9 {
                names.push(format!("{prefix}{number}"));
            }
            for superscript in ['\u{b9}', '\u{b2}', '\u{b3}'] {
                names.push(format!("{prefix}{superscript}"));
            }
        }
        for name in &names {
            for spelled in [
                name.clone(),
                name.to_lowercase(),
                format!("{name}.txt"),
                format!("{}.tar.gz", name.to_lowercase()),
                format!("{name}  .log"),
            ] {
                assert!(is_device_name(&spelled), "{spelled:?}");
            }
        }
    }

    /// A name that only starts or ends like a device name is an ordinary file name.
    #[test]
    fn names_that_only_resemble_a_device_are_ordinary() {
        for name in [
            "",
            "console",
            "con_list",
            "acon",
            "com",
            "com0",
            "com10",
            "lpt",
            "lpt0",
            "nul2",
            ".con",
            " con",
            "com 1",
            "comx",
            "auxiliary.txt",
        ] {
            assert!(!is_device_name(name), "{name:?}");
        }
    }
}
