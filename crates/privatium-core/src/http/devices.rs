// This file is part of Privatium
// crates/privatium-core/src/http/devices.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-06
// Last Modified: 2026-12-28
// Summary: The devices page and the code page (spec/protocol.md §7.1, §7.2, §9.2;
//          spec/data-dictionary.md §3.2) — a window for devices or for a node — and the
//          owner's part of the node page: the display-name cell with the pencil that edits it
//          in place, the join form (§2.3.1), this node's standing, and the nodes discovered on
//          the network as peers and strangers (§6.1), by ID — each named once, since a space
//          with no display name advertises its own ID as its name. The code is shown in both
//          renderings, words first (§7.2). Under each other space the page says when the last
//          copy with it finished and, when the latest did not, why (§10.4). Every label, user
//          agent and display name is a device's or the owner's text and is escaped on the way
//          into the page; the forms appear for the owner alone.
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

use crate::http::pairing::DISCLOSURE;
use crate::http::shell::{Context, code, dl, query};
use crate::icons::{escape, icon};
use crate::identity::NodeId;
use crate::pair::join::{self, NAME_REFUSED, NOT_PRIVATIUM, UNREACHABLE};
use crate::pair::{CodeError, PairError, Pairing, PairingSnapshot, qr};
use crate::{Error, Result, sys};

/// One active device as the page lists it.
struct DeviceRow {
    id: String,
    kind: Option<String>,
    replica: Option<bool>,
    label: Option<String>,
    paired_at: Option<String>,
    last_seen_at: Option<String>,
    user_agent: Option<String>,
    /// `sys_node.display_name` for a device that is also a space in this store, so the
    /// row can name it the way the discovered-spaces lists do.
    display_name: Option<String>,
    /// Whether the device declared signed sessions when it paired (`spec/protocol.md §8.3`).
    signed_sessions: bool,
}

fn active_devices(cx: &Context<'_>) -> Result<Vec<DeviceRow>> {
    query(
        cx.node,
        &format!(
            "SELECT d.id, d.kind, d.replica, d.label, d.paired_at, d.last_seen_at, \
             d.user_agent, n.display_name, COALESCE(d.signed_sessions, 0) <> 0 \
             FROM v_device_active d LEFT JOIN {} n ON n.id = d.id ORDER BY d.id",
            sys::NODE
        ),
        |row| {
            Ok(DeviceRow {
                id: row.get(0)?,
                kind: row.get(1)?,
                replica: row.get(2)?,
                label: row.get(3)?,
                paired_at: row.get(4)?,
                last_seen_at: row.get(5)?,
                user_agent: row.get(6)?,
                display_name: row.get(7)?,
                signed_sessions: row.get(8)?,
            })
        },
    )
}

/// The user-facing word for a device kind: the shell calls a node a space.
fn kind_word(kind: Option<&str>) -> &str {
    match kind {
        Some("node") => "space",
        other => other.unwrap_or(""),
    }
}

