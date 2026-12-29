// This file is part of Privatium
// crates/privatium-core/src/wire/router.rs
// Author(s): Gabriel Mongefranco
// Created: 2026-09-03
// Last Modified: 2026-12-28
// Summary: The route namespaces of spec/protocol.md §9.1 as one function from a path to a Route.
//          Framework prefixes win in both modes; everything else belongs to whichever app is
//          mounted there, and the mount table is Node::mounts(). This is the only place host
//          mode and solo mode differ about where an app lives — that, and url(), which is the
//          only place a URL is built.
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

use crate::config::Mode;

/// The prefixes the framework reserves in every mode (`spec/protocol.md §9.1`), without
/// trailing slashes. `/` itself is the launcher in host mode and the app's root in solo.
///
/// `/api` rather than `/api/v1`: beneath an app's mount only `api/` is reserved, for the
/// data API, and in solo mode the mount is `/`, so the whole of `/api/` is the framework's
/// there too. `/a` is reserved in host mode only — in solo mode there is no prefix.
pub const FRAMEWORK_PREFIXES: [&str; 5] = ["/settings", "/api", "/skills", "/static", "/ws"];

/// The host-mode app prefix.
const APP_PREFIX: &str = "/a";

/// The settings pages the shell renders under `/settings`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsPage {
    /// `/settings` — node identity, alerts.
    Node,
    /// `/settings/apps` — installed apps and their warnings.
    Apps,
    /// `/settings/data` — the data directory and backup instructions.
    Data,
    /// `/settings/devices` — the pairing window and every paired device.
    Devices,
}

impl SettingsPage {
    /// Every page, in navigation order.
    pub const ALL: [Self; 4] = [Self::Node, Self::Apps, Self::Data, Self::Devices];

    /// The page's path.
    #[must_use]
    pub fn path(self) -> &'static str {
        match self {
            Self::Node => "/settings",
            Self::Apps => "/settings/apps",
            Self::Data => "/settings/data",
            Self::Devices => "/settings/devices",
        }
    }

    /// The label the settings navigation shows.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Node => "Space",
            Self::Apps => "Apps",
            Self::Data => "Data and backup",
            Self::Devices => "Devices",
        }
    }
}

/// Where a path leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// Encrypted application channel (spec/protocol.md §8.3).
    Ws,
    /// Pairing handshake (spec/protocol.md §7.4).
    WsPair,
    /// `/` in host mode: the app launcher.
    Launcher,
    /// One of the settings pages.
    Settings(SettingsPage),
    /// `/settings/apps/<slug>/seed` — the launcher's offer of example records
    /// (`spec/app-contract.md §9`), a POST.
    Seed {
        /// The app.
        slug: String,
    },
    /// `GET /settings/apps/<slug>/backup.zip` — download an app's data as a zip file.
    AppBackup {
        /// The app.
        slug: String,
    },
    /// `GET` and `POST /settings/apps/<slug>/clear` — the page that confirms **Clear
    /// data**, and the act (`spec/protocol.md §4.6`).
    AppClear {
        /// The app.
        slug: String,
    },
    /// `GET` and `POST /settings/apps/<slug>/incomplete-line`, and
    /// `/settings/incomplete-line` for `_sys` — the page that confirms setting aside the
    /// incomplete line at the end of this node's own log file, and the act
    /// (`spec/protocol.md §3.1`, `§4.1`).
    SetAside {
        /// The app, or `_sys`.
        slug: String,
    },
    /// `POST /settings/name` — the owner's display name (`spec/protocol.md §6.1`).
    NodeName,
    /// `POST /settings/devices/pair` — open a pairing window from the settings page
    /// (`spec/cli.md §8`).
    PairOpen,
    /// `POST /settings/devices/admit` — open a pairing window for a node
    /// (`spec/protocol.md §7.1`).
    AdmitNode,
    /// `POST /settings/join` — join another node's cluster (`spec/protocol.md §2.3.1`).
    Join,
    /// `POST /settings/welcome` — the owner's answer to the first-start question
    /// (`spec/app-contract.md §9`).
    Welcome,
    /// `GET /settings/devices/pairing` — the code page (`spec/protocol.md §7.2`).
    PairPage,
    /// `POST /settings/devices/pairing/close` — close the open window.
    PairClose,
    /// `POST /settings/devices/<id>/label` — a device's label (`spec/data-dictionary.md
    /// §3.2`).
    DeviceLabel {
        /// The device's Node ID, already shaped as one.
        id: String,
    },
    /// `POST /settings/devices/<id>/revoke` — a device's revocation (`§3.2`).
    DeviceRevoke {
        /// The device's Node ID, already shaped as one.
        id: String,
    },
    /// `GET /api/v1/health`.
    Health,
    /// `GET /api/v1/manifest`.
    Manifest,
    /// `GET /api/v1/sync/heads`, node sessions only.
    SyncHeads,
    /// `GET /api/v1/sync/pull`, node sessions only.
    SyncPull,
    /// `POST /api/v1/sync/push`, node sessions only.
    SyncPush,
    /// `POST` and `GET /api/v1/pair` — the pairing window, for the owner alone
    /// (`spec/protocol.md §9.2`).
    PairApi,
    /// `POST /api/v1/join` — join a cluster, for the owner alone (`§9.2`).
    JoinApi,
    /// `/skills/<name>.md`.
    Skill {
        /// The skill's folder name.
        name: String,
    },
    /// `/skills/bundle.zip`.
    SkillBundle,
    /// `/static/<rest>` — the shell's own assets.
    Static {
        /// The path under `/static/`, not decoded.
        rest: String,
    },
    /// A path beneath an app's mount.
    App {
        /// The app.
        slug: String,
        /// The mount, `/a/<slug>/` or `/`.
        mount: String,
        /// The path beneath it, beginning with `/` and not decoded. `/` is the mount point.
        rest: String,
    },
    /// `/a/<slug>` without its trailing slash: relative links inside `index.html` need it.
    Redirect {
        /// Where to.
        to: String,
    },
    /// A framework prefix with nothing behind it, an unmounted slug, or — in host mode — a
    /// path that is nobody's.
    NotFound,
}

