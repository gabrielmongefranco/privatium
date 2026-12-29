// This file is part of Privatium
// crates/privatium/src/pair.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-06
// Last Modified: 2026-12-28
// Summary: `privatium pair` (spec/cli.md §8): open a pairing window on the running node — for devices
//          or, with --node, for another node — print the code both ways and the QR code,
//          follow the window until what consumed it has ended or it closes; and `--join`, the
//          other machine's half, which reads the code from the terminal and asks the running
//          node to join.
//          Both talk to the node over loopback (spec/protocol.md §9.2), on the port the node
//          recorded in local/port or else the configured one, and open no node of their own,
//          and both first check that the node answering is the data folder's own.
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

use std::io::{BufRead as _, Read as _, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use privatium_core::pair::qr;
use privatium_core::{Config, NodeId, Paths, pair};
use serde_json::Value;

use crate::cli::Global;
use crate::node;

/// How often the window is read while it is open (`spec/cli.md §8`).
const POLL: Duration = Duration::from_secs(2);

/// The most bytes an answer may carry; a window's JSON is a few hundred.
const ANSWER_LIMIT: usize = 64 * 1024;

/// How long to wait for the node's answer: a window's is immediate; a join takes the
/// exchange with the other node, which that node bounds at thirty seconds.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
const JOIN_TIMEOUT: Duration = Duration::from_secs(60);

/// `pair [--open] [--timeout <seconds>] [--node]`.
pub fn pair(global: &Global, open: bool, timeout: u64, for_node: bool) -> Result<u8> {
    let node = loopback(global)?;
    let ttl = timeout.clamp(1, pair::TTL.as_secs());
    if timeout != ttl {
        eprintln!(
            "privatium pair: --timeout {timeout} is outside 1 to {} seconds; using {ttl} \
             (spec/protocol.md §7.5)",
            pair::TTL.as_secs()
        );
    }
    let body = format!("{{\"ttl\":{ttl},\"node\":{for_node}}}");
    let window = request(node, "POST", "/api/v1/pair", &body, ANSWER_TIMEOUT)?;
    let is_node_window = window["node"].as_bool().unwrap_or(false);
    if is_node_window != for_node {
        eprintln!(
            "privatium pair: a pairing window for {} is already open on this space; close it \
             from the devices page or wait for it to expire, then try again",
            if is_node_window {
                "another space"
            } else {
                "devices"
            }
        );
        return Ok(1);
    }
    let url = window["url"].as_str().unwrap_or_default().to_owned();
    print_window(&window, &url, for_node);
    if open {
        node::open_browser(&format!("http://{node}/settings/devices"));
    }

    let mut generation = window["generation"].as_u64().unwrap_or(0);
    loop {
        std::thread::sleep(POLL);
        let current = request(node, "GET", "/api/v1/pair", "", ANSWER_TIMEOUT)?;
        if current.is_null() {
            eprintln!(
                "privatium pair: the pairing window closed without {} pairing",
                if for_node { "a space" } else { "a device" }
            );
            return Ok(1);
        }
        if let Some(device) = current["consumed_by"].as_str() {
            // A consumed window says how it ended (`spec/protocol.md §9.2`). A node's
            // window is consumed before its admission ends, so `pending` is followed
            // further and only a finished outcome is reported as a success.
            match current["outcome"].as_str() {
                Some("pending") => continue,
                Some("failed") => {
                    let why = current["failure"]
                        .as_str()
                        .unwrap_or("the reason was not recorded");
                    if for_node {
                        eprintln!(
                            "privatium pair: the admission of space {device} did not finish: \
                             {why}. Run this command again to get a new code, then join again \
                             from the other space."
                        );
                    } else {
                        eprintln!(
                            "privatium pair: pairing with {device} did not finish: {why}. Run \
                             this command again to get a new code."
                        );
                    }
                    return Ok(1);
                }
                Some("joined") => {
                    println!("privatium pair: this space joined the cluster of space {device}");
                }
                // A node that reports no outcome, or `admitted` or `paired`.
                _ if for_node => {
                    println!("privatium pair: admitted space {device} to this cluster");
                }
                _ => println!("privatium pair: paired {device}"),
            }
            return Ok(0);
        }
        if current["closed"].as_str().is_some() {
            eprintln!(
                "privatium pair: pairing closed after too many wrong codes. Run this command \
                 again to get a new code."
            );
            return Ok(1);
        }
        let now = current["generation"].as_u64().unwrap_or(0);
        if now != generation {
            generation = now;
            println!("privatium pair: five attempts used up that code; the new code is:");
            print_window(&current, &url, for_node);
        }
    }
}

/// `pair --join <url>`: read the code the other machine shows from standard input and
/// ask the running node to join (`spec/cli.md §8`, `spec/protocol.md §2.3.1`). The code
/// is never taken as an argument, so it reaches no shell history and no process list.
pub fn join(global: &Global, url: &str) -> Result<u8> {
    let node = loopback(global)?;
    let url = url.trim();
    if !url.starts_with("http://") {
        bail!(
            "pair --join: the URL is the one the other space printed, starting with http:// (spec/cli.md §8)"
        );
    }
    eprintln!(
        "privatium pair: joining the space at {url}. Type the code shown there — the two \
         words, or the four emoji labels — and press Enter:"
    );
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("reading the code from standard input")?;
    let code = line.trim();
    if code.is_empty() {
        bail!("pair --join: no code was entered");
    }
    if let Err(error) = pair::Code::parse(code) {
        bail!("pair --join: {error}");
    }
    let body = serde_json::json!({ "url": url, "code": code }).to_string();
    let joined = match request(node, "POST", "/api/v1/join", &body, JOIN_TIMEOUT) {
        Ok(joined) => joined,
        Err(error) => {
            eprintln!("privatium pair: {}", crate::node::one_line(&error));
            return Ok(1);
        }
    };
    let cluster = joined["cluster_id"].as_str().unwrap_or("?");
    let peer = joined["peer"].as_str().unwrap_or("?");
    if joined["joined"].as_bool().unwrap_or(false) {
        println!(
            "privatium pair: this space joined cluster {cluster} through space {peer}{}",
            if joined["readmitted"].as_bool().unwrap_or(false) {
                " and was re-admitted with its own key"
            } else {
                ""
            }
        );
    } else {
        println!("privatium pair: admitted space {peer} to this cluster ({cluster})");
    }
    Ok(0)
}

/// The running node's loopback address, once the node answering there is known to be the
/// one whose data folder the global flags name. The node is not opened.
///
/// The port is the one the node recorded in `local/port` as it started, or `[node] port`
/// from `config.toml` when it recorded none. Either can lead to another program: a file
/// left by a crash names a port someone else may hold now, and a second data folder's
/// node started with `--port` leaves this folder's configured port to whichever node took
/// it. So the Node ID in `/api/v1/manifest` is compared with this folder's
/// `identity/node.pub`.
fn loopback(global: &Global) -> Result<SocketAddr> {
    let paths = node::paths(global)?;
    if let Some(port) = recorded_port(&paths) {
        let node = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let answering = request(node, "GET", "/api/v1/manifest", "", ANSWER_TIMEOUT)
            .ok()
            .and_then(|manifest| manifest["id"].as_str().map(str::to_owned));
        if let Some(own) = own_node_id(&paths)?
            && answering.as_deref() == Some(own.as_str())
        {
            return Ok(node);
        }
        // The flags this command was given choose the same data folder and config file.
        let mut start = "privatium".to_owned();
        if global.data_dir.is_some() {
            start.push_str(" --data-dir ");
            start.push_str(&crate::run::shell_quoted(paths.root()));
        }
        if let Some(config) = &global.config {
            start.push_str(" --config ");
            start.push_str(&crate::run::shell_quoted(config));
        }
        bail!(
            "the space for the data folder {} does not seem to be running. {} says it uses \
             port {port}, but it does not answer there, so the file is probably left from a \
             run that did not stop cleanly. Start it with `{start}` in another terminal, then \
             run this command again",
            paths.root().display(),
            paths.local_port().display()
        );
    }
    let config = Config::load(paths.config_file())?;
    let node = SocketAddr::from((Ipv4Addr::LOCALHOST, config.node.port));
    let manifest = request(node, "GET", "/api/v1/manifest", "", ANSWER_TIMEOUT)?;
    let answering = manifest["id"].as_str().unwrap_or_default();
    let fix = format!(
        "If this folder's space runs on another port, set port under [node] in {} to that \
         port, then run `privatium pair` again",
        paths.config_file().display()
    );
    let Some(own) = own_node_id(&paths)? else {
        bail!(
            "the space on {node} is not the one in {}, which has no space set up yet. Start \
             Privatium with this data folder first. {fix}",
            paths.root().display()
        );
    };
    if answering != own.as_str() {
        bail!(
            "the space on {node} is {answering}, but the data folder {} belongs to space {own}. \
             {fix}",
            paths.root().display()
        );
    }
    Ok(node)
}

/// The port this data folder's node recorded in `local/port` when it started
/// (`spec/cli.md §2`), or `None` when there is no such file. The contents are untrusted:
/// only a port number a node could have bound is used, and anything else is reported
/// and ignored.
fn recorded_port(paths: &Paths) -> Option<u16> {
    // A port is at most five digits and a line ending; anything longer is not one.
    const MOST: usize = 8;
    let path = paths.local_port();
    let mut text = String::new();
    let read = std::fs::File::open(&path)
        .and_then(|file| file.take(MOST as u64 + 1).read_to_string(&mut text));
    let port = match read {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!(
                "privatium pair: could not read {}, so the port in config.toml is used: {error}",
                path.display()
            );
            return None;
        }
        Ok(length) if length > MOST => None,
        Ok(_) => text
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port >= privatium_core::config::MIN_PORT),
    };
    if port.is_none() {
        eprintln!(
            "privatium pair: {} does not hold a port number, so the port in config.toml is \
             used. Privatium writes the file again the next time it starts",
            path.display()
        );
    }
    port
}