/// `/settings/devices`: the pairing state with the button that opens it, then every
/// active device with its label form and its revoke button. A paired session sees the
/// list and none of the forms.
pub fn page(cx: &Context<'_>, body: &mut String) -> Result<()> {
    let node = cx.node;
    let now = jiff::Timestamp::now();
    let open = node.pairing_open(now);
    let for_node = node.pairing().is_some_and(Pairing::is_for_node);
    body.push_str("<div class=\"pv-card\"><h3>");
    body.push_str(&icon("qr-code"));
    body.push_str(" Pair a device</h3>\n");
    if open {
        let _ = writeln!(
            body,
            "<p>Pairing is <strong>open</strong>{}. The code is on the \
             <a href=\"/settings/devices/pairing\">pairing page</a>.</p>",
            if for_node { " for another space" } else { "" }
        );
    } else {
        body.push_str(
            "<p>Pairing is <strong>closed</strong>: nothing can pair until you open it.</p>\n",
        );
    }
    if cx.owner {
        let action = "/settings/devices/pair";
        let admit = "/settings/devices/admit";
        let _ = writeln!(
            body,
            "<form class=\"pv-inline\" method=\"post\" action=\"{action}\">{}\
             <button type=\"submit\" class=\"pv-btn pv-btn-primary\">{} Open pairing</button></form> \
             <form class=\"pv-inline\" method=\"post\" action=\"{admit}\">{}\
             <button type=\"submit\" class=\"pv-btn\">{} Admit a space</button></form> \
             <span class=\"pv-muted\">or run <code>privatium pair</code> or \
             <code>privatium pair --node</code> in a terminal</span>",
            cx.csrf.field(action),
            icon("qr-code"),
            cx.csrf.field(admit),
            icon("hdd-network")
        );
        body.push_str(
            "<p class=\"pv-help\">Pair a device to give a phone or a browser access. Admit a \
             space to add another computer running Privatium to this cluster: it then holds a \
             full copy of your data and the cluster key, and one pairing covers both.</p>\n",
        );
    } else {
        body.push_str(
            "<p class=\"pv-muted\">Open pairing, label a device or revoke one from the space \
             itself: only the owner at its keyboard can.</p>\n",
        );
    }
    body.push_str("</div>\n");

    let rows = active_devices(cx)?;
    let titles = app_titles(cx)?;
    body.push_str(
        "<table class=\"pv-records\" role=\"table\" aria-label=\"Devices\"><thead role=\"rowgroup\"><tr role=\"row\">\
         <th scope=\"col\">Device</th><th scope=\"col\">Kind</th><th scope=\"col\">Replica</th>\
         <th scope=\"col\">Label</th><th scope=\"col\">Browser</th><th scope=\"col\">Connected</th>\
         <th scope=\"col\">Last seen</th><th scope=\"col\">Actions</th></tr></thead><tbody role=\"rowgroup\">\n",
    );
    for row in rows {
        let this_node = row.id == node.id().as_str();
        let id = escape(&row.id);
        // The row came from the log, which anything may have appended to. A form is
        // offered only for an ID shaped as one — the router answers nothing else — and
        // the ID goes into an attribute escaped even then.
        let actionable = cx.owner && !this_node && NodeId::is_valid(&row.id);
        let label_cell = if actionable {
            let action = format!("/settings/devices/{id}/label");
            format!(
                "<form class=\"pv-inline pv-label-form\" method=\"post\" action=\"{action}\">{}\
                 <label for=\"label-{id}\" class=\"pv-visually-hidden\">Label for {id}</label>\
                 <input id=\"label-{id}\" name=\"label\" maxlength=\"{}\" value=\"{}\"> \
                 <button type=\"submit\" class=\"pv-btn\">Save</button></form>",
                cx.csrf.field(&action),
                crate::registry::LABEL_MAX,
                escape(row.label.as_deref().unwrap_or(""))
            )
        } else {
            escape(row.label.as_deref().unwrap_or(""))
        };
        let actions = if actionable {
            let action = format!("/settings/devices/{id}/revoke");
            format!(
                "<form class=\"pv-inline\" method=\"post\" action=\"{action}\">{}\
                 <button type=\"submit\" class=\"pv-btn pv-btn-danger\">{} Revoke {id}</button></form>{}",
                cx.csrf.field(&action),
                icon("x-circle"),
                if row.kind.as_deref() == Some("node") {
                    " <span class=\"pv-help\">Revoking a space removes it from the cluster \
                     on every space that hears of it; it cannot be re-admitted with the same \
                     key.</span>"
                } else {
                    ""
                }
            )
        } else {
            String::new()
        };
        let _ = writeln!(
            body,
            "<tr role=\"row\"><td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Device</span>{} <code>{id}</code>{}{}</td>\
             <td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Kind</span>{}{}</td>\
             <td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Replica</span>{}</td>\
             <td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Label</span>{label_cell}</td>\
             <td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Browser</span>{}</td>\
             <td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Connected</span>{}</td>\
             <td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Last seen</span>{}</td>\
             <td role=\"cell\"><span class=\"pv-cell-label\" aria-hidden=\"true\">Actions</span>{actions}</td></tr>",
            if row.kind.as_deref() == Some("node") {
                icon("hdd-network")
            } else {
                icon("phone")
            },
            found_name(&row.id, row.display_name.as_deref().unwrap_or("")),
            if this_node {
                " <span class=\"pv-badge pv-badge-ok\">this space</span>".to_owned()
            } else if row.kind.as_deref() == Some("node") {
                copy_status(cx, &row, &titles, now)
            } else {
                String::new()
            },
            escape(kind_word(row.kind.as_deref())),
            // The node refuses a session from this device unless the device signs it (§8.3).
            if row.signed_sessions {
                " <span class=\"pv-help\">Signs every connection</span>"
            } else {
                ""
            },
            match row.replica {
                Some(true) => "yes",
                Some(false) => "no",
                None => "",
            },
            escape(row.user_agent.as_deref().unwrap_or("")),
            escape(row.paired_at.as_deref().unwrap_or("—")),
            escape(row.last_seen_at.as_deref().unwrap_or("—")),
        );
    }
    body.push_str("</tbody></table>\n");
    Ok(())
}