/// The mount table, built from [`Node::mounts`](crate::Node::mounts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Router {
    mode: Mode,
    /// `mount → slug`. In host mode every key is `/a/<slug>/`; in solo mode the one key
    /// is `/`.
    mounts: BTreeMap<String, String>,
}

impl Router {
    /// From the `(mount, slug)` pairs the node serves.
    pub fn new<'a>(mode: Mode, mounts: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        Self {
            mode,
            mounts: mounts
                .into_iter()
                .map(|(mount, slug)| (mount.to_owned(), slug.to_owned()))
                .collect(),
        }
    }

    /// The mode this table was built for.
    #[must_use]
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Resolve a request path. Framework prefixes are tested first in both modes
    /// (`§9.1`: "Framework prefixes take precedence in both modes").
    #[must_use]
    pub fn resolve(&self, path: &str) -> Route {
        if let Some(rest) = strip_prefix(path, "/ws") {
            return match rest {
                "" => Route::Ws,
                "/pair" => Route::WsPair,
                _ => Route::NotFound,
            };
        }
        if let Some(rest) = strip_prefix(path, "/settings") {
            return match rest {
                "" | "/" => Route::Settings(SettingsPage::Node),
                "/apps" | "/apps/" => Route::Settings(SettingsPage::Apps),
                "/data" | "/data/" => Route::Settings(SettingsPage::Data),
                "/devices" | "/devices/" => Route::Settings(SettingsPage::Devices),
                "/name" => Route::NodeName,
                "/incomplete-line" => Route::SetAside {
                    slug: crate::sys::SLUG.to_owned(),
                },
                "/join" => Route::Join,
                "/welcome" => Route::Welcome,
                "/devices/pair" => Route::PairOpen,
                "/devices/admit" => Route::AdmitNode,
                "/devices/pairing" => Route::PairPage,
                "/devices/pairing/close" => Route::PairClose,
                _ => {
                    if let Some(rest_slug) = rest.strip_prefix("/apps/") {
                        if let Some(slug) = rest_slug
                            .strip_suffix("/seed")
                            .filter(|slug| crate::app::manifest::is_valid_slug(slug))
                        {
                            return Route::Seed {
                                slug: slug.to_owned(),
                            };
                        }
                        if let Some(slug) = rest_slug
                            .strip_suffix("/backup.zip")
                            .filter(|slug| crate::app::manifest::is_valid_slug(slug))
                        {
                            return Route::AppBackup {
                                slug: slug.to_owned(),
                            };
                        }
                        if let Some(slug) = rest_slug
                            .strip_suffix("/clear")
                            .filter(|slug| crate::app::manifest::is_valid_slug(slug))
                        {
                            return Route::AppClear {
                                slug: slug.to_owned(),
                            };
                        }
                        if let Some(slug) = rest_slug
                            .strip_suffix("/incomplete-line")
                            .filter(|slug| crate::app::manifest::is_valid_slug(slug))
                        {
                            return Route::SetAside {
                                slug: slug.to_owned(),
                            };
                        }
                    }
                    if let Some((id, action)) = rest
                        .strip_prefix("/devices/")
                        .and_then(|r| r.split_once('/'))
                        .filter(|(id, _)| crate::identity::NodeId::is_valid(id))
                    {
                        return match action {
                            "label" => Route::DeviceLabel { id: id.to_owned() },
                            "revoke" => Route::DeviceRevoke { id: id.to_owned() },
                            _ => Route::NotFound,
                        };
                    }
                    Route::NotFound
                }
            };
        }
        if let Some(rest) = strip_prefix(path, "/api") {
            return match rest {
                "/v1/health" => Route::Health,
                "/v1/manifest" => Route::Manifest,
                "/v1/sync/heads" => Route::SyncHeads,
                "/v1/sync/pull" => Route::SyncPull,
                "/v1/sync/push" => Route::SyncPush,
                "/v1/pair" => Route::PairApi,
                "/v1/join" => Route::JoinApi,
                // In solo mode the mount is `/`, so `/api/…` is also the solo app's data
                // API (`spec/data-api.md`); `§9.2`'s `/api/v1/*` stays the framework's.
                _ if self.mode == Mode::Solo && rest.len() > 1 && !rest.starts_with("/v1") => {
                    match self.mounts.get("/") {
                        Some(slug) => Route::App {
                            slug: slug.clone(),
                            mount: "/".to_owned(),
                            rest: path.to_owned(),
                        },
                        None => Route::NotFound,
                    }
                }
                _ => Route::NotFound,
            };
        }
        if let Some(rest) = strip_prefix(path, "/skills") {
            return match rest {
                "/bundle.zip" => Route::SkillBundle,
                _ => match rest.strip_prefix('/').and_then(|r| r.strip_suffix(".md")) {
                    Some(name) if is_skill_name(name) => Route::Skill {
                        name: name.to_owned(),
                    },
                    _ => Route::NotFound,
                },
            };
        }
        if let Some(rest) = strip_prefix(path, "/static") {
            return match rest.strip_prefix('/') {
                Some(rest) if !rest.is_empty() => Route::Static {
                    rest: rest.to_owned(),
                },
                _ => Route::NotFound,
            };
        }

        match self.mode {
            Mode::Host => self.resolve_host(path),
            Mode::Solo => self.resolve_solo(path),
        }
    }

    fn resolve_host(&self, path: &str) -> Route {
        if path == "/" || path.is_empty() {
            return Route::Launcher;
        }
        let Some(rest) = strip_prefix(path, APP_PREFIX) else {
            return Route::NotFound;
        };
        let Some(after) = rest.strip_prefix('/') else {
            return Route::NotFound;
        };
        let (slug, tail) = match after.find('/') {
            Some(at) => (&after[..at], &after[at..]),
            None => (after, ""),
        };
        if !crate::app::manifest::is_valid_slug(slug) {
            return Route::NotFound;
        }
        let mount = format!("{APP_PREFIX}/{slug}/");
        if !self.mounts.contains_key(&mount) {
            return Route::NotFound;
        }
        if tail.is_empty() {
            return Route::Redirect { to: mount };
        }
        Route::App {
            slug: slug.to_owned(),
            mount,
            rest: tail.to_owned(),
        }
    }

    fn resolve_solo(&self, path: &str) -> Route {
        match self.mounts.get("/") {
            Some(slug) => Route::App {
                slug: slug.clone(),
                mount: "/".to_owned(),
                rest: if path.is_empty() {
                    "/".to_owned()
                } else {
                    path.to_owned()
                },
            },
            // Solo mode with no solo app loaded: `Warning::SoloAppNotLoaded` said so at
            // load, and there is nothing at `/` to serve.
            None => Route::NotFound,
        }
    }
}