/// This data folder's Node ID, from `identity/node.pub`, or `None` when no space was ever
/// set up in it.
fn own_node_id(paths: &Paths) -> Result<Option<NodeId>> {
    let path = paths.node_pub();
    let mut bytes = Vec::new();
    match std::fs::File::open(&path) {
        // A public key is 32 bytes; anything longer is not one, and need not be read whole.
        Ok(file) => file
            .take(64)
            .read_to_end(&mut bytes)
            .with_context(|| format!("reading {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
    };
    match NodeId::of_public_key_bytes(&bytes) {
        Some(id) => Ok(Some(id)),
        None => bail!(
            "{} does not hold a public key, so `privatium pair` cannot tell which space this \
             folder belongs to. Restore the identity folder from your backup, then try again",
            path.display()
        ),
    }
}

/// The code in both renderings and the QR code with the URL beside it, to standard
/// output — the screen `spec/protocol.md §7.1` puts the code on.
fn print_window(window: &Value, url: &str, for_node: bool) {
    let strings = |key: &str| -> Vec<String> {
        window[key]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let (emoji, labels, words) = (strings("emoji"), strings("labels"), strings("words"));
    let glyphs: Vec<String> = emoji
        .iter()
        .zip(labels.iter())
        .map(|(glyph, label)| format!("{glyph}  {label}"))
        .collect();
    if for_node {
        println!("privatium pair: on the other space, run:");
        println!("    privatium pair --join {url}");
        println!(
            "privatium pair: or open its Space settings, choose Join a cluster, and enter {url}"
        );
    } else {
        println!("privatium pair: open {url} on the other device, or scan:");
        match qr::text(url) {
            Some(code) => print!("{code}"),
            None => println!("privatium pair: (the URL is too long for a QR code; type it)"),
        }
    }
    println!(
        "privatium pair: then {} these four emoji, in order:",
        if for_node {
            "type the labels of"
        } else {
            "tap"
        }
    );
    for glyph in &glyphs {
        println!("    {glyph}");
    }
    println!(
        "privatium pair: or type these two words: {}",
        words.join(" ")
    );
    println!(
        "privatium pair: the code is good until {} — waiting for {} (Ctrl-C stops \
         waiting; the window stays open on the node)",
        window["expires_at"].as_str().unwrap_or("it expires"),
        if for_node {
            "the other space"
        } else {
            "a device"
        }
    );
}

/// One HTTP/1.1 exchange with the running node on loopback, by hand: a connection
/// closed after the answer, the status checked, the body read as JSON. Nothing here
/// follows a redirect or leaves loopback.
fn request(
    node: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    timeout: Duration,
) -> Result<Value> {
    let mut stream = TcpStream::connect_timeout(&node, Duration::from_secs(3)).map_err(|_| {
        anyhow!(
            "no node is running on {node}: start one with `privatium` in another terminal, \
             then run `privatium pair` again (spec/cli.md §8)"
        )
    })?;
    stream.set_read_timeout(Some(timeout))?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\
         Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        node.port(),
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .context("sending the request to the node")?;
    let mut raw = Vec::new();
    stream
        .take(ANSWER_LIMIT as u64)
        .read_to_end(&mut raw)
        .context("reading the node's answer")?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("the node's answer was not HTTP"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow!("the node's answer had no status line"))?;
    let body = &raw[split + 4..];
    if status != 200 {
        bail!(
            "the node refused ({status}): {}",
            String::from_utf8_lossy(body).trim()
        );
    }
    serde_json::from_slice(body).context("reading the node's answer as JSON")
}

#[cfg(test)]
// AGENTS.md, Style: unwrap() is permitted in tests.
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use privatium_core::Paths;

    use super::recorded_port;

    /// `local/port` is untrusted: only a port from 1024 to 65535 is used, and a missing
    /// file, a low port, a number past 65535, extra text, a byte order mark, an empty file
    /// or one too long to be a port are all ignored.
    #[test]
    fn only_a_port_number_a_node_could_bind_is_read_from_local_port() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::rooted(root.path());
        std::fs::create_dir_all(paths.local_dir()).unwrap();
        assert_eq!(recorded_port(&paths), None);
        for (text, port) in [
            ("8421\n", Some(8421)),
            ("65535\r\n", Some(65535)),
            ("1024", Some(1024)),
            ("1023\n", None),
            ("80\n", None),
            ("0\n", None),
            ("99999\n", None),
            ("-8421\n", None),
            ("8420; rm -rf ~\n", None),
            ("\u{feff}8420", None),
            ("", None),
            ("        8421\n", None),
        ] {
            std::fs::write(paths.local_port(), text).unwrap();
            assert_eq!(recorded_port(&paths), port, "{text:?}");
        }
    }
}