/// Every app's title by slug, for naming an app's records in a copy status.
fn app_titles(cx: &Context<'_>) -> Result<BTreeMap<String, String>> {
    Ok(query(
        cx.node,
        &format!("SELECT id, title FROM {} WHERE title IS NOT NULL", sys::APP),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?
    .into_iter()
    .collect())
}

/// How copying with another space went in this process, in words under its name
/// (`spec/protocol.md §10.4`). The icon is hidden from assistive technology, and the
/// words say everything the icon does.
fn copy_status(
    cx: &Context<'_>,
    row: &DeviceRow,
    titles: &BTreeMap<String, String>,
    now: jiff::Timestamp,
) -> String {
    let name = escape(
        row.label
            .as_deref()
            .or(row.display_name.as_deref())
            .filter(|name| !name.is_empty())
            .unwrap_or(&row.id),
    );
    let status = cx.node.sync_status(&row.id);
    let completed = status.and_then(|status| status.completed_at);
    let (glyph, words) = match (status.and_then(|status| status.stopped.as_ref()), completed) {
        (None, Some(at)) => (
            "check-circle",
            format!("Last copied with {name} {}.", crate::log::relative(at, now)),
        ),
        (None, None) => (
            "clock",
            format!("No copy with {name} has finished since Privatium started on this computer."),
        ),
        (Some(stopped), completed) => {
            let records = stopped.app.as_deref().map(|app| match app {
                sys::SLUG => "the list of devices and settings".to_owned(),
                app => escape(titles.get(app).map_or(app, String::as_str)),
            });
            let lead = match completed {
                Some(at) => format!(
                    "Last copied with {name} {}, and the latest copy did not finish.",
                    crate::log::relative(at, now)
                ),
                None => format!(
                    "No copy with {name} has finished since Privatium started on this computer."
                ),
            };
            (
                "exclamation-triangle",
                format!(
                    "{lead} {}",
                    stopped_words(stopped.reason, &name, records.as_deref())
                ),
            )
        }
    };
    format!(
        "<div class=\"pv-help pv-sync\">{} {words}</div>",
        icon(glyph)
    )
}

/// What a pass that did not complete means to the owner, and what to do next. `reason`
/// is the engine's fixed text for the refusal; `name` and `records` are escaped markup.
fn stopped_words(reason: &str, name: &str, records: Option<&str>) -> String {
    let records = records
        .map(|records| format!(" for {records}"))
        .unwrap_or_default();
    const AGAIN: &str = "This space tries again by itself.";
    match reason {
        "no usable endpoint is known"
        | "endpoint connection failed or timed out"
        | "peer handshake timed out"
        | "peer disconnected during handshake"
        | "peer connection closed"
        | "peer connection was lost"
        | "peer response timed out"
        | "peer took too long to finish its part of the pass" => format!(
            "This space could not reach {name}. Check that {name} is turned on, runs \
             Privatium, and is on the same network as this computer. {AGAIN}"
        ),
        "peer certificate expired" => format!(
            "The membership of {name} in this cluster has ended. Choose Admit a space above, \
             then join this cluster again from {name}."
        ),
        "local membership expired or was revoked" => "This space is no longer a member of \
             its cluster, so it copies nothing. Open Settings › Space to see what to do."
            .to_owned(),
        "peer pins changed or peer was revoked"
        | "range sender expired, was revoked, or changed pins"
        | "synchronization control could not be recorded" => format!(
            "{name} was revoked, or its keys changed, while the copy ran. If you did not \
             revoke it, wait a minute. {AGAIN}"
        ),
        "peer certificate or pinned identity was refused"
        | "could not start the pinned handshake"
        | "peer sent an invalid handshake message"
        | "peer handshake exceeds the message bound"
        | "peer refused the authenticated health request"
        | "peer response authentication failed" => format!(
            "{name} could not prove that it is the space this one was joined with. If you set \
             up Privatium again on {name}, revoke it here and admit it again."
        ),
        "peer advertises missing lines for this node's own log" => format!(
            "{name} holds more of this space's own records{records} than this space does, \
             which happens after an older backup is restored. The backup and restore guide \
             says what to do, in the part about putting the identity folder back."
        ),
        "peer refused a push range; ask its heads on the next pass"
        | "push acknowledgement differs from the sent range"
        | "invalid push response" => format!(
            "{name} did not accept the records this space sent{records}. {AGAIN} If this \
             message stays, open the devices page on {name} to see why."
        ),
        "peer refused a pull range"
        | "pull page made no valid sequence progress"
        | "pull cursor differs from the durable received head"
        | "missing or invalid sequence header"
        | "received range could not be durably validated and applied"
        | "pull range exceeded the page limit" => format!(
            "This space could not save the records {name} sent{records}. {AGAIN} If this \
             message stays, restart Privatium on both computers."
        ),
        "local app heads could not be read"
        | "local log head could not be read"
        | "local log heads could not be read"
        | "local log cannot form a bounded page"
        | "local log source could not be opened"
        | "local push range made no sequence progress"
        | "push range exceeds the peer request body bound"
        | "push range exceeded the page limit" => format!(
            "This space could not read its own copy of the records{records}. Check that the \
             disk is not full and that the data folder can be read, then restart Privatium."
        ),
        reason if reason.starts_with("peer certificate is dated more than a day ahead") => {
            "The two computers disagree about the date and time. Set the correct date and \
             time on both of them."
                .to_owned()
        }
        _ => format!(
            "The copy stopped before it finished. {AGAIN} If this message stays, restart \
             Privatium on both computers."
        ),
    }
}

/// The pairing card with no code on it: a heading, `message` as a status, and the
/// button that opens a new window of the kind that just closed. `message` is fixed
/// interface text and is written as markup. The status and the button carry the ids
/// the open card's poll updates, so a poll that finds the window closed changes the
/// words in place and moves focus from the old button to this one.
fn closed_card(cx: &Context<'_>, out: &mut String, message: &str, node: bool) {
    out.push_str("<div id=\"pv-pairing\" class=\"pv-card\"><h3>");
    out.push_str(&icon("qr-code"));
    let _ = writeln!(
        out,
        " Pairing is closed</h3>\n<p id=\"pv-pairing-status\" role=\"status\" data-pv-quiet>{message}</p>"
    );
    let (action, name, label) = if node {
        ("/settings/devices/admit", "hdd-network", "Admit a space")
    } else {
        ("/settings/devices/pair", "qr-code", "Open pairing")
    };
    let _ = writeln!(
        out,
        "<div id=\"pv-pairing-actions\" data-pv-quiet><form class=\"pv-inline\" method=\"post\" action=\"{action}\">{}\
         <button type=\"submit\" id=\"pv-pairing-action\" class=\"pv-btn pv-btn-primary\">{} {label}</button></form></div>",
        cx.csrf.field(action),
        icon(name)
    );
    out.push_str("</div>\n");
}

/// The card of `/settings/devices/pairing`, with the id `pv-pairing`: the four glyphs
/// with their labels beneath, the two words, the QR code as an image with the URL as
/// text beside it, the seconds remaining, a status sentence, the close button, and the
/// sentence `spec/protocol.md §7.7` asks for on a plain-HTTP page.
///
/// While the window is open, the region with the steps, the code and the seconds asks
/// htmx to fetch the page every five seconds and replace that region alone, so a replaced
/// code and the time left appear without a reload, and a card that finds the window
/// closed drops the steps with the code. The region holds no control, so the poll never
/// takes keyboard focus. The same response updates the status sentence's words in place
/// and the actions by id. Both are marked `data-pv-quiet`, so chrome.js skips either
/// while it is unchanged: the status region announces each change once and the button
/// stays put until the window closes. Once the window is closed, or consumed with its
/// outcome known, the poll stops. A consumed window is reported by its outcome
/// (`spec/protocol.md §9.2`): a node's admission is a success only once it has ended as
/// one.
pub fn pairing_card(
    cx: &Context<'_>,
    window: Option<&PairingSnapshot>,
    now: jiff::Timestamp,
) -> Result<String> {
    let mut out = String::new();
    let Some(window) = window else {
        closed_card(
            cx,
            &mut out,
            "No pairing window is open. Open one to show a code, or run \
             <code>privatium pair</code> in a terminal.",
            false,
        );
        return Ok(out);
    };
    if window.closed.is_some() {
        // The window ran out of codes (`spec/protocol.md §7.5`). Its code fields name no
        // usable code, so none is shown.
        closed_card(
            cx,
            &mut out,
            "Pairing closed after too many wrong codes. Open pairing again to get a new code.",
            window.node,
        );
        return Ok(out);
    }
    let consumed = window.consumed_by.as_deref();
    let expires: Option<jiff::Timestamp> = window.expires_at.parse().ok();
    let remaining = expires.map_or(0, |at| at.duration_since(now).as_secs().max(0));
    // A node's window is consumed before `admit` and `joined` cross, so the card keeps
    // following it until the admission has ended one way or the other.
    let pending = window.outcome == Some("pending");
    let failed = window.outcome == Some("failed");
    let polling = pending || (consumed.is_none() && remaining > 0);
    let _ = writeln!(
        out,
        "<div id=\"pv-pairing\" class=\"pv-card\"><h3>{} {}</h3>",
        icon(if window.node {
            "hdd-network"
        } else {
            "qr-code"
        }),
        if window.node {
            "Admit a space"
        } else {
            "Pair a device"
        }
    );
    let _ = writeln!(
        out,
        "<div id=\"pv-pairing-code\"{}>",
        if polling {
            " hx-get=\"/settings/devices/pairing\" hx-trigger=\"every 5s\" \
             hx-select=\"#pv-pairing-code\" hx-swap=\"outerHTML\" \
             hx-select-oob=\"#pv-pairing-status:innerHTML,#pv-pairing-actions\""
        } else {
            ""
        }
    );
    if window.node {
        let _ = writeln!(
            out,
            "<p>On the other space, run <strong><code>privatium pair --join {url}</code></strong> \
             in a terminal — or open its Space settings and use <em>Join a cluster</em> with \
             this address — then type the two words shown here, or the four emoji labels. \
             Whichever space is new joins the other's cluster.</p>",
            url = escape(&window.url)
        );
    } else {
        let _ = writeln!(
            out,
            "<p>On the other device, open <strong><code>{url}</code></strong> — or scan the code — \
             then type the two words shown here, or tap the four emoji.</p>",
            url = escape(&window.url)
        );
    }
    out.push_str("<div class=\"pv-pair-code\">\n");
    match qr::svg(&window.url, &format!("QR code that opens {}", window.url)) {
        Some(svg) => {
            let _ = writeln!(
                out,
                "<figure class=\"pv-qr\">{svg}<figcaption><code>{}</code></figcaption></figure>",
                escape(&window.url)
            );
        }
        None => {
            let _ = writeln!(
                out,
                "<p>Type this address on the other device: <code>{}</code></p>",
                escape(&window.url)
            );
        }
    }
    // Both renderings are shown, always (`spec/protocol.md §7.2`), words first: the words
    // are the rendering a screen reader and a telephone can both carry, and the pad is the
    // one that needs no reading. The order is the same here and on the connect screen.
    let _ = write!(
        out,
        "<div class=\"pv-code\"><h4>Type these two words</h4>\n<p class=\"pv-words\">{} {}</p>\n\
         <h4>Or tap these four emoji</h4>\n<ol class=\"pv-glyphs\">",
        window.words[0], window.words[1]
    );
    for (glyph, label) in window.emoji.iter().zip(window.labels.iter()) {
        let _ = write!(
            out,
            "<li><span class=\"pv-glyph\" aria-hidden=\"true\">{glyph}</span>\
             <span class=\"pv-glyph-label\">{label}</span></li>"
        );
    }
    out.push_str("</ol></div>\n</div>\n");
    if polling {
        let _ = writeln!(
            out,
            "<p class=\"pv-muted\">About {remaining} second{} remain. A code allows five \
             attempts; after that a new code is shown here.</p>",
            if remaining == 1 { "" } else { "s" }
        );
    }
    out.push_str("</div>\n");
    match consumed {
        Some(device) => {
            let name = device_label(cx, device)?;
            let who = format!(
                "<strong>{}</strong> (<code>{}</code>)",
                escape(name.as_deref().unwrap_or(device)),
                escape(device)
            );
            match window.outcome {
                Some("pending") => {
                    let _ = writeln!(
                        out,
                        "<p id=\"pv-pairing-status\" role=\"status\" data-pv-quiet>The code matched. Finishing with {who}; this takes \
                         a few seconds.</p>"
                    );
                }
                Some("failed") => {
                    let _ = writeln!(
                        out,
                        "<p id=\"pv-pairing-status\" role=\"status\" data-pv-quiet>{} {} with {who} did not finish: {}. {}</p>",
                        icon("exclamation-triangle"),
                        if window.node {
                            "The admission"
                        } else {
                            "Pairing"
                        },
                        escape(window.failure.unwrap_or("the reason was not recorded")),
                        if window.node {
                            "Use <em>Admit a space</em> below for a new code, then join again \
                             from the other space."
                        } else {
                            "Open pairing again for a new code."
                        }
                    );
                }
                Some("joined") => {
                    let _ = writeln!(
                        out,
                        "<p id=\"pv-pairing-status\" role=\"status\" data-pv-quiet>{} This space joined the cluster of {who}. This \
                         window is closed.</p>",
                        icon("check-lg")
                    );
                }
                _ => {
                    let _ = writeln!(
                        out,
                        "<p id=\"pv-pairing-status\" role=\"status\" data-pv-quiet>{} {}: {who}. It is on the \
                         <a href=\"/settings/devices\">devices page</a>; this window is closed.</p>",
                        icon("check-lg"),
                        if window.node { "Admitted" } else { "Paired" },
                    );
                }
            }
        }
        None if remaining == 0 => {
            out.push_str(
                "<p id=\"pv-pairing-status\" role=\"status\" data-pv-quiet>This pairing window has closed. \
                 Open pairing again for a new code.</p>\n",
            );
        }
        // The same words on every poll until something changes, so the status region
        // announces a change once and never counts down aloud.
        None => {
            let _ = writeln!(
                out,
                "<p id=\"pv-pairing-status\" role=\"status\" data-pv-quiet>Waiting for {}.{}</p>",
                if window.node {
                    "the other space"
                } else {
                    "a device"
                },
                if window.generation > 0 {
                    " After five wrong attempts the code changed, so use the code shown now."
                } else {
                    ""
                }
            );
        }
    }
    let _ = writeln!(out, "<p class=\"pv-muted pv-disclosure\">{DISCLOSURE}</p>");
    // One id for the button in every state, so htmx puts focus back on whichever button
    // replaces a focused one when the window closes.
    if polling {
        let action = "/settings/devices/pairing/close";
        let _ = writeln!(
            out,
            "<div id=\"pv-pairing-actions\" data-pv-quiet><form class=\"pv-inline\" method=\"post\" action=\"{action}\">{}\
             <button type=\"submit\" id=\"pv-pairing-action\" class=\"pv-btn\">{} Close pairing</button></form></div>",
            cx.csrf.field(action),
            icon("x-lg")
        );
    } else {
        // After a failed admission the next step is another window for a node.
        let (action, name, label) = if failed && window.node {
            ("/settings/devices/admit", "hdd-network", "Admit a space")
        } else {
            ("/settings/devices/pair", "qr-code", "Open pairing again")
        };
        let _ = writeln!(
            out,
            "<div id=\"pv-pairing-actions\" data-pv-quiet><form class=\"pv-inline\" method=\"post\" action=\"{action}\">{}\
             <button type=\"submit\" id=\"pv-pairing-action\" class=\"pv-btn pv-btn-primary\">{} {label}</button></form></div>",
            cx.csrf.field(action),
            icon(name)
        );
    }
    out.push_str("</div>\n");
    Ok(out)
}

/// A device's label, if it has one.
fn device_label(cx: &Context<'_>, device: &str) -> Result<Option<String>> {
    let sql = format!("SELECT label FROM {} WHERE id = ?1", sys::DEVICE);
    let conn = cx.node.store().conn();
    match conn.query_row(&sql, rusqlite::params![device], |row| {
        row.get::<_, Option<String>>(0)
    }) {
        Ok(label) => Ok(label),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(crate::Error::Store(Box::new(crate::StoreError::Sql(error)))),
    }
}

/// The machine's own name, when the platform hands it over without a system call:
/// `COMPUTERNAME` on Windows, `HOSTNAME` where the environment carries it, else the first
/// line of `/etc/hostname`. Trailing domain parts are kept; control characters and
/// surrounding space are not. `None` where none of the three answers, which is the
/// ordinary case on macOS.
///
/// This fills the settings page alone. What this space calls itself on the network is
/// still `sys_node.display_name` or the Node ID (`spec/protocol.md §6.1`): a machine name
/// the owner never chose is a poor thing to broadcast, and reading one here does not make
/// it one.
#[must_use]
pub fn machine_name() -> Option<String> {
    let from_env = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .ok();
    let raw = match from_env {
        Some(name) => name,
        None => std::fs::read_to_string("/etc/hostname").ok()?,
    };
    let cleaned: String = raw
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// The Display name cell of the node page, escaped and ready to place: the name the owner
/// set, else this machine's name marked as the stand-in it is, else `(not set)`.
#[must_use]
pub fn display_name_value(stored: Option<&str>, machine: Option<&str>) -> String {
    match (stored, machine) {
        (Some(name), _) => escape(name),
        (None, Some(machine)) => format!(
            "{} <span class=\"pv-muted\">— this computer's name, until you set one</span>",
            escape(machine)
        ),
        (None, None) => "<span class=\"pv-muted\">(not set)</span>".to_owned(),
    }
}

/// The Display name cell with the owner's pencil beside it: a disclosure whose summary is
/// the pencil and whose content is the naming form, so the name is edited where it is read
/// rather than in a second form further down the page. A session that is not the owner
/// sees the value alone.
pub fn display_name_cell(cx: &Context<'_>, stored: Option<&str>) -> String {
    let value = display_name_value(stored, machine_name().as_deref());
    if !cx.owner {
        return value;
    }
    let action = "/settings/name";
    format!(
        "{value} <details class=\"pv-name-edit\"><summary aria-label=\"Edit display name\" \
         title=\"Edit display name\">{pencil}</summary>\
         <form method=\"post\" action=\"{action}\">{token}\
         <label for=\"display-name\" class=\"pv-visually-hidden\">Display name</label>\
         <input id=\"display-name\" name=\"display_name\" maxlength=\"{max}\" value=\"{current}\" \
         autocomplete=\"off\">\
         <button type=\"submit\" class=\"pv-btn pv-btn-primary\">Save name</button>\
         <p class=\"pv-help\">Shown to your other devices when they look for this space. Leave \
         it empty to show the Space ID instead.</p></form></details>",
        pencil = icon("pencil"),
        token = cx.csrf.field(action),
        max = crate::registry::DISPLAY_NAME_MAX,
        current = escape(stored.unwrap_or("")),
    )
}

/// The owner's part of the node page: this node's standing in its cluster (`§2.3.1`,
/// `§2.3.4`), the join form (`§2.3.1`), and the nodes discovered on this network as the
/// cluster's peers and as strangers, keyed by ID (`§6.1`, `Node::peers`,
/// `Node::strangers`). The display name is edited in its own cell above
/// (`display_name_cell`). `join` is a join from the form that just failed, which the
/// form shows again.
pub fn node_section(cx: &Context<'_>, body: &mut String, join: Option<&JoinFailure>) {
    standing_section(cx, body);
    if cx.owner {
        join_form(cx, body, join);
    }
    let running = cx.node.discovery_status().is_some();
    body.push_str("<h3>Your other spaces on this network</h3>\n");
    let peers = cx.node.peers();
    if !running {
        body.push_str(
            "<p class=\"pv-muted\">Discovery is not running, so no other space can be seen from \
             here.</p>\n",
        );
    } else if peers.is_empty() {
        body.push_str(
            "<p class=\"pv-muted\">No other space of this cluster has been seen on this network \
             yet. Admit one from the devices page, or join one above.</p>\n",
        );
    } else {
        found_list(body, &peers);
    }
    body.push_str("<h3>Other spaces on this network</h3>\n");
    let strangers = cx.node.strangers();
    if !running {
        body.push_str("<p class=\"pv-muted\">Discovery is not running.</p>\n");
    } else if strangers.is_empty() {
        body.push_str("<p class=\"pv-muted\">No space of another cluster has been seen.</p>\n");
    } else {
        body.push_str(
            "<p class=\"pv-help\">These belong to other clusters — a neighbour's, or a space of \
             yours that has not joined this cluster. They are never contacted.</p>\n",
        );
        found_list(body, &strangers);
    }
}

/// The cluster this node belongs to, and what its certificate or a revocation says.
fn standing_section(cx: &Context<'_>, body: &mut String) {
    let now = jiff::Timestamp::now();
    body.push_str("<h3>Cluster</h3>\n<dl>\n");
    dl(
        body,
        "Cluster ID",
        &code(cx.node.identity().cluster_id().as_str()),
    );
    let expires = escape(&cx.node.identity().certificate().expires_at);
    match cx.node.standing(now) {
        Ok(crate::Standing::Member) => {
            dl(
                body,
                "Certificate",
                &format!(
                    "valid until {expires}; this space renews it by itself when fewer than 90 days remain"
                ),
            );
            dl(
                body,
                "Shared data",
                "Your admitted spaces synchronize over the local network when discovered, \
                 every minute, and one second after a write. Each keeps every device's \
                 logs. Joining combines the app data already held by both spaces.",
            );
        }
        // A space with no other space of its cluster left renews its own certificate,
        // since nobody could re-admit it (spec/protocol.md §2.3.1); this shows until it has.
        Ok(crate::Standing::Expired) if cx.node.renews_alone().unwrap_or(false) => {
            dl(
                body,
                "Certificate",
                &format!(
                    "<span class=\"pv-badge pv-badge-warn\">{} expired</span> on {expires}. \
                     No other space of its cluster is left to re-admit it, so it renews its \
                     own certificate at its next start or daily check. Until then it serves \
                     you here and answers no other device. To renew it now, restart Privatium.",
                    icon("shield-exclamation")
                ),
            );
        }
        // Every other space of the cluster that is not revoked could still re-admit this
        // one, whatever expiry its row records, so the owner revokes the ones that are gone.
        Ok(crate::Standing::Expired) => {
            dl(
                body,
                "Certificate",
                &format!(
                    "<span class=\"pv-badge pv-badge-warn\">{} expired</span> on {expires}. \
                     This space serves you here and answers no other device until it is \
                     re-admitted: run <code>privatium pair --node</code> on another space of \
                     this cluster and join it from here, or open <em>Admit a space</em> here \
                     and run <code>privatium pair --join</code> there. If the other spaces of \
                     this cluster are gone for good, revoke them on the \
                     <a href=\"/settings/devices\">Devices page</a>. This space then renews \
                     its own certificate at its next daily check or start.",
                    icon("shield-exclamation")
                ),
            );
        }
        Ok(crate::Standing::Revoked) => {
            dl(
                body,
                "Standing",
                &format!(
                    "<span class=\"pv-badge pv-badge-alert\">{} revoked</span>. This space was \
                     revoked from its cluster; it serves you here and nobody else, and it \
                     cannot be re-admitted with this key. To use it again, stop it, delete \
                     its <code>identity</code> folder, start it, and admit it as a new space.",
                    icon("shield-exclamation")
                ),
            );
        }
        Err(_) => {
            dl(body, "Standing", "could not be read");
        }
    }
    body.push_str("</dl>\n");
}

/// The field of the join form an error is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JoinField {
    Address,
    Code,
    /// The join was refused for a reason neither field can fix.
    Neither,
}

/// A join from the form that did not happen, as the form shows it again: the address as
/// the owner typed it, and the error beside the field it is about. The code is never
/// kept, so it appears in no page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JoinFailure {
    address: String,
    field: JoinField,
    message: String,
}