/// `path` is `prefix` itself or starts with `prefix/`; the remainder begins with `/` or is
/// empty. `/settingsx` is not `/settings`.
fn strip_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

/// A skill folder name: lowercase, digits and hyphens, nothing that could name a path.
fn is_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The one URL construction point (`spec/protocol.md §9.1`, ADR 0003): a path inside an
/// app, under its mount. Host mode and solo mode differ here and nowhere else.
///
/// `url("/a/hello/", "/edit")` is `/a/hello/edit`; `url("/", "/edit")` is `/edit`; an empty
/// `path` is the mount point itself. Lua's `pv.url()` and `pv.js`'s are this function.
///
/// The path's leading slashes, backslashes, spaces and control characters are dropped. A
/// browser reads `\` as `/` and ignores tabs and newlines, so in solo mode, where the
/// mount is `/`, any of them could turn `url(next)` into `//other.site`, another site.
#[must_use]
pub fn url(mount: &str, path: &str) -> String {
    let mount = mount.trim_end_matches('/');
    let path = path
        .trim_start_matches(|c: char| c == '/' || c == '\\' || c == ' ' || c.is_ascii_control());
    format!("{mount}/{path}")
}

/// The framework prefix a solo app's top-level route or file is shadowed by
/// (`spec/protocol.md §9.1`): `/settings`, `/api`, `/skills` or `/static`. `None` when the
/// route is the app's own.
#[must_use]
pub fn shadowing_prefix(route: &str) -> Option<&'static str> {
    FRAMEWORK_PREFIXES
        .into_iter()
        .find(|prefix| strip_prefix(route, prefix).is_some())
}

