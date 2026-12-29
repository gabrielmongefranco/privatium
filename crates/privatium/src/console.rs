// This file is part of Privatium
// crates/privatium/src/console.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-12-28
// Last Modified: 2026-12-28
// Summary: The error a command stops with, and on Windows a pause after it when the program has a
//          console window of its own. Explorer gives a console program a new window when the
//          owner double-clicks it, and that window closes the moment the program exits, so
//          without the pause a startup error would flash and vanish unread.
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

use std::io::{BufRead, Write};

/// Print the error a command stopped with, as one line, and when `wait` is set ask for
/// Enter and wait for it, so a window that closes with the program stays open until the
/// owner has read why it stopped.
///
/// Write and read failures are ignored: the error is being reported on the way out, and
/// there is nowhere else to report a second one.
pub fn report_failure(
    error: &anyhow::Error,
    wait: bool,
    input: &mut impl BufRead,
    output: &mut impl Write,
) {
    let _ = writeln!(output, "privatium: {}", crate::node::one_line(error));
    if !wait {
        return;
    }
    let _ = writeln!(output, "privatium: press Enter to close this window.");
    let _ = output.flush();
    let mut line = String::new();
    let _ = input.read_line(&mut line);
}

/// Whether this process has a console window of its own that closes when it exits: on
/// Windows, it is the only process attached to its console and reads from it.
///
/// Explorer creates a console for a console program it starts, and that program is then
/// alone on it. A program started from Command Prompt, PowerShell or Windows Terminal
/// shares the console with the shell that started it, and the window stays when it exits.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn has_own_window() -> bool {
    use std::io::IsTerminal as _;
    use windows_sys::Win32::System::Console::GetConsoleProcessList;

    let mut attached = [0u32; 2];
    // SAFETY: `attached` is valid for writes of two `u32` values and the count passed is
    // two, so the call writes only inside the buffer. With no console it writes nothing
    // and returns 0; with more processes than fit it writes nothing and returns how many.
    let count = unsafe { GetConsoleProcessList(attached.as_mut_ptr(), 2) };
    count == 1 && std::io::stdin().is_terminal()
}

/// Elsewhere a terminal keeps its window when a program exits, so there is never a window
/// to hold open.
#[cfg(not(windows))]
pub fn has_own_window() -> bool {
    false
}

// AGENTS.md, Style: unwrap() is permitted in tests.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    /// With a window of its own the error is followed by a request for Enter, and the
    /// line the owner types is read; nothing past it is.
    #[test]
    fn a_failure_in_its_own_window_waits_for_enter() {
        let error = anyhow::anyhow!("port 8420 is already in use");
        let mut input = std::io::Cursor::new(b"\nleft over\n".to_vec());
        let mut output = Vec::new();
        report_failure(&error, true, &mut input, &mut output);
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "privatium: port 8420 is already in use\n\
             privatium: press Enter to close this window.\n"
        );
        assert_eq!(input.position(), 1, "one line is read");
    }

    /// In a terminal the error is the whole report, and nothing is read.
    #[test]
    fn a_failure_in_a_terminal_reports_and_returns() {
        let error = anyhow::anyhow!("port 8420 is already in use");
        let mut input = std::io::Cursor::new(b"\n".to_vec());
        let mut output = Vec::new();
        report_failure(&error, false, &mut input, &mut output);
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "privatium: port 8420 is already in use\n"
        );
        assert_eq!(input.position(), 0, "nothing is read");
    }

    /// Outside Windows a terminal keeps its window, so the program never waits.
    #[cfg(not(windows))]
    #[test]
    fn outside_windows_there_is_no_window_to_hold_open() {
        assert!(!has_own_window());
    }
}