impl JoinFailure {
    /// The join of the address `typed` ended with `error`.
    pub(crate) fn new(typed: &str, error: &Error) -> Self {
        // The joining node finds a wrong code itself, before it sends anything, and
        // reports it as a refused join that carries the pairing error's own words.
        let wrong_code = match error {
            Error::Pair(PairError::WrongCode) => true,
            Error::Join { problem, .. } => *problem == PairError::WrongCode.to_string(),
            _ => false,
        };
        let (field, message) = match error {
            _ if wrong_code => (
                JoinField::Code,
                "That code did not match. Check the code on the other space and enter it again."
                    .to_owned(),
            ),
            Error::Join { problem, .. } if problem == UNREACHABLE => (
                JoinField::Address,
                "Could not reach that address. Check that it is right and that Privatium is \
                 running there."
                    .to_owned(),
            ),
            Error::Join { problem, .. } if problem == NOT_PRIVATIUM => (
                JoinField::Address,
                "That address answered, but not as Privatium. Check the address and the port \
                 number."
                    .to_owned(),
            ),
            Error::Join { problem, .. } if problem == NAME_REFUSED => (
                JoinField::Address,
                "That space does not answer to the name in this address. Enter the address it \
                 shows when it starts, or ask its owner to add the name to allowed_hosts under \
                 [node] in its config.toml."
                    .to_owned(),
            ),
            other => (JoinField::Neither, other.to_string()),
        };
        Self::checked(typed, field, message)
    }