// AGENTS.md, Style: unwrap() is permitted in tests. The crate-level deny reaches unit
// tests inside src/, so each one opts out where it is declared.
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> Router {
        Router::new(
            Mode::Host,
            [("/a/hello/", "hello"), ("/a/sketch/", "sketch")],
        )
    }

    fn solo() -> Router {
        Router::new(Mode::Solo, [("/", "sketch")])
    }

    fn app(slug: &str, mount: &str, rest: &str) -> Route {
        Route::App {
            slug: slug.into(),
            mount: mount.into(),
            rest: rest.into(),
        }
    }

    /// Beneath the solo mount `/`, `api/` is the app's data API (`spec/protocol.md §9.1`):
    /// `/api/q/x` reaches the app, `/api/v1/*` stays the framework's, and in host mode
    /// nothing else under `/api` exists.
    #[test]
    fn solo_api_is_the_apps_data_api_and_v1_stays_the_frameworks() {
        assert_eq!(
            solo().resolve("/api/q/v_x"),
            app("sketch", "/", "/api/q/v_x")
        );
        assert_eq!(
            solo().resolve("/api/stream"),
            app("sketch", "/", "/api/stream")
        );
        assert_eq!(solo().resolve("/api/v1/health"), Route::Health);
        assert_eq!(solo().resolve("/api/v1/nope"), Route::NotFound);
        assert_eq!(host().resolve("/api/q/v_x"), Route::NotFound);
        assert_eq!(
            Router::new(Mode::Solo, []).resolve("/api/q/v_x"),
            Route::NotFound
        );
    }

    #[test]
    fn framework_prefixes_resolve_the_same_in_both_modes() {
        for router in [host(), solo()] {
            assert_eq!(
                router.resolve("/settings"),
                Route::Settings(SettingsPage::Node)
            );
            assert_eq!(
                router.resolve("/settings/apps"),
                Route::Settings(SettingsPage::Apps)
            );
            assert_eq!(
                router.resolve("/settings/apps/hello/seed"),
                Route::Seed {
                    slug: "hello".into()
                }
            );
            assert_eq!(router.resolve("/settings/apps/Bad/seed"), Route::NotFound);
            assert_eq!(router.resolve("/settings/name"), Route::NodeName);
            assert_eq!(router.resolve("/settings/join"), Route::Join);
            assert_eq!(router.resolve("/settings/welcome"), Route::Welcome);
            assert_eq!(router.resolve("/settings/devices/pair"), Route::PairOpen);
            assert_eq!(router.resolve("/settings/devices/admit"), Route::AdmitNode);
            assert_eq!(router.resolve("/settings/devices/pairing"), Route::PairPage);
            assert_eq!(
                router.resolve("/settings/devices/pairing/close"),
                Route::PairClose
            );
            assert_eq!(
                router.resolve("/settings/devices/b3nn8t2q/label"),
                Route::DeviceLabel {
                    id: "b3nn8t2q".into()
                }
            );
            assert_eq!(
                router.resolve("/settings/devices/b3nn8t2q/revoke"),
                Route::DeviceRevoke {
                    id: "b3nn8t2q".into()
                }
            );
            // An ID that is not shaped as one — too short, upper case, a confusable
            // letter, a traversal — never reaches a lookup.
            for bad in [
                "/settings/devices/b3nn8t2/revoke",
                "/settings/devices/B3NN8T2Q/revoke",
                "/settings/devices/b3nn8t2i/revoke",
                "/settings/devices/../revoke",
                "/settings/devices/b3nn8t2q/delete",
                "/settings/devices/b3nn8t2q",
                "/settings/devices/pairing/",
                "/settings/namex",
            ] {
                assert_eq!(router.resolve(bad), Route::NotFound, "{bad}");
            }
            assert_eq!(router.resolve("/api/v1/health"), Route::Health);
            assert_eq!(router.resolve("/api/v1/manifest"), Route::Manifest);
            assert_eq!(router.resolve("/api/v1/pair"), Route::PairApi);
            assert_eq!(router.resolve("/api/v1/join"), Route::JoinApi);
            assert_eq!(router.resolve("/api/v1/sync/heads"), Route::SyncHeads);
            assert_eq!(router.resolve("/api/v1/sync/pull"), Route::SyncPull);
            assert_eq!(router.resolve("/api/v1/sync/push"), Route::SyncPush);
            assert_eq!(router.resolve("/api/v1/sync/nope"), Route::NotFound);
            assert_eq!(router.resolve("/api/v1/nope"), Route::NotFound);
            assert_eq!(router.resolve("/api"), Route::NotFound);
            assert_eq!(router.resolve("/api/"), Route::NotFound);
            assert_eq!(
                router.resolve("/skills/privatium-overview.md"),
                Route::Skill {
                    name: "privatium-overview".into()
                }
            );
            assert_eq!(router.resolve("/skills/bundle.zip"), Route::SkillBundle);
            assert_eq!(router.resolve("/skills/../x.md"), Route::NotFound);
            assert_eq!(
                router.resolve("/static/shell.css"),
                Route::Static {
                    rest: "shell.css".into()
                }
            );
            assert_eq!(router.resolve("/static/"), Route::NotFound);
            assert_eq!(router.resolve("/static"), Route::NotFound);
        }
    }

    #[test]
    fn host_mode_mounts_under_a_slug_and_the_launcher_at_root() {
        let router = host();
        assert_eq!(router.resolve("/"), Route::Launcher);
        assert_eq!(router.resolve("/a/hello/"), app("hello", "/a/hello/", "/"));
        assert_eq!(
            router.resolve("/a/sketch/style.css"),
            app("sketch", "/a/sketch/", "/style.css")
        );
        assert_eq!(
            router.resolve("/a/hello"),
            Route::Redirect {
                to: "/a/hello/".into()
            }
        );
        assert_eq!(router.resolve("/a/absent/"), Route::NotFound);
        assert_eq!(router.resolve("/a/"), Route::NotFound);
        assert_eq!(router.resolve("/a"), Route::NotFound);
        assert_eq!(router.resolve("/settingsx"), Route::NotFound);
        assert_eq!(router.resolve("/anything"), Route::NotFound);
    }

    #[test]
    fn solo_mode_hands_root_to_the_app_and_has_no_prefix() {
        let router = solo();
        assert_eq!(router.resolve("/"), app("sketch", "/", "/"));
        assert_eq!(
            router.resolve("/style.css"),
            app("sketch", "/", "/style.css")
        );
        // No `/a/` prefix exists: this is a path inside the solo app's `web/`.
        assert_eq!(
            router.resolve("/a/sketch/"),
            app("sketch", "/", "/a/sketch/")
        );
        assert_eq!(
            router.resolve("/settingsx"),
            app("sketch", "/", "/settingsx")
        );
        assert_eq!(Router::new(Mode::Solo, []).resolve("/"), Route::NotFound);
    }

    #[test]
    fn url_is_the_only_place_the_modes_differ() {
        assert_eq!(url("/a/hello/", "/edit"), "/a/hello/edit");
        assert_eq!(url("/a/hello/", "edit"), "/a/hello/edit");
        assert_eq!(url("/a/hello/", ""), "/a/hello/");
        assert_eq!(url("/", "/edit"), "/edit");
        assert_eq!(url("/", ""), "/");
    }

    #[test]
    fn test_spec_9_1_url_stays_on_the_node() {
        // A browser reads `\` as `/` and drops tabs and newlines, so any of these after
        // the mount's slash would make a scheme-relative URL such as `//evil.example`.
        for path in [
            "\\evil.example",
            "\\\\evil.example",
            "/\\evil.example",
            "/\t/evil.example",
            "\t//evil.example",
            "\n\r/evil.example",
            " //evil.example",
            "//evil.example",
            "\u{7f}/evil.example",
        ] {
            assert_eq!(url("/", path), "/evil.example", "{path:?}");
            assert_eq!(url("/a/hello/", path), "/a/hello/evil.example", "{path:?}");
        }
        assert_eq!(url("/", "a\\b"), "/a\\b", "only the start is trimmed");
    }

    #[test]
    fn shadowing_names_the_prefix() {
        assert_eq!(shadowing_prefix("/settings"), Some("/settings"));
        assert_eq!(shadowing_prefix("/static/x.js"), Some("/static"));
        assert_eq!(shadowing_prefix("/api/q/view"), Some("/api"));
        assert_eq!(shadowing_prefix("/settingsx"), None);
        assert_eq!(shadowing_prefix("/play"), None);
    }
}
