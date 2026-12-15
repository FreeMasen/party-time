//! Which CSS framework the site's pages load. Chosen at runtime with
//! `party-time css set`, saved in the `settings` table.
//!
//! Classless frameworks style plain HTML on their own. Frameworks that need
//! classes (chota, NES.css) list them per *role*; templates write
//! `class="{{ cls.card }}"` and so on, which renders empty for classless
//! frameworks, leaving their markup exactly as it would be without roles.
//!
//! Roles used by the templates:
//! - `body`: on `<body>`
//! - `container`: a wrapper around the whole page, only emitted when set
//!   (Pico's classless build breaks if one is always present)
//! - `nav`, `nav_left`: the event page's back-link nav (`nav_left` adds a
//!   wrapper div inside the nav, only when set)
//! - `card`: event cards and the event page's main article
//! - `button`: form submit buttons
//! - `button_secondary`: the "show older events" button
//! - `radio`, `checkbox`, `textarea`: form controls
//! - `muted`: secondary text such as comment timestamps
//!
//! Dark mode is a per-visitor toggle (Auto / Light / Dark), handled by the
//! theme script in base.html. Each preset says how its framework switches:
//! - `html_attrs`: attributes on `<html>`. Every preset sets `data-fw`, which
//!   public/css/style.css uses for frameworks it supplies colours for. The
//!   script reads `data-light-class` / `data-dark-class` (classes to add to
//!   `<html>` when a mode is forced) and `data-dark-selector` /
//!   `data-dark-toggle` (a class to toggle on matching elements in dark).
//! - `variants`: separate light and dark stylesheets to swap between, and
//!   whether the main stylesheet already follows the system by itself.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Used until `css set` picks something else.
pub const DEFAULT: &str = "simple";

pub struct Preset {
    pub name: &'static str,
    pub url: &'static str,
    /// More stylesheets to load after `url`, e.g. web fonts.
    pub extra: &'static [&'static str],
    /// Role -> classes; empty for classless frameworks.
    pub classes: &'static [(&'static str, &'static str)],
    /// Attributes for `<html>`, for dark mode (see the module docs).
    pub html_attrs: &'static [(&'static str, &'static str)],
    /// Light and dark stylesheets to swap `url` for when the visitor picks
    /// a mode.
    pub variants: Option<Variants>,
}

pub struct Variants {
    pub light: &'static str,
    pub dark: &'static str,
    /// `url` follows the system setting itself, so "Auto" keeps it; when
    /// false, the script picks `light` or `dark` from the system setting.
    pub auto_native: bool,
}

const CLASSLESS: &[(&str, &str)] = &[];