    /// The code typed with the address `typed` could not be read, so nothing was dialed.
    pub(crate) fn code(typed: &str, error: &CodeError) -> Self {
        let message = match error {
            CodeError::Empty => {
                "Enter the code the other space shows: the two words, or the four emoji labels."
            }
            CodeError::Unrecognized => {
                "That code was not recognized. Enter the two words, or the four emoji labels, \
                 that the other space shows."
            }
        };
        Self::checked(typed, JoinField::Code, message.to_owned())
    }

    /// An address that is not one is the error, whatever else went wrong, because it is
    /// the first field and the join could not have started from it.
    fn checked(typed: &str, field: JoinField, message: String) -> Self {
        let address = typed.trim().to_owned();
        if join::join_target(&join::typed_url(&address)).is_err() {
            return Self {
                address,
                field: JoinField::Address,
                message: "Enter the address exactly as the other space shows it, such as \
                          http://192.0.2.5:8420."
                    .to_owned(),
            };
        }
        Self {
            address,
            field,
            message,
        }
    }
}

/// The attributes of a join field an error is about: marked invalid, tied to the error,
/// and given the focus. A field with no error gets none.
fn join_field_attributes(id: &str, invalid: bool) -> String {
    if invalid {
        format!(" aria-invalid=\"true\" aria-describedby=\"{id}-error\" autofocus")
    } else {
        String::new()
    }
}

/// The error paragraph for the join field `id`, or nothing.
fn join_error(id: &str, failure: Option<&JoinFailure>) -> String {
    failure.map_or_else(String::new, |failure| {
        format!(
            "<p id=\"{id}-error\" class=\"pv-error\" role=\"alert\">{} {}</p>",
            icon("exclamation-triangle"),
            escape(&failure.message)
        )
    })
}

/// The form that joins another space's cluster (`spec/protocol.md §2.3.1`,
/// `spec/cli.md §8`): the address the other space printed and the code it shows. Its
/// `id` is where the launcher's "I already use Privatium on another computer" answer
/// leads (`spec/app-contract.md §9`). After a failed join it keeps the address, puts the
/// error beside the field it is about, and gives that field the focus.
fn join_form(cx: &Context<'_>, body: &mut String, failure: Option<&JoinFailure>) {
    let action = "/settings/join";
    let about = |field: JoinField| failure.filter(|f| f.field == field);
    let (on_address, on_code) = (about(JoinField::Address), about(JoinField::Code));
    // A refusal neither field can fix is said at the top of the form, which takes the
    // focus so the owner hears it before the fields.
    let general = about(JoinField::Neither).map_or_else(String::new, |failure| {
        format!(
            "<p id=\"join-error\" class=\"pv-error\" role=\"alert\" tabindex=\"-1\" \
             autofocus>{} {}</p>",
            icon("exclamation-triangle"),
            escape(&failure.message)
        )
    });
    let typed = failure.map_or_else(String::new, |failure| {
        format!(" value=\"{}\"", escape(&failure.address))
    });
    let _ = writeln!(
        body,
        "<form id=\"join\" method=\"post\" action=\"{action}\" class=\"pv-join-form\">{token}\
         <h4>Join a cluster</h4>{general}\
         <p class=\"pv-help\">On the other space, open its devices page and choose \
         <em>Admit a space</em>, or run <code>privatium pair --node</code>. Enter the address \
         it shows and the code — the two words, or the four emoji labels. Whichever space is \
         new joins the other's cluster; this space then holds the same data and the same \
         devices as the other.</p>\
         <label for=\"join-url\">Address of the other space</label>\
         <input id=\"join-url\" name=\"url\" inputmode=\"url\" autocomplete=\"off\" \
         placeholder=\"http://192.0.2.5:8420\" maxlength=\"255\"{typed}{url_attributes}>\
         {url_error}\
         <label for=\"join-code\">Code shown there</label>\
         <input id=\"join-code\" name=\"code\" autocomplete=\"off\" autocapitalize=\"none\" \
         spellcheck=\"false\" maxlength=\"120\"{code_attributes}>{code_error}\
         <button type=\"submit\" class=\"pv-btn pv-btn-primary\">{icon} Join</button></form>",
        token = cx.csrf.field(action),
        url_attributes = join_field_attributes("join-url", on_address.is_some()),
        url_error = join_error("join-url", on_address),
        code_attributes = join_field_attributes("join-code", on_code.is_some()),
        code_error = join_error("join-code", on_code),
        icon = icon("hdd-network")
    );
}