pub const PRESETS: &[Preset] = &[
    Preset {
        name: "simple",
        url: "https://cdn.simplecss.org/simple.min.css",
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "simple")],
        variants: None,
    },
    Preset {
        name: "pico",
        url: "https://cdn.jsdelivr.net/npm/@picocss/pico@2/css/pico.classless.min.css",
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "pico")],
        variants: None,
    },
    Preset {
        name: "water",
        url: "https://cdn.jsdelivr.net/npm/water.css@2/out/water.css",
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "water")],
        variants: Some(Variants {
            light: "https://cdn.jsdelivr.net/npm/water.css@2/out/light.css",
            dark: "https://cdn.jsdelivr.net/npm/water.css@2/out/dark.css",
            auto_native: true,
        }),
    },
    Preset {
        name: "new",
        url: "https://cdn.jsdelivr.net/npm/@exampledev/new.css@1/new.min.css",
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "new")],
        variants: None,
    },
    Preset {
        name: "sakura",
        url: "https://cdn.jsdelivr.net/npm/sakura.css/css/sakura.css",
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "sakura")],
        variants: Some(Variants {
            light: "https://cdn.jsdelivr.net/npm/sakura.css/css/sakura.css",
            dark: "https://cdn.jsdelivr.net/npm/sakura.css/css/sakura-dark.css",
            auto_native: false,
        }),
    },
    Preset {
        name: "mvp",
        url: "https://unpkg.com/mvp.css",
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[("data-fw", "mvp"), ("color-mode", "user")],
        variants: None,
    },
    Preset {
        name: "holiday",
        url: "https://cdn.jsdelivr.net/npm/holiday.css@0.11/dist/holiday.min.css",
        extra: &[],
        classes: CLASSLESS,
        html_attrs: &[
            ("data-fw", "holiday"),
            ("data-light-class", "holiday-css-light"),
            ("data-dark-class", "holiday-css-dark"),
        ],
        variants: None,
    },
    Preset {
        name: "chota",
        url: "https://unpkg.com/chota@0.9.2/dist/chota.min.css",
        extra: &[],
        classes: &[
            ("container", "container"),
            ("nav", "nav"),
            ("nav_left", "nav-left"),
            ("card", "card"),
            ("button", "button primary"),
            ("button_secondary", "button outline"),
            ("muted", "text-grey"),
        ],
        html_attrs: &[("data-fw", "chota")],
        variants: None,
    },
    Preset {
        name: "nes",
        url: "https://unpkg.com/nes.css@2.3.0/css/nes.min.css",
        // NES.css expects this pixel font but doesn't bundle it.
        extra: &["https://fonts.googleapis.com/css2?family=Press+Start+2P&display=swap"],
        classes: &[
            ("body", "nes-theme"),
            ("container", "site-container"),
            ("card", "nes-container is-rounded"),
            ("button", "nes-btn is-primary"),
            ("button_secondary", "nes-btn"),
            ("radio", "nes-radio"),
            ("checkbox", "nes-checkbox"),
            ("textarea", "nes-textarea"),
            ("muted", "nes-text is-disabled"),
        ],
        html_attrs: &[
            ("data-fw", "nes"),
            (
                "data-dark-selector",
                ".nes-container, .nes-radio, .nes-checkbox, .nes-textarea",
            ),
            ("data-dark-toggle", "is-dark"),
        ],
        variants: None,
    },
];

/// The current choice: what was asked for (a preset name or URL), the
/// stylesheets it loads, its role classes, and the attributes the theme
/// script needs on `<html>` and on the framework's `<link>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CssChoice {
    pub spec: String,
    pub url: String,
    #[serde(default)]
    pub extra: Vec<String>,
    #[serde(default)]
    pub classes: BTreeMap<String, String>,
    #[serde(default)]
    pub html_attrs: BTreeMap<String, String>,
    #[serde(default)]
    pub link_attrs: BTreeMap<String, String>,
}

fn owned_pairs(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

impl CssChoice {
    /// A preset name, or a stylesheet URL used as-is (an absolute
    /// `http(s)://` URL, or a path on this site such as `/css/my.css`).
    /// URLs are treated as classless, and dark mode is up to them.
    pub fn new(spec: &str) -> anyhow::Result<Self> {
        let spec = spec.trim();
        if let Some(p) = PRESETS.iter().find(|p| p.name.eq_ignore_ascii_case(spec)) {
            let link_attrs = match &p.variants {
                Some(v) => owned_pairs(&[
                    ("data-auto", p.url),
                    ("data-light", v.light),
                    ("data-dark", v.dark),
                    ("data-auto-native", if v.auto_native { "true" } else { "false" }),
                ]),
                None => BTreeMap::new(),
            };
            return Ok(Self {
                spec: p.name.to_string(),
                url: p.url.to_string(),
                extra: p.extra.iter().map(|u| u.to_string()).collect(),
                classes: owned_pairs(p.classes),
                html_attrs: owned_pairs(p.html_attrs),
                link_attrs,
            });
        }
        if spec.starts_with("https://") || spec.starts_with("http://") || spec.starts_with('/') {
            return Ok(Self {
                spec: spec.to_string(),
                url: spec.to_string(),
                extra: Vec::new(),
                classes: BTreeMap::new(),
                html_attrs: owned_pairs(&[("data-fw", "custom")]),
                link_attrs: BTreeMap::new(),
            });
        }
        let names: Vec<&str> = PRESETS.iter().map(|p| p.name).collect();
        anyhow::bail!(
            "unknown CSS framework {spec:?}; use one of {} or a stylesheet URL",
            names.join(", ")
        )
    }

    pub fn default_choice() -> Self {
        Self::new(DEFAULT).expect("the default CSS preset exists")
    }
}