/// A space as a line names it: the ID, then the display name when there is one. A space
/// with no display name advertises its Node ID as its name (`spec/protocol.md §6.1`), so
/// printing both unconditionally would print the ID twice.
fn found_name(id: &str, name: &str) -> String {
    if name == id || name.trim().is_empty() {
        String::new()
    } else {
        format!(" {}", escape(name))
    }
}

fn found_list(body: &mut String, found: &[crate::Discovered]) {
    body.push_str("<ul class=\"pv-found\">\n");
    for seen in found {
        let address = seen
            .addrs
            .first()
            .map(|ip| format!("http://{}", std::net::SocketAddr::new(*ip, seen.port)));
        let _ = writeln!(
            body,
            "<li>{} <code>{}</code>{} — {} — {}</li>",
            icon("hdd-network"),
            escape(&seen.id),
            found_name(&seen.id, &seen.name),
            address.map_or_else(|| "no address yet".to_owned(), |a| code(&a)),
            if seen.pair {
                "accepting new devices now"
            } else {
                "not accepting new devices"
            }
        );
    }
    body.push_str("</ul>\n");
}

/// The two rows of the node page's card that this module knows: where the node listens.
pub fn listening_rows(cx: &Context<'_>, body: &mut String) {
    dl(
        body,
        "On this network",
        &format!(
            "{} — the address a phone on the same network opens",
            code(&cx.node.listen_url())
        ),
    );
    dl(
        body,
        "On this computer",
        &code(&format!("http://127.0.0.1:{}/", cx.node.config().node.port)),
    );
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::sync::{PeerStatus, Stopped};
    use base64::Engine as _;

    /// The devices page as the owner sees it.
    fn render(node: &crate::Node) -> String {
        let report = crate::LoadReport::default();
        let csrf = crate::http::csrf::Csrf::new(&node.identity);
        let cx = Context {
            node,
            report: &report,
            csrf: &csrf,
            owner: true,
        };
        let mut body = String::new();
        page(&cx, &mut body).unwrap();
        body
    }

    /// A paired space labeled `label`, and the app `notes` titled Notes.
    fn with_space(node: &mut crate::Node, id: &str, label: &str) {
        let key = base64::engine::general_purpose::STANDARD.encode([1u8; 32]);
        node.sys
            .put(
                sys::DEVICE,
                id,
                &serde_json::json!({
                    "kind": "node",
                    "replica": true,
                    "label": label,
                    "ed25519_pub": key,
                    "x25519_pub": key,
                    "paired_at": "2026-09-06T10:00:00.000Z",
                    "paired_via": "lan",
                }),
            )
            .unwrap();
        node.sys
            .put(sys::APP, "notes", &serde_json::json!({ "title": "Notes" }))
            .unwrap();
        node.refresh().unwrap();
    }

    /// Next to each other space, the devices page says in words when the last copy with
    /// it finished and, when the latest one did not, why and what to do. A label is the
    /// device's text and is escaped like everywhere else on the page.
    #[test]
    fn test_the_devices_page_says_when_each_space_last_copied_and_why_copying_stopped() {
        let root = tempfile::tempdir().unwrap();
        let mut node = crate::Node::open(root.path()).unwrap();
        with_space(&mut node, "k7m2q9xf", "Desktop");
        with_space(&mut node, "b3nn8t2q", "<b>Laptop</b>");
        let page = render(&node);
        assert!(
            page.contains(
                "No copy with Desktop has finished since Privatium started on this computer."
            ),
            "{page}"
        );

        let now = jiff::Timestamp::now();
        let mut copied = PeerStatus::default();
        copied.completed_at = Some(now - jiff::SignedDuration::from_hours(72));
        node.sync_status.insert("k7m2q9xf".into(), copied);
        let mut refused = PeerStatus::default();
        refused.completed_at = Some(now - jiff::SignedDuration::from_hours(2));
        refused.stopped = Some(Stopped {
            reason: "peer refused a push range; ask its heads on the next pass",
            app: Some("notes".into()),
        });
        node.sync_status.insert("b3nn8t2q".into(), refused);
        let page = render(&node);
        assert!(
            page.contains("Last copied with Desktop 3 days ago."),
            "{page}"
        );
        assert!(
            page.contains(
                "Last copied with &lt;b&gt;Laptop&lt;/b&gt; 2 hours ago, and the latest copy did \
                 not finish. &lt;b&gt;Laptop&lt;/b&gt; did not accept the records this space \
                 sent for Notes. This space tries again by itself."
            ),
            "{page}"
        );
        assert!(!page.contains("<b>Laptop"), "{page}");
        // Only the two other spaces have a copy status; this space's own row has none.
        assert_eq!(
            page.matches("class=\"pv-help pv-sync\"").count(),
            2,
            "{page}"
        );
    }
}
